use crate::process::check_cancel;
use crate::{Error, Result};
use std::sync::atomic::AtomicBool;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum VideoEncoding {
    #[default]
    CpuStandard,
    CpuFast,
    GpuAuto,
    Nvidia,
    Amd,
    Intel,
    MediaFoundation,
}

#[derive(Debug)]
pub struct EncoderStatus {
    pub actual: VideoEncoding,
    pub fallback: Option<Error>,
}

impl VideoEncoding {
    pub fn label(self) -> &'static str {
        match self {
            Self::CpuStandard => "CPU 標準（x264 medium）",
            Self::CpuFast => "CPU 高速（x264 veryfast）",
            Self::GpuAuto => "GPU 自動",
            Self::Nvidia => "NVIDIA NVENC",
            Self::Amd => "AMD AMF",
            Self::Intel => "Intel Quick Sync",
            Self::MediaFoundation => "Windows Media Foundation（GPU）",
        }
    }

    pub(crate) fn codec(self) -> &'static str {
        match self {
            Self::CpuStandard | Self::CpuFast => "libx264",
            Self::Nvidia => "h264_nvenc",
            Self::Amd => "h264_amf",
            Self::Intel => "h264_qsv",
            Self::MediaFoundation => "h264_mf",
            Self::GpuAuto => unreachable!("an encoder must be selected before encoding"),
        }
    }

    pub(crate) fn pixel_format(self) -> &'static str {
        match self {
            Self::CpuStandard | Self::CpuFast => "yuv420p",
            _ => "nv12",
        }
    }

    pub(crate) fn options(self) -> &'static [&'static str] {
        match self {
            Self::CpuStandard => &["-preset", "medium"],
            Self::CpuFast => &["-preset", "veryfast"],
            Self::Nvidia => &["-preset", "p4", "-rc", "vbr", "-cq", "23", "-b:v", "0"],
            Self::Amd => &[
                "-quality", "balanced", "-rc", "cqp", "-qp_i", "23", "-qp_p", "23",
            ],
            Self::Intel => &["-preset", "medium", "-global_quality", "23"],
            Self::MediaFoundation => &["-hw_encoding", "1", "-b:v", "4M"],
            Self::GpuAuto => unreachable!("an encoder must be selected before encoding"),
        }
    }

    fn candidates(self) -> &'static [Self] {
        match self {
            Self::CpuStandard | Self::CpuFast => &[],
            Self::GpuAuto => &[Self::Nvidia, Self::Intel, Self::Amd, Self::MediaFoundation],
            Self::Nvidia => &[Self::Nvidia],
            Self::Amd => &[Self::Amd],
            Self::Intel => &[Self::Intel],
            Self::MediaFoundation => &[Self::MediaFoundation],
        }
    }
}

pub(crate) fn select(
    requested: VideoEncoding,
    encoders: &str,
    cancel: &AtomicBool,
    mut probe: impl FnMut(VideoEncoding) -> Result<()>,
) -> Result<EncoderStatus> {
    let listed = |encoder: VideoEncoding| {
        encoders
            .lines()
            .any(|line| line.split_whitespace().nth(1) == Some(encoder.codec()))
    };
    let mut failures = Vec::new();
    for &candidate in requested.candidates() {
        check_cancel(cancel)?;
        if !listed(candidate) {
            failures.push(format!(
                "{}：FFmpegに {} がありません。",
                candidate.label(),
                candidate.codec()
            ));
            continue;
        }
        let result = probe(candidate);
        check_cancel(cancel)?;
        match result {
            Ok(()) => {
                return Ok(EncoderStatus {
                    actual: candidate,
                    fallback: None,
                })
            }
            Err(error) => failures.push(format!("{}\n{}", error.message, error.diagnostic)),
        }
    }
    let actual = if requested == VideoEncoding::CpuStandard {
        VideoEncoding::CpuStandard
    } else {
        VideoEncoding::CpuFast
    };
    if !listed(actual) {
        failures.push("CPU用のH.264エンコーダー libx264 がありません。".into());
        return Err(Error {
            message: "利用できるH.264エンコーダーがありません。FFmpegのビルドとGPUドライバーを確認してください。".into(),
            diagnostic: failures.join("\n\n"),
        });
    }
    let fallback = (!failures.is_empty()).then(|| Error {
        message: format!(
            "{}を利用できないため、{}に切り替えました。",
            requested.label(),
            actual.label()
        ),
        diagnostic: failures.join("\n\n"),
    });
    Ok(EncoderStatus { actual, fallback })
}

#[cfg(test)]
mod tests {
    use super::*;
    use VideoEncoding::*;

    #[test]
    fn auto_uses_first_working_gpu_without_requiring_x264() {
        let mut attempted = Vec::new();
        let status = select(
            GpuAuto,
            " V h264_nvenc\n V h264_amf\n V h264_mf",
            &AtomicBool::new(false),
            |encoder| {
                attempted.push(encoder);
                if encoder == Nvidia {
                    Err(Error::new("driver unavailable"))
                } else {
                    Ok(())
                }
            },
        )
        .unwrap();
        assert_eq!(status.actual, Amd);
        assert!(status.fallback.is_none());
        assert_eq!(attempted, [Nvidia, Amd]);
    }

    #[test]
    fn requested_gpu_failure_falls_back_to_cpu_fast_and_keeps_reason() {
        let status = select(
            Nvidia,
            " V libx264\n V h264_nvenc\n V h264_amf",
            &AtomicBool::new(false),
            |encoder| {
                assert_eq!(encoder, Nvidia);
                Err(Error::new("driver unavailable"))
            },
        )
        .unwrap();
        assert_eq!(status.actual, CpuFast);
        assert!(status
            .fallback
            .unwrap()
            .diagnostic
            .contains("driver unavailable"));
    }

    #[test]
    fn missing_backends_are_reported_and_cpu_never_probes_a_gpu() {
        let no_probe = |_| panic!("unexpected hardware probe");
        let status = select(CpuStandard, " V libx264", &AtomicBool::new(false), no_probe).unwrap();
        assert_eq!(status.actual, CpuStandard);
        let error = select(GpuAuto, "", &AtomicBool::new(false), no_probe).unwrap_err();
        assert!(error.diagnostic.contains("h264_nvenc"));
        assert!(error.diagnostic.contains("libx264"));
    }
}
