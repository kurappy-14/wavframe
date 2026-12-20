use crate::encoder::{self, EncoderStatus, VideoEncoding};
use crate::job::Container;
use crate::output::temporary;
use crate::process::{args, check_cancel, find, run, run_with_progress};
use crate::wav::{self, Spec, Wave};
use crate::{Error, Result};
use serde::Deserialize;
use std::env;
use std::ffi::OsString;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

pub(crate) struct Tools {
    ffmpeg: PathBuf,
    ffprobe: PathBuf,
}

pub(crate) struct VideoTarget<'a> {
    pub output: &'a Path,
    pub container: Container,
    pub encoder: VideoEncoding,
}

#[derive(Deserialize)]
struct Probe {
    streams: Vec<Stream>,
}

#[derive(Deserialize)]
struct Stream {
    codec_name: Option<String>,
    codec_type: String,
    sample_rate: Option<String>,
    channels: Option<u16>,
    channel_layout: Option<String>,
    bits_per_sample: Option<u16>,
    bits_per_raw_sample: Option<String>,
    width: Option<u32>,
    height: Option<u32>,
    r_frame_rate: Option<String>,
}

fn video_error(container: Container) -> String {
    format!(
        "{}で元のPCM音声を保持した動画を作成できませんでした。{}も試せます。",
        container.label(),
        container.other().label()
    )
}

impl Tools {
    pub fn discover() -> Result<Self> {
        let exe =
            env::current_exe().map_err(|e| Error::io("WavFrameの配置場所を取得できません。", e))?;
        let path = env::var_os("PATH");
        Ok(Self {
            ffmpeg: find("ffmpeg", exe.parent(), path.clone())?,
            ffprobe: find("ffprobe", exe.parent(), path)?,
        })
    }

    pub fn prepare_video(
        &self,
        container: Container,
        requested: VideoEncoding,
        cancel: &AtomicBool,
    ) -> Result<EncoderStatus> {
        let muxers = run(
            &self.ffmpeg,
            &args(&["-hide_banner", "-muxers"]),
            "FFmpegの出力形式を確認できません。",
            cancel,
        )?;
        let list = String::from_utf8_lossy(&muxers);
        for muxer in [container.muxer(), "data"] {
            if !list.lines().any(|line| {
                line.split_whitespace()
                    .nth(1)
                    .is_some_and(|names| names.split(',').any(|name| name == muxer))
            }) {
                return Err(Error::new(format!(
                    "このFFmpegには必要な出力形式 {muxer} がありません。"
                )));
            }
        }
        let encoders = run(
            &self.ffmpeg,
            &args(&["-hide_banner", "-encoders"]),
            "FFmpegのエンコーダーを確認できません。",
            cancel,
        )?;
        encoder::select(
            requested,
            &String::from_utf8_lossy(&encoders),
            cancel,
            |candidate| {
                let input = format!(
                    "color=c=black:s=1920x1080:r=30,format={}",
                    candidate.pixel_format()
                );
                let mut command = ffmpeg_args();
                command.extend(args(&["-f", "lavfi", "-i", &input, "-frames:v", "2"]));
                add_video_encoder(&mut command, candidate);
                command.extend(args(&["-abort_on", "empty_output", "-f", "null", "-"]));
                let context = format!(
                    "{}でH.264の試験エンコードに失敗しました。",
                    candidate.label()
                );
                run(&self.ffmpeg, &command, &context, cancel)?;
                Ok(())
            },
        )
    }

    fn probe(
        &self,
        path: &Path,
        input: &[&str],
        context: &str,
        cancel: &AtomicBool,
    ) -> Result<Probe> {
        let mut command = args(&[
            "-v",
            "error",
            "-show_streams",
            "-of",
            "json",
            "-protocol_whitelist",
            "file",
        ]);
        command.extend(args(input));
        command.push(path.as_os_str().to_owned());
        let bytes = run(&self.ffprobe, &command, context, cancel)?;
        serde_json::from_slice(&bytes).map_err(|e| Error {
            message: context.into(),
            diagnostic: e.to_string(),
        })
    }

    pub fn check_image(&self, path: &Path, cancel: &AtomicBool) -> Result<()> {
        let context = format!("PNG・JPEG・WebP画像を読み取れません：{}", path.display());
        if !path.is_file() {
            return Err(Error::new(context));
        }
        let mut magic = [0; 12];
        File::open(path)
            .and_then(|mut file| file.read_exact(&mut magic))
            .map_err(|e| Error::io(&context, e))?;
        let codec = if magic.starts_with(b"\x89PNG\r\n\x1a\n") {
            "png"
        } else if magic.starts_with(&[0xff, 0xd8, 0xff]) {
            "mjpeg"
        } else if magic.starts_with(b"RIFF") && &magic[8..] == b"WEBP" {
            "webp"
        } else {
            return Err(Error::new(context));
        };
        let probe = self.probe(path, &[], &context, cancel)?;
        if !matches!(probe.streams.as_slice(), [stream] if stream.codec_name.as_deref() == Some(codec)
            && stream.width.unwrap_or_default() > 0 && stream.height.unwrap_or_default() > 0)
        {
            return Err(Error::new(context));
        }
        // Probe validates the header; decode one image to catch corrupt pixel data before processing.
        let mut command = ffmpeg_args();
        command.extend(args(&["-f", "image2", "-pattern_type", "none", "-i"]));
        command.push(path.as_os_str().to_owned());
        command.extend(args(&[
            "-map",
            "0:v:0",
            "-frames:v",
            "1",
            "-f",
            "null",
            "-",
        ]));
        run(&self.ffmpeg, &command, &context, cancel)?;
        Ok(())
    }

    pub fn decode_mp3(&self, path: &Path, folder: &Path, cancel: &AtomicBool) -> Result<Wave> {
        let context = format!("MP3を読み取れません：{}", path.display());
        if !path.is_file() {
            return Err(Error::new(context));
        }
        let probe = self.probe(path, &["-f", "mp3"], &context, cancel)?;
        let audio = probe
            .streams
            .iter()
            .find(|stream| stream.codec_type == "audio");
        if audio.and_then(|stream| stream.codec_name.as_deref()) != Some("mp3") {
            return Err(Error::new(context));
        }

        let decoded = temporary(folder)?.into_temp_path();
        let mut command = ffmpeg_args();
        command.extend(args(&["-protocol_whitelist", "file", "-f", "mp3", "-i"]));
        command.push(path.as_os_str().to_owned());
        command.extend(args(&[
            "-map",
            "0:a:0",
            "-map_metadata",
            "-1",
            "-c:a",
            "pcm_s24le",
            "-rf64",
            "auto",
            "-abort_on",
            "empty_output",
            "-f",
            "wav",
        ]));
        command.push(decoded.as_os_str().to_owned());
        run(&self.ffmpeg, &command, &context, cancel)?;
        Wave::from_decoded(path, decoded, cancel)
    }

    fn convert_wave(
        &self,
        wave: &Wave,
        target: Spec,
        raw: &Path,
        cancel: &AtomicBool,
        mut progress: impl FnMut(u64),
    ) -> Result<u64> {
        let mut filters = Vec::new();
        if wave.spec.channels != target.channels {
            filters.push("pan=stereo|c0=c0|c1=c0".to_owned());
        }
        let frames = (u128::from(wave.frames()) * u128::from(target.rate))
            .div_ceil(u128::from(wave.spec.rate));
        let bytes = u64::try_from(frames * u128::from(target.align()))
            .map_err(|_| Error::new("変換後のWAVが大きすぎます。"))?;
        wav::header(target, bytes)?;
        if wave.spec.rate != target.rate {
            // Supply the filter's tail even for clips shorter than its delay, then
            // keep exactly the target-length sample sequence, not the padding.
            filters.push("apad=pad_len=64".into());
            filters.push(format!("aresample={}:dither_method=none", target.rate));
            filters.push(format!("atrim=end_sample={frames}"));
        }
        let mut command = ffmpeg_args();
        command.extend(args(&["-progress", "pipe:1", "-f", "wav", "-i"]));
        command.push(wave.input_path().as_os_str().to_owned());
        command.extend(args(&["-map", "0:a:0"]));
        if !filters.is_empty() {
            command.push("-af".into());
            command.push(filters.join(",").into());
        }
        command.extend(args(&["-c:a", target.codec(), "-f", "data"]));
        command.push(raw.as_os_str().to_owned());
        run_with_progress(
            &self.ffmpeg,
            &command,
            &format!("PCMを変換できません：{}", wave.path.display()),
            cancel,
            "out_time_us=",
            |elapsed| {
                let samples = u128::from(elapsed) * u128::from(target.rate) / 1_000_000;
                progress((samples.min(frames) * u128::from(target.align())) as u64);
            },
        )?;
        if raw
            .metadata()
            .map_err(|e| Error::io("変換したPCMを確認できません。", e))?
            .len()
            != bytes
        {
            return Err(Error::new("変換後のPCMのサンプル数が予定と一致しません。"));
        }
        Ok(bytes)
    }

    pub fn video(
        &self,
        wave: &Wave,
        image: &Path,
        target: VideoTarget<'_>,
        cancel: &AtomicBool,
        mut progress: impl FnMut(f32),
    ) -> Result<()> {
        let VideoTarget {
            output,
            container,
            encoder,
        } = target;
        if wave.spec.bits != wave.spec.storage {
            return Err(Error::new("有効ビット深度と格納幅が異なるWAVを、ビット深度を維持したまま動画に格納できません。"));
        }
        let context = video_error(container);
        let source = self.probe(
            wave.input_path(),
            &["-f", "wav"],
            "FFprobeで入力のPCMを確認できません。",
            cancel,
        )?;
        let conventional = matches!((wave.spec.channels, wave.spec.mask), (1, 4) | (2, 3));
        let stream = audio(&source, wave.spec)
            .filter(|stream| match wave.spec.mask {
                0 => channel_layout(stream).is_none(),
                _ if conventional => true,
                _ => channel_layout(stream).is_some(),
            })
            .ok_or_else(|| Error::new("FFmpegが入力のPCM仕様を正しく読み取れません。"))?;
        let frames = (u128::from(wave.frames()) * 30).div_ceil(u128::from(wave.spec.rate));
        let repeats = i32::try_from(frames - 1)
            .map_err(|_| Error::new("音声が長すぎて静止画のフレーム数を指定できません。"))?;
        let pixel_format = encoder.pixel_format();
        let filter = format!(
            "format=gbrap,premultiply=inplace=1,format=rgb24,scale=w='max(1,trunc(iw*min(1,min(1920/iw,1080/ih))))':h='max(1,trunc(ih*min(1,min(1920/iw,1080/ih))))',pad=1920:1080:(ow-iw)/2:(oh-ih)/2:black,setsar=1,format={pixel_format},loop=loop={repeats}:size=1:start=0,setpts=N"
        );
        let mut command = ffmpeg_args();
        command.extend(args(&["-progress", "pipe:1"]));
        command.extend(args(&[
            "-f",
            "image2",
            "-pattern_type",
            "none",
            "-framerate",
            "30",
            "-i",
        ]));
        command.push(image.as_os_str().to_owned());
        command.extend(args(&["-f", "wav", "-i"]));
        command.push(wave.input_path().as_os_str().to_owned());
        command.extend(args(&[
            "-map",
            "0:v:0",
            "-map",
            "1:a:0",
            "-map_metadata",
            "-1",
            "-vf",
        ]));
        command.push(filter.into());
        add_video_encoder(&mut command, encoder);
        command.extend(args(&["-c:a", "copy"]));
        if container == Container::Mov {
            // The movie header must represent audio sample boundaries exactly.
            let timescale = u64::from(wave.spec.rate) * 30 / gcd(wave.spec.rate, 30);
            let timescale = i32::try_from(timescale).map_err(|_| {
                Error::new("MOVに必要なタイムスケールが上限を超えます。MKVも試せます。")
            })?;
            command.extend(args(&[
                "-movie_timescale",
                &timescale.to_string(),
                "-use_editlist",
                "0",
            ]));
        }
        command.extend(args(&["-f", container.muxer()]));
        command.push(output.as_os_str().to_owned());
        run_with_progress(
            &self.ffmpeg,
            &command,
            &context,
            cancel,
            "frame=",
            |encoded| {
                progress(0.9 * (encoded as f32 / frames as f32).min(1.0));
            },
        )?;
        progress(0.92);

        let result = self.probe(output, &[], &context, cancel)?;
        let verified_audio = audio(&result, wave.spec).is_some_and(|out| {
            if conventional {
                normalized_layout(out) == normalized_layout(stream)
            } else {
                channel_layout(out) == channel_layout(stream)
            }
        });
        let verified_video = result
            .streams
            .iter()
            .filter(|s| s.codec_type == "video")
            .count()
            == 1
            && result.streams.iter().any(|s| {
                s.codec_name.as_deref() == Some("h264")
                    && s.width == Some(1920)
                    && s.height == Some(1080)
                    && s.r_frame_rate.as_deref() == Some("30/1")
            });
        if !verified_audio || !verified_video {
            return Err(Error {
                message: context,
                diagnostic: "出力のPCM仕様または映像仕様が要求どおりではありません。".into(),
            });
        }

        let scratch = temporary(output.parent().expect("staged output folder"))?.into_temp_path();
        let mut command = ffmpeg_args();
        command.push("-i".into());
        command.push(output.as_os_str().to_owned());
        command.extend(args(&["-map", "0:a:0", "-c:a", "copy", "-f", "data"]));
        command.push(scratch.as_os_str().to_owned());
        run(&self.ffmpeg, &command, &context, cancel)?;
        if !pcm_matches(wave, &scratch, cancel)? {
            return Err(Error {
                message: context,
                diagnostic: "取り出したPCMのサンプル列またはサンプル数が入力のPCMと一致しません。"
                    .into(),
            });
        }
        progress(0.99);
        Ok(())
    }
}

fn add_video_encoder(command: &mut Vec<OsString>, encoder: VideoEncoding) {
    command.extend(args(&["-c:v", encoder.codec(), "-bf", "0"]));
    command.extend(args(encoder.options()));
}

fn ffmpeg_args() -> Vec<OsString> {
    args(&[
        "-hide_banner",
        "-loglevel",
        "error",
        "-nostdin",
        "-y",
        "-xerror",
    ])
}

fn gcd(a: u32, b: u32) -> u64 {
    if b == 0 {
        u64::from(a)
    } else {
        gcd(b, a % b)
    }
}

fn normalized_layout(stream: &Stream) -> Option<&str> {
    match (channel_layout(stream), stream.channels) {
        (None, Some(1)) => Some("mono"),
        (None, Some(2)) => Some("stereo"),
        (layout, _) => layout,
    }
}

fn channel_layout(stream: &Stream) -> Option<&str> {
    stream
        .channel_layout
        .as_deref()
        .filter(|layout| *layout != "unknown")
}

fn audio(probe: &Probe, spec: Spec) -> Option<&Stream> {
    let mut audio = probe.streams.iter().filter(|s| s.codec_type == "audio");
    let stream = audio.next()?;
    let bits = stream
        .bits_per_raw_sample
        .as_deref()
        .and_then(|value| value.parse::<u16>().ok())
        .filter(|&bits| bits != 0)
        .or(stream.bits_per_sample);
    (audio.next().is_none()
        && stream.codec_name.as_deref() == Some(spec.codec())
        && stream.channels == Some(spec.channels)
        && stream
            .sample_rate
            .as_deref()
            .and_then(|value| value.parse().ok())
            == Some(spec.rate)
        && bits == Some(spec.bits))
    .then_some(stream)
}

fn pcm_matches(wave: &Wave, raw: &Path, cancel: &AtomicBool) -> Result<bool> {
    let context = "動画のPCMデータを検証できません。";
    let mut actual = File::open(raw).map_err(|e| Error::io(context, e))?;
    if actual.metadata().map_err(|e| Error::io(context, e))?.len() != wave.bytes {
        return Ok(false);
    }
    let mut expected = wave.samples()?;
    let mut left = wave.bytes;
    let mut reference = vec![0; 256 * 1024];
    let mut output = vec![0; reference.len()];
    while left != 0 {
        check_cancel(cancel)?;
        let len = left.min(reference.len() as u64) as usize;
        expected
            .read_exact(&mut reference[..len])
            .map_err(|e| Error::io(context, e))?;
        actual
            .read_exact(&mut output[..len])
            .map_err(|e| Error::io(context, e))?;
        if reference[..len] != output[..len] {
            return Ok(false);
        }
        left -= len as u64;
    }
    Ok(true)
}

pub(crate) fn merge(
    waves: &[Wave],
    target: Spec,
    tools: Option<&Tools>,
    output: &mut File,
    folder: &Path,
    cancel: &AtomicBool,
    mut progress: impl FnMut(&Path, f32),
) -> Result<()> {
    let (bytes, conversion_bytes) = waves
        .iter()
        .try_fold((0u64, 0u64), |(total, converted), wave| {
            let frames = (u128::from(wave.frames()) * u128::from(target.rate))
                .div_ceil(u128::from(wave.spec.rate));
            let bytes = u64::try_from(frames * u128::from(target.align())).ok()?;
            let conversion = if wave.spec == target { 0 } else { bytes };
            Some((
                total.checked_add(bytes)?,
                converted.checked_add(conversion)?,
            ))
        })
        .ok_or_else(|| Error::new("連結結果が大きすぎます。"))?;
    let header = wav::header(target, bytes)?;
    let total_work = bytes + conversion_bytes;
    let context = "連結したWAVを書き込めません。";
    output
        .write_all(&header)
        .map_err(|e| Error::io(context, e))?;
    let mut finished = 0;
    let mut last_percent = 0;
    for wave in waves {
        check_cancel(cancel)?;
        progress(&wave.path, last_percent as f32 / 100.0);
        let mut advanced = |count| {
            finished += count;
            let percent = finished * 99 / total_work;
            if percent > last_percent {
                progress(&wave.path, percent as f32 / 100.0);
                last_percent = percent;
            }
        };
        if wave.spec == target {
            wav::copy_exact(
                wave.samples()?,
                &mut *output,
                wave.bytes,
                cancel,
                &mut advanced,
            )?;
        } else {
            let raw = temporary(folder)?.into_temp_path();
            let tools = tools.ok_or_else(|| Error::new("PCM変換に必要なFFmpegがありません。"))?;
            let mut converted = 0;
            let count = tools.convert_wave(wave, target, &raw, cancel, |position| {
                advanced(position - converted);
                converted = position;
            })?;
            advanced(count - converted);
            let source = File::open(&raw).map_err(|e| Error::io("変換したPCMを開けません。", e))?;
            wav::copy_exact(source, &mut *output, count, cancel, &mut advanced)?;
        }
    }
    if bytes % 2 != 0 {
        output.write_all(&[0]).map_err(|e| Error::io(context, e))?;
    }
    let actual = output
        .seek(SeekFrom::End(0))
        .map_err(|e| Error::io(context, e))?;
    if actual != header.len() as u64 + bytes + (bytes & 1) {
        return Err(Error::new("連結したWAVのサンプル数が予定と一致しません。"));
    }
    Ok(())
}
