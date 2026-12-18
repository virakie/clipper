//! Video half: a hidden ffmpeg child captures on the GPU (gfxcapture =
//! Windows Graphics Capture), scales, and encodes. We read raw H.264 or HEVC
//! from its stdout and cut it into frames on the access-unit delimiters.

use crate::buffer::{Frame, VideoRing};
use crate::config::Config;
use crate::encoder::Encoder;
use crate::util::{exe_dir, log, now_100ns};
use std::io::Read;
use crate::media::{adopt, ffmpeg_command_at};
use std::process::{Child, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

pub enum Source {
    Window(u64),
    Monitor(u64),
}

pub struct VideoPipeline {
    child: Child,
    reader: Option<JoinHandle<()>>,
    pub alive: Arc<AtomicBool>,
}

impl VideoPipeline {
    pub fn start(
        cfg: &Config,
        encoder: Encoder,
        src: Source,
        width: u32,
        height: u32,
        fps: u32,
        ring: Arc<Mutex<VideoRing>>,
    ) -> std::io::Result<VideoPipeline> {
        let target = match src {
            Source::Window(h) => format!("hwnd={h}"),
            Source::Monitor(h) => format!("hmonitor={h}"),
        };
        let filter = format!(
            "gfxcapture={target}:width={width}:height={height}:resize_mode=scale_aspect:max_framerate={fps}"
        );
        let mut command = ffmpeg_command_at(&cfg.ffmpeg);
        command.args(["-hide_banner", "-loglevel", "warning", "-nostdin", "-f", "lavfi", "-i"])
            .arg(format!("{filter}{}", encoder.capture_filter()));
        encoder.output(&mut command, fps, cfg.qp);
        log(format!("capture {command:?}"));
        let errlog = std::fs::File::create(exe_dir().join("ffmpeg.log"))?;
        let mut child = command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::from(errlog))
            .spawn()?;
        adopt(&child);
        let mut out = child.stdout.take().unwrap();
        let alive = Arc::new(AtomicBool::new(true));
        let alive2 = alive.clone();
        let reader = std::thread::spawn(move || {
            read_frames(&mut out, ring, encoder == Encoder::Hevc);
            alive2.store(false, Ordering::SeqCst);
            log("ffmpeg output ended");
        });
        Ok(VideoPipeline { child, reader: Some(reader), alive })
    }

    pub fn stop(mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        if let Some(r) = self.reader.take() {
            let _ = r.join();
        }
    }
}

/// Access unit delimiter, NAL type 9 for AVC or 35 for HEVC.
fn find_aud(buf: &[u8], from: usize, hevc: bool) -> Option<usize> {
    let mut i = from;
    while i + 4 <= buf.len() {
        if buf[i] == 0 && buf[i + 1] == 0 && buf[i + 2] == 1 {
            let header = buf[i + 3];
            let aud = if hevc { (header >> 1) & 63 == 35 } else { header & 31 == 9 };
            if aud {
                return Some(if i > from && buf[i - 1] == 0 { i - 1 } else { i });
            }
        }
        i += 1;
    }
    None
}

fn is_keyframe(au: &[u8], hevc: bool) -> bool {
    let mut i = 0;
    while i + 3 < au.len() {
        if au[i] == 0 && au[i + 1] == 0 && au[i + 2] == 1 {
            // The first coded slice identifies this access unit.
            if hevc {
                let kind = (au[i + 3] >> 1) & 63;
                if kind < 32 { return matches!(kind, 16..=21); }
            } else {
                match au[i + 3] & 0x1f {
                    1..=4 => return false,
                    5 => return true,
                    _ => {}
                }
            }
        }
        i += 1;
    }
    false
}

pub(crate) fn read_frames(out: &mut impl Read, ring: Arc<Mutex<VideoRing>>, hevc: bool) {
    let mut buf: Vec<u8> = Vec::with_capacity(4 << 20);
    let mut chunk = vec![0u8; 1 << 20];
    let mut idx = 0u64;
    loop {
        let n = match out.read(&mut chunk) {
            Ok(0) | Err(_) => return,
            Ok(n) => n,
        };
        let scan_from = buf.len().saturating_sub(4);
        buf.extend_from_slice(&chunk[..n]);
        // a frame is complete once the next delimiter shows up
        let Some(mut start) = find_aud(&buf, 0, hevc) else {
            let discard = buf.len().saturating_sub(4);
            buf.drain(..discard);
            continue;
        };
        let mut search = scan_from.max(start + 4);
        while let Some(next) = find_aud(&buf, search, hevc) {
            let au = buf[start..next].to_vec();
            let key = is_keyframe(&au, hevc);
            let now = now_100ns();
            ring.lock().unwrap().push(Frame { idx, key, data: Arc::new(au) }, now);
            idx += 1;
            start = next;
            search = next + 4;
        }
        buf.drain(..start);
        if buf.len() > 64 << 20 {
            log("ffmpeg stopped sending frame delimiters, restarting capture");
            return;
        }
    }
}

#[test]
fn detects_slice_after_headers() {
    assert!(is_keyframe(&[0,0,0,1,9,0,0,1,7,0,0,1,0x65], false));
    assert!(!is_keyframe(&[0,0,1,9,0,0,0,1,0x41,2,3], false));
}

pub fn verify_stream(mut bytes: &[u8], hevc: bool) -> Result<(), String> {
    let ring = Arc::new(Mutex::new(VideoRing::new(30, 5, 64)));
    read_frames(&mut bytes, ring.clone(), hevc);
    let v = ring.lock().unwrap();
    // The open final frame has no following delimiter. With 65 encoded
    // samples we should retain 64 and see an independent GOP at frame 60.
    if v.take_clip(5).map(|c| c.data.len()) != Some(64)
        || v.take_clip(1).map(|c| c.data.len()) != Some(4) {
        return Err("Missing frame boundaries or periodic keyframes".into());
    }
    Ok(())
}
