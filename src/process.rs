use crate::{Error, Result};
use std::env;
use std::ffi::OsString;
use std::io::{self, BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

pub(crate) fn check_cancel(cancel: &AtomicBool) -> Result<()> {
    if cancel.load(Ordering::Relaxed) {
        return Err(Error::new("処理を中止しました。"));
    }
    Ok(())
}

pub(crate) fn find(name: &str, app_dir: Option<&Path>, path: Option<OsString>) -> Result<PathBuf> {
    let name = if cfg!(windows) {
        format!("{name}.exe")
    } else {
        name.to_owned()
    };
    let directories = app_dir
        .map(Path::to_path_buf)
        .into_iter()
        .chain(path.iter().flat_map(env::split_paths))
        .filter(|dir| !dir.as_os_str().is_empty());
    directories.map(|dir| dir.join(&name))
        .filter_map(|file| std::path::absolute(file).ok())
        .find(|file| file.is_file())
        .ok_or_else(|| Error::new(format!(
            "{name} が見つかりません。https://ffmpeg.org/download.html から Windows 用のビルドを入手し、ffmpeg.exe と ffprobe.exe を WavFrame.exe と同じフォルダに置くか、両方が入ったフォルダを PATH に追加してください。"
        )))
}

fn read_limited(mut stream: impl Read, limit: usize) -> io::Result<Vec<u8>> {
    let mut kept = Vec::new();
    let mut buffer = [0; 8192];
    loop {
        let count = stream.read(&mut buffer)?;
        if count == 0 {
            return Ok(kept);
        }
        let keep = count.min(limit.saturating_sub(kept.len()));
        kept.extend_from_slice(&buffer[..keep]);
    }
}

pub(crate) fn run(
    exe: &Path,
    args: &[OsString],
    context: &str,
    cancel: &AtomicBool,
) -> Result<Vec<u8>> {
    run_child(
        exe,
        args,
        context,
        cancel,
        |stdout| read_limited(stdout, 2 * 1024 * 1024),
        || {},
    )
}

pub(crate) fn run_with_progress(
    exe: &Path,
    args: &[OsString],
    context: &str,
    cancel: &AtomicBool,
    field: &'static str,
    mut progress: impl FnMut(u64),
) -> Result<()> {
    let latest = Arc::new(AtomicU64::new(0));
    let reader_latest = Arc::clone(&latest);
    let mut previous = 0;
    run_child(
        exe,
        args,
        context,
        cancel,
        move |stdout| {
            for line in BufReader::new(stdout).lines() {
                if let Some(count) = line?
                    .strip_prefix(field)
                    .and_then(|n| n.trim().parse().ok())
                {
                    reader_latest.fetch_max(count, Ordering::Relaxed);
                }
            }
            Ok(())
        },
        || {
            let count = latest.load(Ordering::Relaxed);
            if count != previous {
                progress(count);
                previous = count;
            }
        },
    )
}

fn run_child<T: Send + 'static>(
    exe: &Path,
    args: &[OsString],
    context: &str,
    cancel: &AtomicBool,
    read_stdout: impl FnOnce(ChildStdout) -> io::Result<T> + Send + 'static,
    mut tick: impl FnMut(),
) -> Result<T> {
    check_cancel(cancel)?;
    let mut command = Command::new(exe);
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x08000000); // CREATE_NO_WINDOW
    }
    let mut child = command.spawn().map_err(|e| {
        Error::io(
            format!("{context}：{} を起動できません。", exe.display()),
            e,
        )
    })?;
    let stdout = child.stdout.take().expect("piped stdout");
    let stderr = child.stderr.take().expect("piped stderr");
    let stdout = thread::spawn(move || read_stdout(stdout));
    let stderr = thread::spawn(move || read_limited(stderr, 128 * 1024));
    let status = loop {
        if cancel.load(Ordering::Relaxed) {
            let _ = child.kill();
            break child.wait();
        }
        tick();
        match child.try_wait() {
            Ok(None) => thread::sleep(Duration::from_millis(25)),
            Ok(Some(status)) => break Ok(status),
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                break Err(error);
            }
        }
    };
    let stdout = stdout.join().expect("stdout reader");
    let stderr = stderr.join().expect("stderr reader");
    check_cancel(cancel)?;
    tick();
    let status = status.map_err(|e| Error::io(context, e))?;
    let stderr = stderr.map_err(|e| Error::io(context, e))?;
    if !status.success() {
        return Err(Error {
            message: context.to_owned(),
            diagnostic: format!("{}\n{}", status, String::from_utf8_lossy(&stderr)),
        });
    }
    stdout.map_err(|e| Error::io(context, e))
}

pub(crate) fn args(values: &[&str]) -> Vec<OsString> {
    values.iter().map(OsString::from).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn discovery_prefers_app_directory_then_path_and_reports_missing() {
        let app = tempfile::tempdir().unwrap();
        let path_dir = tempfile::tempdir().unwrap();
        let path = || Some(env::join_paths([path_dir.path()]).unwrap());
        for tool in ["ffmpeg", "ffprobe"] {
            let name = if cfg!(windows) {
                format!("{tool}.exe")
            } else {
                tool.to_owned()
            };
            let err = find(tool, Some(app.path()), path()).unwrap_err();
            assert!(err.message.contains(&name));
            assert!(err.message.contains("https://ffmpeg.org/download.html"));
            let global = path_dir.path().join(&name);
            fs::write(&global, []).unwrap();
            assert_eq!(find(tool, Some(app.path()), path()).unwrap(), global);
            let sibling = app.path().join(&name);
            fs::write(&sibling, []).unwrap();
            assert_eq!(find(tool, Some(app.path()), path()).unwrap(), sibling);
        }
    }

    #[test]
    #[ignore = "FFmpeg must be on PATH"]
    fn cancelling_waits_for_ffmpeg_to_exit_and_releases_its_output() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("running.pcm");
        let token = AtomicBool::new(false);
        let exe = find("ffmpeg", None, env::var_os("PATH")).unwrap();
        let mut command = args(&[
            "-nostdin", "-y", "-re", "-f", "lavfi", "-i", "anullsrc", "-t", "30", "-f", "s16le",
        ]);
        command.push(path.as_os_str().to_owned());
        thread::scope(|scope| {
            let child = scope.spawn(|| run(&exe, &command, "FFmpeg test", &token));
            let deadline = std::time::Instant::now() + Duration::from_secs(10);
            while !path.metadata().is_ok_and(|metadata| metadata.len() > 0)
                && std::time::Instant::now() < deadline
                && !child.is_finished()
            {
                thread::sleep(Duration::from_millis(25));
            }
            let running =
                !child.is_finished() && path.metadata().is_ok_and(|metadata| metadata.len() > 0);
            token.store(true, Ordering::Relaxed);
            assert!(running, "FFmpeg did not start writing the test file");
            assert!(child.join().unwrap().unwrap_err().message.contains("中止"));
            fs::remove_file(&path).unwrap();
        });
    }
}
