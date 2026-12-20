use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use tempfile::TempDir;
use wavframe::job::{
    self, Container, Decision, Mode, Outcome, Question, Report, Request, VideoEncoding,
};

fn fixture() -> TempDir {
    tempfile::Builder::new()
        .prefix("音声 テスト ")
        .tempdir()
        .unwrap()
}

fn wave(path: &Path, rate: u32, bits: u16, channels: u16, floating: bool, samples: &[u8]) {
    let align = channels * (bits / 8);
    let padding = samples.len() % 2;
    let mut file = fs::File::create(path).unwrap();
    file.write_all(b"RIFF").unwrap();
    file.write_all(&(36 + samples.len() as u32 + padding as u32).to_le_bytes())
        .unwrap();
    file.write_all(b"WAVEfmt ").unwrap();
    file.write_all(&16u32.to_le_bytes()).unwrap();
    for value in [if floating { 3u16 } else { 1 }, channels] {
        file.write_all(&value.to_le_bytes()).unwrap();
    }
    file.write_all(&rate.to_le_bytes()).unwrap();
    file.write_all(&(rate * u32::from(align)).to_le_bytes())
        .unwrap();
    file.write_all(&align.to_le_bytes()).unwrap();
    file.write_all(&bits.to_le_bytes()).unwrap();
    file.write_all(b"data").unwrap();
    file.write_all(&(samples.len() as u32).to_le_bytes())
        .unwrap();
    file.write_all(samples).unwrap();
    if padding != 0 {
        file.write_all(&[0]).unwrap();
    }
}

fn chunk<'a>(file: &'a [u8], id: &[u8; 4]) -> &'a [u8] {
    let mut start = 12;
    while start + 8 <= file.len() {
        let size = u32::from_le_bytes(file[start + 4..start + 8].try_into().unwrap()) as usize;
        if &file[start..start + 4] == id {
            return &file[start + 8..start + 8 + size];
        }
        start += 8 + size + size % 2;
    }
    panic!("missing chunk {id:?}");
}

fn request(mode: Mode, waves: Vec<PathBuf>, folder: &Path) -> Request {
    Request {
        mode,
        waves,
        folder: folder.into(),
        image: None,
        container: Container::Mov,
        video_encoding: VideoEncoding::default(),
    }
}

fn run(request: Request, decide: impl FnMut(Question) -> Decision) -> Report {
    job::run(request, &AtomicBool::new(false), |_| {}, decide)
        .unwrap_or_else(|e| panic!("{}: {}", e.message, e.diagnostic))
}

fn no_question(_: Question) -> Decision {
    panic!("unexpected confirmation")
}

fn succeeded(report: &Report, count: usize) {
    assert_eq!(report.items.len(), count);
    for item in &report.items {
        match &item.outcome {
            Outcome::Success => {}
            Outcome::Skipped => panic!("unexpected skip: {:?}", item.output),
            Outcome::Failed(e) => panic!("{}: {}", e.message, e.diagnostic),
        }
    }
}

fn no_temps(path: &Path) {
    assert!(!path.read_dir().unwrap().any(|entry| entry
        .unwrap()
        .file_name()
        .to_string_lossy()
        .starts_with(".wavframe-")));
}

#[test]
fn reordered_same_format_is_byte_exact_and_overwrite_choices_keep_the_old_file() {
    let root = fixture();
    let a = root.path().join("先頭 A.wav");
    let b = root.path().join("末尾 B.WAV");
    let first = [0, 255, 21];
    let second = [111, 31, 77, 42];
    wave(&a, 8000, 8, 1, false, &first);
    wave(&b, 8000, 8, 1, false, &second);
    let req = || request(Mode::Merge, vec![b.clone(), a.clone()], root.path());
    let output = root.path().join("merged.wav");
    fs::write(&output, b"existing file").unwrap();
    let report = run(req(), |question| {
        assert!(matches!(question, Question::Overwrite(path) if path == output));
        Decision::Skip
    });
    assert!(matches!(report.items[0].outcome, Outcome::Skipped));
    assert_eq!(fs::read(&output).unwrap(), b"existing file");
    assert!(run(req(), |_| Decision::Stop).stopped);
    assert_eq!(fs::read(&output).unwrap(), b"existing file");
    succeeded(&run(req(), |_| Decision::Approve), 1);
    assert_eq!(
        chunk(&fs::read(output).unwrap(), b"data"),
        [second.as_slice(), first.as_slice()].concat()
    );
    no_temps(root.path());
}

#[test]
fn merging_reports_progress_as_pcm_is_written() {
    let root = fixture();
    let a = root.path().join("a.wav");
    let b = root.path().join("b.wav");
    let pcm = vec![128; 512 * 1024];
    for path in [&a, &b] {
        wave(path, 48000, 8, 1, false, &pcm);
    }
    let req = request(Mode::Merge, vec![a, b], root.path());
    let mut fractions = Vec::new();
    let report = job::run(
        req,
        &AtomicBool::new(false),
        |progress| {
            fractions.push(progress.fraction());
        },
        no_question,
    )
    .unwrap();
    succeeded(&report, 1);
    assert!(fractions.windows(2).all(|pair| pair[0] <= pair[1]));
    assert!(fractions
        .iter()
        .any(|&fraction| (0.0..0.5).contains(&fraction) && fraction > 0.0));
    assert_eq!(fractions.last(), Some(&0.99));
}

#[test]
fn overwrite_of_an_input_hardlink_is_refused() {
    let root = fixture();
    let a = root.path().join("a.wav");
    let b = root.path().join("b.wav");
    wave(&a, 48000, 16, 1, false, &[0, 100]);
    wave(&b, 48000, 16, 1, false, &[2, 100]);
    let output = root.path().join("merged.wav");
    fs::hard_link(&a, &output).unwrap();
    let report = run(
        request(Mode::Merge, vec![a.clone(), b], root.path()),
        no_question,
    );
    assert!(
        matches!(&report.items[0].outcome, Outcome::Failed(error) if error.message.contains("入力ファイル"))
    );
    assert_eq!(fs::read(&a).unwrap(), fs::read(output).unwrap());
}

#[test]
fn same_format_float_merge_copies_float_bits_including_signed_zero() {
    let root = fixture();
    let a = root.path().join("a.wav");
    let b = root.path().join("b.wav");
    let first = [0.125f32.to_le_bytes(), (-0.0f32).to_le_bytes()].concat();
    let second = [
        f32::from_bits(0x7fc0_4321).to_le_bytes(),
        (-0.5f32).to_le_bytes(),
    ]
    .concat();
    wave(&a, 48000, 32, 1, true, &first);
    wave(&b, 48000, 32, 1, true, &second);
    succeeded(
        &run(request(Mode::Merge, vec![a, b], root.path()), no_question),
        1,
    );
    let file = fs::read(root.path().join("merged.wav")).unwrap();
    assert_eq!(chunk(&file, b"data"), [first, second].concat());
    assert_eq!(chunk(&file, b"fact"), 4u32.to_le_bytes());
}

#[cfg(windows)]
#[test]
fn windows_replacement_failure_keeps_existing_file() {
    use std::os::windows::fs::OpenOptionsExt;

    let root = fixture();
    let a = root.path().join("a.wav");
    let b = root.path().join("b.wav");
    wave(&a, 48000, 16, 1, false, &[0, 100]);
    wave(&b, 48000, 16, 1, false, &[2, 100]);
    let output = root.path().join("merged.wav");
    fs::write(&output, b"existing").unwrap();
    // Allow the inspection handle, but deny any rename or delete.
    let lock = fs::OpenOptions::new()
        .read(true)
        .share_mode(1)
        .open(&output)
        .unwrap();
    let report = run(request(Mode::Merge, vec![a, b], root.path()), |question| {
        assert!(matches!(question, Question::Overwrite(_)));
        Decision::Approve
    });
    assert!(
        matches!(&report.items[0].outcome, Outcome::Failed(error) if error.message.contains("最終ファイル名"))
    );
    drop(lock);
    assert_eq!(fs::read(output).unwrap(), b"existing");
    no_temps(root.path());
}

#[test]
fn unreadable_truncated_and_mixed_float_inputs_are_refused() {
    let root = fixture();
    let a = root.path().join("a.wav");
    let b = root.path().join("b.wav");
    wave(&a, 48000, 16, 1, false, &[0, 100]);
    let req = || request(Mode::Merge, vec![a.clone(), b.clone()], root.path());
    let run_error = || {
        job::run(req(), &AtomicBool::new(false), |_| {}, no_question)
            .err()
            .unwrap()
    };
    assert!(run_error().message.contains("読み取れません"));
    fs::write(&b, &fs::read(&a).unwrap()[..45]).unwrap();
    assert!(run_error().message.contains("短い"));
    wave(&b, 48000, 32, 1, true, &0.25f32.to_le_bytes());
    assert!(run_error().message.contains("浮動小数点"));
    assert!(!root.path().join("merged.wav").exists());
}

#[test]
fn failure_to_create_output_is_reported() {
    let root = fixture();
    let a = root.path().join("a.wav");
    let b = root.path().join("b.wav");
    wave(&a, 48000, 16, 1, false, &[0, 100]);
    wave(&b, 48000, 16, 1, false, &[0, 100]);
    let report = run(
        request(Mode::Merge, vec![a, b], &root.path().join("missing folder")),
        no_question,
    );
    assert!(matches!(report.items[0].outcome, Outcome::Failed(_)));
    no_temps(root.path());
}

#[test]
fn cancellation_after_overwrite_confirmation_does_not_replace_existing_output() {
    let root = fixture();
    let a = root.path().join("a.wav");
    let b = root.path().join("b.wav");
    wave(&a, 48000, 16, 1, false, &[0, 100]);
    wave(&b, 48000, 16, 1, false, &[2, 100]);
    let output = root.path().join("merged.wav");
    fs::write(&output, b"keep").unwrap();
    let token = AtomicBool::new(false);
    let report = job::run(
        request(Mode::Merge, vec![a, b], root.path()),
        &token,
        |_| {},
        |question| {
            assert!(matches!(question, Question::Overwrite(_)));
            token.store(true, Ordering::Relaxed);
            Decision::Approve
        },
    )
    .unwrap();
    assert!(report.stopped);
    assert_eq!(fs::read(output).unwrap(), b"keep");
    no_temps(root.path());
}

fn ffmpeg_args(args: &[&str]) -> Command {
    let mut command = Command::new("ffmpeg");
    command
        .args(["-hide_banner", "-loglevel", "error", "-nostdin", "-y"])
        .args(args);
    command
}

fn command_output(command: &mut Command) -> Vec<u8> {
    let result = command.output().unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    result.stdout
}

fn image(path: &Path, width: u32, height: u32) {
    image::RgbImage::from_pixel(width, height, image::Rgb([235, 42, 29]))
        .save(path)
        .unwrap();
}

#[test]
#[ignore = "FFmpeg and FFprobe with libx264 must be on PATH"]
fn mixed_pcm_warns_then_uses_maximum_rate_and_depth_and_dual_mono() {
    let root = fixture();
    let a = root.path().join("96k 16bit mono.wav");
    let b = root.path().join("48k 24bit stereo.wav");
    // Both inputs are deliberately shorter than a typical resampler's filter delay.
    let mono = [0x00, 0x40, 0x00, 0x80, 0x01, 0x00];
    wave(&a, 96000, 16, 1, false, &mono);
    wave(&b, 48000, 24, 2, false, &[30, 10, 1, 40, 20, 2]);
    let req = || request(Mode::Merge, vec![a.clone(), b.clone()], root.path());
    let verify_warning = |decision| {
        move |question| {
            let Question::Convert { inputs, output } = question else {
                panic!("missing conversion confirmation");
            };
            assert_eq!(inputs.len(), 2);
            assert!(inputs[0].1.contains("96000 Hz / 16 bit"));
            assert!(inputs[1].1.contains("48000 Hz / 24 bit"));
            assert!(output.contains("96000 Hz / 24 bit / ステレオ"));
            decision
        }
    };
    assert!(run(req(), verify_warning(Decision::Stop)).stopped);
    let output = root.path().join("merged.wav");
    assert!(!output.exists());
    succeeded(&run(req(), verify_warning(Decision::Approve)), 1);
    let result = fs::read(output).unwrap();
    let format = chunk(&result, b"fmt ");
    assert_eq!(&format[2..8], &[2, 0, 0, 119, 1, 0]);
    assert_eq!(&format[14..16], &[24, 0]);
    let data = chunk(&result, b"data");
    assert_eq!(data.len(), 5 * 6);
    for (converted, original) in data.as_chunks::<6>().0.iter().zip(mono.as_chunks::<2>().0) {
        assert_eq!(&converted[..3], &[0, original[0], original[1]]);
        assert_eq!(&converted[..3], &converted[3..]);
    }
    no_temps(root.path());
}

fn extract_pcm(path: &Path, bits: u16) -> Vec<u8> {
    let codec = format!("pcm_s{bits}le");
    command_output(
        ffmpeg_args(&["-i"])
            .arg(path)
            .args(["-map", "0:a:0", "-c:a", &codec, "-f", "data", "-"]),
    )
}

fn mp3(path: &Path) {
    command_output(
        ffmpeg_args(&[
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:sample_rate=44100:duration=0.073",
            "-c:a",
            "libmp3lame",
            "-f",
            "mp3",
        ])
        .arg(path),
    );
}

#[test]
#[ignore = "FFmpeg with libmp3lame and FFprobe must be on PATH"]
fn mp3_and_wav_merge_in_order_after_pcm_conversion() {
    let root = fixture();
    let compressed = root.path().join("先頭 音声.MP3");
    let stereo = root.path().join("末尾 音声.wav");
    let tail = [1, 2, 3, 4, 5, 6];
    mp3(&compressed);
    wave(&stereo, 44100, 24, 2, false, &tail);
    let mono = extract_pcm(&compressed, 24);
    let (samples, remainder) = mono.as_chunks::<3>();
    assert!(!samples.is_empty() && remainder.is_empty());
    let mut expected = Vec::new();
    for sample in samples {
        expected.extend_from_slice(sample);
        expected.extend_from_slice(sample);
    }
    expected.extend(tail);

    let req = request(Mode::Merge, vec![compressed.clone(), stereo], root.path());
    let report = run(req, |question| {
        let Question::Convert { inputs, output } = question else {
            panic!("missing conversion confirmation");
        };
        assert_eq!(inputs[0].0, compressed);
        assert!(inputs[0].1.contains("44100 Hz / 24 bit / モノラル"));
        assert!(output.contains("44100 Hz / 24 bit / ステレオ"));
        Decision::Approve
    });
    succeeded(&report, 1);
    let output = fs::read(root.path().join("merged.wav")).unwrap();
    assert_eq!(chunk(&output, b"data"), expected);
    no_temps(root.path());
}

#[test]
#[ignore = "FFmpeg with libmp3lame and libx264 and FFprobe must be on PATH"]
fn mp3_video_and_batch_keep_decoded_pcm_and_reject_invalid_input() {
    let root = fixture();
    let compressed = root.path().join("音声.MP3");
    let invalid = root.path().join("壊れた.mp3");
    let picture = root.path().join("画像.webp");
    mp3(&compressed);
    fs::write(&invalid, b"not an MP3").unwrap();
    image(&picture, 95, 53);
    let pcm = extract_pcm(&compressed, 24);
    assert!(!pcm.is_empty());
    let frames = (pcm.len() as u64 / 3 * 30).div_ceil(44100);

    let mut single = request(Mode::Video, vec![compressed.clone()], root.path());
    single.image = Some(picture.clone());
    let report = run(single, no_question);
    succeeded(&report, 1);
    assert_eq!(extract_pcm(&report.items[0].output, 24), pcm);
    assert_eq!(video_frames(&report.items[0].output), frames);

    let mut batch = request(Mode::Batch, vec![invalid.clone(), compressed], root.path());
    batch.image = Some(picture);
    batch.container = Container::Mkv;
    let report = run(batch, no_question);
    assert_eq!(report.items.len(), 2);
    let Outcome::Failed(error) = &report.items[0].outcome else {
        panic!("invalid MP3 should fail");
    };
    assert!(error.message.contains("壊れた.mp3"));
    assert!(!invalid.with_extension("mkv").exists());
    assert!(matches!(report.items[1].outcome, Outcome::Success));
    assert_eq!(extract_pcm(&report.items[1].output, 24), pcm);
    assert_eq!(video_frames(&report.items[1].output), frames);
    no_temps(root.path());
}

fn video_frames(path: &Path) -> u64 {
    let data = command_output(
        Command::new("ffprobe")
            .args([
                "-v",
                "error",
                "-select_streams",
                "v:0",
                "-count_packets",
                "-show_entries",
                "stream=nb_read_packets",
                "-of",
                "default=noprint_wrappers=1:nokey=1",
            ])
            .arg(path),
    );
    String::from_utf8(data).unwrap().trim().parse().unwrap()
}

fn read_pixel(frame: &[u8], x: usize, y: usize) -> &[u8] {
    let offset = (y * 1920 + x) * 3;
    &frame[offset..offset + 3]
}

fn check_picture(path: &Path, small: bool) {
    let frame = command_output(ffmpeg_args(&["-i"]).arg(path).args([
        "-frames:v",
        "1",
        "-map",
        "0:v:0",
        "-c:v",
        "rawvideo",
        "-threads:v",
        "1",
        "-pix_fmt",
        "rgb24",
        "-f",
        "rawvideo",
        "-",
    ]));
    assert_eq!(frame.len(), 1920 * 1080 * 3);
    let colored = |x, y| {
        let pixel = read_pixel(&frame, x, y);
        assert!(pixel[0] > 190 && pixel[1] < 70, "{x},{y} {pixel:?}");
    };
    let black = |x, y| {
        let pixel = read_pixel(&frame, x, y);
        assert!(pixel.iter().all(|&c| c < 12), "{x},{y} {pixel:?}");
    };
    colored(960, 540);
    black(0, 0);
    black(1919, 1079);
    if small {
        colored(916, 517);
        colored(1004, 563);
        black(910, 510);
        black(1010, 570);
    } else {
        colored(1, 540);
        colored(1918, 540);
        black(960, 58);
        colored(960, 62);
        colored(960, 1017);
        black(960, 1021);
    }
}

#[test]
#[ignore = "FFmpeg and FFprobe with libx264 must be on PATH; available GPU backends are exercised"]
fn alternative_video_encoders_keep_pcm_and_frame_count() {
    let root = fixture();
    let input = root.path().join("高速化 24.wav");
    let picture = root.path().join("画像.png");
    let pcm: Vec<_> = (0..6434i32)
        .flat_map(|sample| {
            let [a, b, c, _] = sample.wrapping_mul(811127).to_le_bytes();
            [a, b, c]
        })
        .collect();
    wave(&input, 48000, 24, 2, false, &pcm);
    image(&picture, 95, 53);
    for (container, extension) in [(Container::Mov, "mov"), (Container::Mkv, "mkv")] {
        let output = input.with_extension(extension);
        for encoding in [
            VideoEncoding::CpuFast,
            VideoEncoding::GpuAuto,
            VideoEncoding::Nvidia,
            VideoEncoding::Amd,
            VideoEncoding::Intel,
            VideoEncoding::MediaFoundation,
        ] {
            let mut req = request(Mode::Video, vec![input.clone()], root.path());
            req.image = Some(picture.clone());
            req.container = container;
            req.video_encoding = encoding;
            let report = run(req, no_question);
            succeeded(&report, 1);
            let status = report.video_encoder.as_ref().unwrap();
            eprintln!(
                "{} / {} → {}",
                container.label(),
                encoding.label(),
                status.actual.label()
            );
            match &status.fallback {
                Some(fallback) => {
                    assert_ne!(encoding, VideoEncoding::CpuFast);
                    assert_eq!(status.actual, VideoEncoding::CpuFast);
                    assert!(!fallback.diagnostic.is_empty());
                }
                None if encoding == VideoEncoding::GpuAuto => assert!(!matches!(
                    status.actual,
                    VideoEncoding::GpuAuto | VideoEncoding::CpuFast | VideoEncoding::CpuStandard
                )),
                None => assert_eq!(status.actual, encoding),
            }
            assert_eq!(extract_pcm(&output, 24), pcm);
            assert_eq!(video_frames(&output), 3);
            fs::remove_file(&output).unwrap();
        }
    }
    no_temps(root.path());
}

#[test]
#[ignore = "FFmpeg and FFprobe with libx264 must be on PATH"]
fn video_batch_preserves_16_and_24_bit_pcm_and_pads_supported_images() {
    let root = fixture();
    let a = root.path().join("音声 16.wav");
    let b = root.path().join("音声 24.wav");
    let n = 1733i32;
    let first: Vec<_> = (0..n)
        .flat_map(|i| (i as i16).wrapping_mul(7987).to_le_bytes())
        .collect();
    let second: Vec<_> = (0..n * 2)
        .flat_map(|i| {
            let [a, b, c, _] = i.wrapping_mul(811127).to_le_bytes();
            [a, b, c]
        })
        .collect();
    wave(&a, 44100, 16, 1, false, &first);
    wave(&b, 48000, 24, 2, false, &second);
    for (container, extension, filename, small) in [
        (Container::Mov, "mov", "小 画像.png", true),
        (Container::Mkv, "mkv", "大 画像.jpeg", false),
        (Container::Mov, "mov", "小 画像.WEBP", true),
    ] {
        let picture = root.path().join(filename);
        if small {
            image(&picture, 95, 53);
        } else {
            image(&picture, 2400, 1200);
        }
        let mut req = request(Mode::Batch, vec![a.clone(), b.clone()], root.path());
        req.image = Some(picture);
        req.container = container;
        let mut encoding_reported = false;
        let report = job::run(
            req,
            &AtomicBool::new(false),
            |progress| {
                encoding_reported |=
                    (0.0..0.91).contains(&progress.item_fraction) && progress.item_fraction > 0.0
            },
            no_question,
        )
        .unwrap();
        succeeded(&report, 2);
        assert!(encoding_reported, "FFmpeg should report encoded frames");
        let output_a = a.with_extension(extension);
        let output_b = b.with_extension(extension);
        assert_eq!(extract_pcm(&output_a, 16), first);
        assert_eq!(extract_pcm(&output_b, 24), second);
        assert_eq!(video_frames(&output_a), 2);
        assert_eq!(video_frames(&output_b), 2);
        check_picture(&output_a, small);
        fs::remove_file(&output_a).unwrap();
        fs::remove_file(&output_b).unwrap();
    }
    no_temps(root.path());
}

#[test]
#[ignore = "FFmpeg and FFprobe with libx264 must be on PATH"]
fn batch_continues_after_failure_and_asks_about_name_collisions() {
    let root = fixture();
    let other = root.path().join("別フォルダ");
    fs::create_dir(&other).unwrap();
    let image_path = root.path().join("画像.png");
    image(&image_path, 24, 24);
    let invalid = root.path().join("壊れた.wav");
    let first = root.path().join("同じ.wav");
    let second = other.join("同じ.wav");
    let last = root.path().join("最後.wav");
    let first_data = &[0x00, 0x30];
    let second_data = &[0x00, 0x40];
    fs::write(&invalid, b"not a wav").unwrap();
    wave(&first, 48000, 16, 1, false, first_data);
    wave(&second, 48000, 16, 1, false, second_data);
    wave(&last, 48000, 16, 1, false, first_data);
    let output = first.with_extension("mov");
    let invalid_output = invalid.with_extension("mov");
    fs::write(&invalid_output, b"existing output").unwrap();
    for decision in [Decision::Skip, Decision::Stop, Decision::Approve] {
        let mut req = request(
            Mode::Batch,
            vec![invalid.clone(), first.clone(), second.clone(), last.clone()],
            root.path(),
        );
        req.image = Some(image_path.clone());
        let report = run(req, |question| match question {
            Question::Overwrite(path) if path == invalid_output => Decision::Approve,
            Question::Overwrite(path) if path == output => decision,
            _ => panic!("unexpected question"),
        });
        assert!(matches!(report.items[0].outcome, Outcome::Failed(_)));
        assert!(matches!(report.items[1].outcome, Outcome::Success));
        assert_eq!(fs::read(&invalid_output).unwrap(), b"existing output");
        match decision {
            Decision::Skip => {
                assert!(matches!(report.items[2].outcome, Outcome::Skipped));
                assert!(matches!(report.items[3].outcome, Outcome::Success));
                assert_eq!(extract_pcm(&output, 16), first_data);
            }
            Decision::Stop => {
                assert!(report.stopped);
                assert_eq!(report.items.len(), 2);
                assert!(!last.with_extension("mov").exists());
                assert_eq!(extract_pcm(&output, 16), first_data);
            }
            Decision::Approve => {
                assert!(matches!(report.items[2].outcome, Outcome::Success));
                assert!(matches!(report.items[3].outcome, Outcome::Success));
                assert_eq!(extract_pcm(&output, 16), second_data);
            }
        }
        fs::remove_file(&output).unwrap();
        if last.with_extension("mov").exists() {
            fs::remove_file(last.with_extension("mov")).unwrap();
        }
        no_temps(root.path());
    }
}
