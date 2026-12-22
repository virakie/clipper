//! Capture encoder settings. All streams use one-second closed GOPs and AUDs.
use crate::media::ffmpeg_command_at;
use std::path::Path;
use std::process::Command;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Encoder {
    #[default]
    Nvidia,
    Hevc,
    Amd,
    Intel,
    Cpu,
}

impl Encoder {
    pub const ALL: [Self; 5] = [Self::Nvidia, Self::Hevc, Self::Amd, Self::Intel, Self::Cpu];

    pub fn parse(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|e| e.key() == s)
    }

    pub fn key(self) -> &'static str {
        match self {
            Self::Nvidia => "h264_nvenc",
            Self::Hevc => "hevc_nvenc",
            Self::Amd => "h264_amf",
            Self::Intel => "h264_qsv",
            Self::Cpu => "libx264",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Nvidia => "NVIDIA · H.264",
            Self::Hevc => "NVIDIA · HEVC",
            Self::Amd => "AMD · H.264",
            Self::Intel => "Intel Quick Sync · H.264",
            Self::Cpu => "CPU · H.264",
        }
    }

    /// NVIDIA chosen on a PC without an NVIDIA driver: it can never work here.
    pub fn impossible(self) -> bool {
        let root = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into());
        matches!(self, Self::Nvidia | Self::Hevc) && !Path::new(&root).join(r"System32\nvEncodeAPI64.dll").exists()
    }

    pub fn format(self) -> &'static str {
        if self == Self::Hevc { "hevc" } else { "h264" }
    }

    pub fn capture_filter(self) -> &'static str {
        match self {
            Self::Nvidia | Self::Hevc => "",
            // gfxcapture 8-bit output is BGRA. Transfer inside the source
            // graph so the encoder can use a different adapter.
            _ => ",hwdownload,format=bgra,format=nv12",
        }
    }

    pub fn output(self, c: &mut Command, fps: u32, qp: u32) {
        let rate = fps.to_string();
        let q = qp.to_string();
        c.args(["-fps_mode", "cfr", "-r", &rate, "-c:v", self.key(), "-bf", "0", "-g", &rate]);
        match self {
            Self::Nvidia | Self::Hevc => {
                c.args(["-preset", "p5", "-tune", "hq", "-rc", "constqp", "-qp", &q,
                    "-aud", "1", "-zerolatency", "1", "-delay", "0", "-forced-idr", "1"]);
            }
            Self::Amd => {
                c.args(["-rc", "cqp", "-qp_i", &q, "-qp_p", &q, "-aud", "1", "-header_spacing", &rate]);
            }
            Self::Intel => {
                c.args(["-global_quality", &q, "-async_depth", "1", "-idr_interval", "0", "-aud", "1", "-repeat_pps", "1"]);
            }
            Self::Cpu => {
                c.args(["-preset", "ultrafast", "-tune", "zerolatency", "-qp", &q, "-pix_fmt", "yuv420p", "-x264-params", "aud=1:repeat-headers=1:scenecut=0"]);
            }
        }
        c.args(["-flush_packets", "1", "-f", self.format(), "pipe:1"]);
    }

    /// Run the actual encoder and replay parser on generated frames.
    pub fn check(self, exe: &Path, qp: u32) -> Result<(), String> {
        let mut c = ffmpeg_command_at(exe);
        c.args(["-v", "error", "-nostdin", "-f", "lavfi", "-i",
                "testsrc2=size=640x360:rate=30,format=nv12", "-frames:v", "65"]);
        self.output(&mut c, 30, qp);
        let output = c.output().map_err(|e| e.to_string())?;
        if !output.status.success() {
            return Err(String::from_utf8_lossy(&output.stderr).lines().next().unwrap_or("encoder unavailable").into());
        }
        crate::video::verify_stream(&output.stdout, self == Self::Hevc)
    }
}
