use crate::process::check_cancel;
use crate::{Error, Result};
use std::fmt;
use std::fs::File;
use std::io::{self, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use tempfile::TempPath;

const PCM_GUID_TAIL: [u8; 14] = [0, 0, 0, 0, 0x10, 0, 0x80, 0, 0, 0xaa, 0, 0x38, 0x9b, 0x71];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Spec {
    pub rate: u32,
    pub bits: u16,
    pub storage: u16,
    pub channels: u16,
    pub mask: u32,
    pub float: bool,
}

impl Spec {
    pub fn align(self) -> u64 {
        u64::from(self.channels) * u64::from(self.storage / 8)
    }

    pub fn codec(self) -> &'static str {
        match (self.float, self.storage) {
            (false, 8) => "pcm_u8",
            (false, 16) => "pcm_s16le",
            (false, 24) => "pcm_s24le",
            (false, 32) => "pcm_s32le",
            (false, 64) => "pcm_s64le",
            (true, 32) => "pcm_f32le",
            (true, 64) => "pcm_f64le",
            _ => unreachable!("validated WAV format"),
        }
    }

    fn fmt_chunk(self) -> Vec<u8> {
        let mut buffer = Vec::new();
        let format: u16 = if self.float { 3 } else { 1 };
        let extensible = self.channels > 2
            || self.bits != self.storage
            || self.mask != default_mask(self.channels);
        let tag: u16 = if extensible { 0xfffe } else { format };
        buffer.extend(tag.to_le_bytes());
        buffer.extend(self.channels.to_le_bytes());
        buffer.extend(self.rate.to_le_bytes());
        buffer.extend((self.rate * self.align() as u32).to_le_bytes());
        buffer.extend((self.align() as u16).to_le_bytes());
        buffer.extend(self.storage.to_le_bytes());
        if extensible {
            buffer.extend(22u16.to_le_bytes());
            buffer.extend(self.bits.to_le_bytes());
            buffer.extend(self.mask.to_le_bytes());
            buffer.extend(format.to_le_bytes());
            buffer.extend(PCM_GUID_TAIL);
        } else if self.float {
            buffer.extend(0u16.to_le_bytes());
        }
        buffer
    }
}

impl fmt::Display for Spec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let format = if self.float {
            "浮動小数点PCM"
        } else {
            "整数PCM"
        };
        let layout = match (self.channels, self.mask) {
            (1, 4) => "モノラル".to_owned(),
            (2, 3) => "ステレオ".to_owned(),
            (_, 0) => format!("{} ch（配置規定なし）", self.channels),
            _ => format!("{} ch（配置 0x{:X}）", self.channels, self.mask),
        };
        write!(
            f,
            "{} Hz / {} bit / {layout} / {format}",
            self.rate, self.bits
        )?;
        if self.bits != self.storage {
            write!(f, "（格納幅 {} bit）", self.storage)?;
        }
        Ok(())
    }
}

fn default_mask(channels: u16) -> u32 {
    match channels {
        1 => 4,
        2 => 3,
        _ => 0,
    }
}

#[derive(Debug)]
pub(crate) struct Wave {
    pub path: PathBuf,
    pub spec: Spec,
    offset: u64,
    pub bytes: u64,
    decoded: Option<TempPath>,
}

fn u16_at(b: &[u8], at: usize) -> u16 {
    u16::from_le_bytes(b[at..at + 2].try_into().unwrap())
}

fn u32_at(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(b[at..at + 4].try_into().unwrap())
}

fn u64_at(b: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(b[at..at + 8].try_into().unwrap())
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

fn parse_spec(buffer: &[u8]) -> io::Result<Spec> {
    if buffer.len() < 16 {
        return Err(invalid("fmt チャンクが短すぎます。"));
    }
    let channels = u16_at(buffer, 2);
    let rate = u32_at(buffer, 4);
    let storage = u16_at(buffer, 14);
    let tag = u16_at(buffer, 0);
    let (format, bits, mask) = if tag == 0xfffe {
        if buffer.len() < 40 || u16_at(buffer, 16) < 22 || buffer[26..40] != PCM_GUID_TAIL {
            return Err(invalid("非対応または不正な WAVE_FORMAT_EXTENSIBLE です。"));
        }
        let mask = u32_at(buffer, 20);
        (u16_at(buffer, 24), u16_at(buffer, 18), mask)
    } else {
        (tag, storage, default_mask(channels))
    };
    if !matches!((format, storage), (1, 8 | 16 | 24 | 32 | 64) | (3, 32 | 64))
        || bits == 0
        || bits > storage
        || (format == 3 && bits != storage)
    {
        return Err(invalid(
            "対応する非圧縮PCM（整数または浮動小数点）のWAVではありません。",
        ));
    }
    let spec = Spec {
        rate,
        bits,
        storage,
        channels,
        mask,
        float: format == 3,
    };
    if rate == 0
        || channels == 0
        || (mask != 0 && mask.count_ones() != u32::from(channels))
        || spec.align() != u64::from(u16_at(buffer, 12))
        || u64::from(rate) * spec.align() != u64::from(u32_at(buffer, 8))
    {
        return Err(invalid(
            "サンプルレート、チャンネル配置、またはブロックサイズが不正です。",
        ));
    }
    Ok(spec)
}

impl Wave {
    pub fn open(path: &Path, cancel: &AtomicBool) -> Result<Self> {
        Self::read(path, None, cancel)
    }

    pub fn from_decoded(path: &Path, decoded: TempPath, cancel: &AtomicBool) -> Result<Self> {
        Self::read(path, Some(decoded), cancel)
    }

    fn read(path: &Path, decoded: Option<TempPath>, cancel: &AtomicBool) -> Result<Self> {
        let input = decoded.as_deref().unwrap_or(path);
        let context = || {
            let format = if decoded.is_some() {
                "MP3のPCM"
            } else {
                "WAV"
            };
            format!("{format}を読み取れません：{}", path.display())
        };
        if !input.is_file() {
            return Err(Error::new(context()));
        }
        let file = File::open(input).map_err(|e| Error::io(context(), e))?;
        let (spec, offset, bytes) =
            Self::parse(BufReader::new(file), cancel).map_err(|e| Error {
                message: format!("{}（{}）", context(), e),
                diagnostic: String::new(),
            })?;
        Ok(Self {
            path: path.to_owned(),
            spec,
            offset,
            bytes,
            decoded,
        })
    }

    pub fn input_path(&self) -> &Path {
        self.decoded.as_deref().unwrap_or(&self.path)
    }

    fn parse(mut file: BufReader<File>, cancel: &AtomicBool) -> io::Result<(Spec, u64, u64)> {
        let length = file.get_ref().metadata()?.len();
        let mut header = [0; 12];
        file.read_exact(&mut header)?;
        if &header[8..] != b"WAVE" || !matches!(&header[..4], b"RIFF" | b"RF64") {
            return Err(invalid("RIFF/RF64 WAVE ヘッダーがありません。"));
        }
        let mut end = u64::from(u32_at(&header, 4)) + 8;
        let mut position = 12u64;
        let mut rf64_data = None;
        if &header[..4] == b"RF64" {
            let mut ds64 = [0; 36];
            file.read_exact(&mut ds64)?;
            let size = u64::from(u32_at(&ds64, 4));
            if &ds64[..4] != b"ds64" || size < 28 {
                return Err(invalid("RF64 に有効な ds64 チャンクがありません。"));
            }
            end = u64_at(&ds64, 8)
                .checked_add(8)
                .ok_or_else(|| invalid("RF64 サイズが不正です。"))?;
            rf64_data = Some(u64_at(&ds64, 16));
            position += 8 + size + (size & 1);
        }
        if end > length || position > end {
            return Err(invalid(
                "ヘッダーに記録されたサイズよりファイルが短いか、サイズが不正です。",
            ));
        }
        let mut spec = None;
        let mut data = None;
        while position < end {
            check_cancel(cancel).map_err(io::Error::other)?;
            if end - position < 8 {
                return Err(invalid("チャンクヘッダーが途中で切れています。"));
            }
            file.seek(SeekFrom::Start(position))?;
            let mut chunk = [0; 8];
            file.read_exact(&mut chunk)?;
            let id = &chunk[..4];
            let start = position + 8;
            let size = u64::from(u32_at(&chunk, 4));
            let size = if id == b"data" && size == u64::from(u32::MAX) {
                rf64_data.ok_or_else(|| invalid("data チャンクのサイズが不正です。"))?
            } else {
                size
            };
            let next = start
                .checked_add(size)
                .filter(|&next| next <= end)
                .ok_or_else(|| invalid("チャンクがファイル境界を超えています。"))?;
            // Some WAV writers omit the padding byte after the final odd-length data chunk.
            position = if next == end && id == b"data" {
                next
            } else {
                next + (size & 1)
            };
            if position > end {
                return Err(invalid("チャンクのパディングがありません。"));
            }
            match id {
                b"fmt " if spec.is_none() => {
                    let mut buffer = [0; 40];
                    let buffer = &mut buffer[..size.min(40) as usize];
                    file.read_exact(buffer)?;
                    spec = Some(parse_spec(buffer)?);
                }
                b"data" if data.is_none() => data = Some((start, size)),
                b"fmt " | b"data" => {
                    return Err(invalid("fmt または data チャンクが複数あります。"))
                }
                _ => {}
            }
        }
        let spec = spec.ok_or_else(|| invalid("fmt チャンクがありません。"))?;
        let (offset, bytes) = data.ok_or_else(|| invalid("data チャンクがありません。"))?;
        if bytes == 0 || bytes % spec.align() != 0 {
            return Err(invalid("音声データが空か、サンプルの途中で切れています。"));
        }
        Ok((spec, offset, bytes))
    }

    pub fn frames(&self) -> u64 {
        self.bytes / self.spec.align()
    }

    pub fn samples(&self) -> Result<io::Take<BufReader<File>>> {
        let mut file = File::open(self.input_path())
            .map_err(|e| Error::io(format!("PCMを開けません：{}", self.path.display()), e))?;
        file.seek(SeekFrom::Start(self.offset))
            .map_err(|e| Error::io("WAVの音声部分を開けません。", e))?;
        Ok(BufReader::new(file).take(self.bytes))
    }
}

pub(crate) fn merge_spec(waves: &[Wave]) -> Result<Spec> {
    let first = waves[0].spec;
    if waves.iter().all(|wave| wave.spec == first) {
        return Ok(first);
    }
    if waves.iter().any(|wave| wave.spec.float) {
        return Err(Error::new(
            "浮動小数点PCMを含む仕様違いのWAVは、自動変換できません。",
        ));
    }
    if waves.iter().any(|wave| wave.spec.bits != wave.spec.storage) {
        return Err(Error::new(
            "有効ビット深度と格納幅が異なる仕様のWAVは、自動変換できません。",
        ));
    }
    let mut target = first;
    if waves
        .iter()
        .any(|wave| (wave.spec.channels, wave.spec.mask) != (first.channels, first.mask))
    {
        if !waves
            .iter()
            .all(|wave| matches!((wave.spec.channels, wave.spec.mask), (1, 4) | (2, 3)))
        {
            return Err(Error::new(
                "異なるチャンネル構成は、モノラルとステレオの混在だけに対応しています。",
            ));
        }
        target.channels = 2;
        target.mask = 3;
    }
    for wave in waves {
        target.rate = target.rate.max(wave.spec.rate);
        target.bits = target.bits.max(wave.spec.bits);
    }
    target.storage = target.bits;
    if u64::from(target.rate) * target.align() > u64::from(u32::MAX) {
        return Err(Error::new(
            "変換後の音声仕様をWAVヘッダーに格納できません。",
        ));
    }
    Ok(target)
}

pub(crate) fn header(spec: Spec, bytes: u64) -> Result<Vec<u8>> {
    let format = spec.fmt_chunk();
    let riff_size = 4 + (8 + format.len() as u64) + if spec.float { 12 } else { 0 } + 8;
    let riff_size = riff_size
        .checked_add(bytes)
        .and_then(|n| n.checked_add(bytes & 1))
        .and_then(|n| u32::try_from(n).ok())
        .ok_or_else(|| Error::new("連結結果がRIFF WAVのサイズ上限（約4 GiB）を超えます。"))?;
    let mut header = Vec::new();
    header.extend(b"RIFF");
    header.extend(riff_size.to_le_bytes());
    header.extend(b"WAVEfmt ");
    header.extend((format.len() as u32).to_le_bytes());
    header.extend(format);
    if spec.float {
        header.extend(b"fact");
        header.extend(4u32.to_le_bytes());
        header.extend(((bytes / spec.align()) as u32).to_le_bytes());
    }
    header.extend(b"data");
    header.extend((bytes as u32).to_le_bytes());
    Ok(header)
}

pub(crate) fn copy_exact(
    mut source: impl Read,
    mut dest: impl Write,
    mut bytes: u64,
    cancel: &AtomicBool,
    mut copied: impl FnMut(u64),
) -> Result<()> {
    let mut buffer = vec![0; 256 * 1024];
    while bytes != 0 {
        check_cancel(cancel)?;
        let block = bytes.min(buffer.len() as u64) as usize;
        source
            .read_exact(&mut buffer[..block])
            .map_err(|e| Error::io("PCMデータを読み取れません。", e))?;
        dest.write_all(&buffer[..block])
            .map_err(|e| Error::io("PCMデータを書き込めません。", e))?;
        bytes -= block as u64;
        copied(block as u64);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_data_when_riff_overhead_would_exceed_four_gib() {
        let mono = Spec {
            rate: 48000,
            bits: 8,
            storage: 8,
            channels: 1,
            mask: 4,
            float: false,
        };
        let largest_data = u64::from(u32::MAX) - 37;
        assert!(header(mono, largest_data).is_ok());
        assert!(header(mono, largest_data + 1).is_err());
        assert!(header(mono, u64::MAX).is_err());
    }
}
