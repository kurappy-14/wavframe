pub use crate::encoder::{EncoderStatus, VideoEncoding};
use crate::media::{self, Tools, VideoTarget};
use crate::output;
use crate::process::check_cancel;
use crate::wav::{self, Wave};
use crate::{Error, Result};
use same_file::Handle;
use std::env;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum Mode {
    #[default]
    Merge,
    Video,
    Batch,
}

impl Mode {
    pub fn label(self) -> &'static str {
        match self {
            Self::Merge => "WAV連結",
            Self::Video => "動画作成",
            Self::Batch => "動画一括作成",
        }
    }

    pub fn uses_image(self) -> bool {
        self != Self::Merge
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum Container {
    #[default]
    Mov,
    Mkv,
}

impl Container {
    pub fn label(self) -> &'static str {
        match self {
            Self::Mov => "MOV",
            Self::Mkv => "MKV",
        }
    }

    pub(crate) fn other(self) -> Self {
        match self {
            Self::Mov => Self::Mkv,
            Self::Mkv => Self::Mov,
        }
    }

    pub(crate) fn muxer(self) -> &'static str {
        match self {
            Self::Mov => "mov",
            Self::Mkv => "matroska",
        }
    }

    fn extension(self) -> &'static str {
        match self {
            Self::Mov => "mov",
            Self::Mkv => "mkv",
        }
    }
}

pub struct Request {
    pub mode: Mode,
    pub waves: Vec<PathBuf>,
    pub image: Option<PathBuf>,
    pub folder: PathBuf,
    pub container: Container,
    pub video_encoding: VideoEncoding,
}

pub enum Question {
    Convert {
        inputs: Vec<(PathBuf, String)>,
        output: String,
    },
    Overwrite(PathBuf),
}

#[derive(Clone, Copy)]
pub enum Decision {
    Approve,
    Skip,
    Stop,
}

pub struct Progress {
    pub current: PathBuf,
    pub completed: usize,
    pub total: usize,
    pub item_fraction: f32,
    pub video_encoder: Option<Arc<EncoderStatus>>,
}

impl Progress {
    pub fn fraction(&self) -> f32 {
        (self.completed as f32 + self.item_fraction) / self.total as f32
    }
}

pub enum Outcome {
    Success,
    Skipped,
    Failed(Error),
}

pub struct Item {
    pub input: Option<PathBuf>,
    pub output: PathBuf,
    pub outcome: Outcome,
}

#[derive(Default)]
pub struct Report {
    pub items: Vec<Item>,
    pub stopped: bool,
    pub video_encoder: Option<Arc<EncoderStatus>>,
}

pub fn is_wave(path: &Path) -> bool {
    has_extension(path, &["wav"])
}

pub const AUDIO_EXTENSIONS: &[&str] = &["wav", "mp3"];
pub const IMAGE_EXTENSIONS: &[&str] = &["png", "jpg", "jpeg", "webp"];

pub fn is_audio(path: &Path) -> bool {
    has_extension(path, AUDIO_EXTENSIONS)
}

pub fn is_image(path: &Path) -> bool {
    has_extension(path, IMAGE_EXTENSIONS)
}

fn has_extension(path: &Path, extensions: &[&str]) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| {
            extensions
                .iter()
                .any(|candidate| ext.eq_ignore_ascii_case(candidate))
        })
}

impl Request {
    pub fn validate(&self) -> Result<()> {
        match self.mode {
            Mode::Merge if self.waves.len() < 2 => {
                return Err(Error::new("WAV連結には音声ファイルが2本以上必要です。"))
            }
            Mode::Video if self.waves.len() != 1 => {
                return Err(Error::new(
                    "動画作成には音声ファイルがちょうど1本必要です。",
                ))
            }
            Mode::Batch if self.waves.len() < 2 => {
                return Err(Error::new(
                    "動画一括作成には音声ファイルが2本以上必要です。",
                ))
            }
            _ => {}
        }
        if self.mode.uses_image() && !self.image.as_ref().is_some_and(|path| is_image(path)) {
            return Err(Error::new(
                "動画を作るにはPNG・JPEG・WebPのいずれかの画像が1枚必要です。",
            ));
        }
        if self.folder.as_os_str().is_empty() {
            return Err(Error::new("出力フォルダを指定してください。"));
        }
        if let Some(path) = self.waves.iter().find(|path| !is_audio(path)) {
            return Err(Error::new(format!(
                "非対応の入力形式です：{}",
                path.display()
            )));
        }
        Ok(())
    }
}

/// Process a snapshot of the UI inputs. The callbacks run on the calling thread.
pub fn run(
    mut request: Request,
    cancel: &AtomicBool,
    mut progress: impl FnMut(Progress),
    mut decide: impl FnMut(Question) -> Decision,
) -> Result<Report> {
    request.validate()?;
    let cwd =
        env::current_dir().map_err(|e| Error::io("入力または出力のパスを解決できません。", e))?;
    for path in &mut request.waves {
        *path = cwd.join(&*path);
    }
    request.folder = cwd.join(&request.folder);
    request.image = request
        .image
        .filter(|_| request.mode.uses_image())
        .map(|path| cwd.join(path));
    let mut report = Report::default();
    let result = run_inner(&request, cancel, &mut progress, &mut decide, &mut report);
    if cancel.load(Ordering::Relaxed) {
        report.stopped = true;
    } else {
        result?;
    }
    Ok(report)
}

fn run_inner(
    request: &Request,
    cancel: &AtomicBool,
    progress: &mut impl FnMut(Progress),
    decide: &mut impl FnMut(Question) -> Decision,
    report: &mut Report,
) -> Result<()> {
    check_cancel(cancel)?;
    let total = if request.mode == Mode::Merge {
        1
    } else {
        request.waves.len()
    };
    let protected: Vec<_> = request
        .waves
        .iter()
        .chain(request.image.iter())
        .filter_map(|path| Handle::from_path(path).ok())
        .collect();
    if let Some(image) = &request.image {
        progress(Progress {
            current: image.clone(),
            completed: 0,
            total,
            item_fraction: 0.0,
            video_encoder: None,
        });
        let tools = Tools::discover()?;
        let status =
            Arc::new(tools.prepare_video(request.container, request.video_encoding, cancel)?);
        report.video_encoder = Some(Arc::clone(&status));
        progress(Progress {
            current: image.clone(),
            completed: 0,
            total,
            item_fraction: 0.0,
            video_encoder: Some(Arc::clone(&status)),
        });
        tools.check_image(image, cancel)?;
        for (index, path) in request.waves.iter().enumerate() {
            check_cancel(cancel)?;
            let output = request
                .folder
                .join(path.file_name().expect("audio file name"))
                .with_extension(request.container.extension());
            let mut item_progress = |item_fraction| {
                progress(Progress {
                    current: path.clone(),
                    completed: index,
                    total,
                    item_fraction,
                    video_encoder: Some(Arc::clone(&status)),
                })
            };
            item_progress(0.0);
            let item = Task {
                output,
                input: Some(path.clone()),
                protected: &protected,
                cancel,
            };
            if !item.run(report, decide, |staged| {
                let wave = if is_wave(path) {
                    Wave::open(path, cancel)?
                } else {
                    tools.decode_mp3(path, &request.folder, cancel)?
                };
                tools.video(
                    &wave,
                    image,
                    VideoTarget {
                        output: staged.path(),
                        container: request.container,
                        encoder: status.actual,
                    },
                    cancel,
                    item_progress,
                )
            }) {
                break;
            }
        }
        return Ok(());
    }

    let mut tools = None;
    let mut waves = Vec::with_capacity(request.waves.len());
    for path in &request.waves {
        progress(Progress {
            current: path.clone(),
            completed: 0,
            total,
            item_fraction: 0.0,
            video_encoder: None,
        });
        let wave = if is_wave(path) {
            Wave::open(path, cancel)?
        } else {
            if tools.is_none() {
                tools = Some(Tools::discover()?);
            }
            tools
                .as_ref()
                .expect("FFmpeg tools discovered")
                .decode_mp3(path, &request.folder, cancel)?
        };
        waves.push(wave);
    }
    let target = wav::merge_spec(&waves)?;
    let needs_conversion = waves.iter().any(|wave| wave.spec != target);
    if needs_conversion {
        check_cancel(cancel)?;
        let question = Question::Convert {
            inputs: waves
                .iter()
                .map(|wave| (wave.path.clone(), wave.spec.to_string()))
                .collect(),
            output: target.to_string(),
        };
        if !matches!(decide(question), Decision::Approve) {
            report.stopped = true;
            return Ok(());
        }
        if tools.is_none() {
            tools = Some(Tools::discover()?);
        }
    }
    let item = Task {
        output: request.folder.join("merged.wav"),
        input: None,
        protected: &protected,
        cancel,
    };
    item.run(report, decide, |staged| {
        media::merge(
            &waves,
            target,
            tools.as_ref(),
            staged.as_file_mut(),
            &request.folder,
            cancel,
            |path, item_fraction| {
                progress(Progress {
                    current: path.to_owned(),
                    completed: 0,
                    total,
                    item_fraction,
                    video_encoder: None,
                });
            },
        )
    });
    Ok(())
}

struct Task<'a> {
    output: PathBuf,
    input: Option<PathBuf>,
    protected: &'a [Handle],
    cancel: &'a AtomicBool,
}

impl Task<'_> {
    fn run(
        self,
        report: &mut Report,
        decide: &mut impl FnMut(Question) -> Decision,
        write: impl FnOnce(&mut tempfile::NamedTempFile) -> Result<()>,
    ) -> bool {
        let outcome = self.write(decide, write);
        // A successfully committed file still counts if cancellation was requested
        // immediately after the final move.
        let outcome = match outcome {
            Ok(Some(outcome)) => outcome,
            Ok(None) => {
                report.stopped = true;
                return false;
            }
            Err(_) if self.cancel.load(Ordering::Relaxed) => {
                report.stopped = true;
                return false;
            }
            Err(error) => Outcome::Failed(error),
        };
        report.items.push(Item {
            input: self.input,
            output: self.output,
            outcome,
        });
        true
    }

    fn write(
        &self,
        decide: &mut impl FnMut(Question) -> Decision,
        write: impl FnOnce(&mut tempfile::NamedTempFile) -> Result<()>,
    ) -> Result<Option<Outcome>> {
        check_cancel(self.cancel)?;
        let existing = output::existing(&self.output, self.protected)?;
        if existing.is_some() {
            match decide(Question::Overwrite(self.output.clone())) {
                Decision::Approve => {}
                Decision::Skip => return Ok(Some(Outcome::Skipped)),
                Decision::Stop => return Ok(None),
            }
        }
        check_cancel(self.cancel)?;
        let folder = self.output.parent().expect("absolute output path");
        let mut temp = output::temporary(folder)?;
        write(&mut temp)?;
        let temp = temp.into_temp_path();
        File::options()
            .write(true)
            .open(&temp)
            .and_then(|file| file.sync_all())
            .map_err(|e| Error::io("一時ファイルをディスクに保存できません。", e))?;
        check_cancel(self.cancel)?;
        output::commit(temp, &self.output, existing, self.protected)?;
        Ok(Some(Outcome::Success))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::io::Write;

    #[test]
    fn failed_or_cancelled_write_discards_only_the_staged_file() {
        let directory = tempfile::tempdir().unwrap();
        let output = directory.path().join("existing.mov");
        fs::write(&output, b"existing").unwrap();
        for cancel_mid_write in [false, true] {
            let token = AtomicBool::new(false);
            let task = Task {
                output: output.clone(),
                input: None,
                protected: &[],
                cancel: &token,
            };
            let mut report = Report::default();
            task.run(&mut report, &mut |_| Decision::Approve, |temp| {
                temp.write_all(b"partially written").unwrap();
                if cancel_mid_write {
                    token.store(true, Ordering::Relaxed);
                    Ok(())
                } else {
                    Err(Error::new("simulated write failure"))
                }
            });
            assert_eq!(report.stopped, cancel_mid_write);
            if !cancel_mid_write {
                assert!(matches!(report.items[0].outcome, Outcome::Failed(_)));
            }
            assert_eq!(fs::read(&output).unwrap(), b"existing");
            assert_eq!(directory.path().read_dir().unwrap().count(), 1);
        }
    }
}
