//! One forward decoder per drag. Keep recent samples for reverse movement.
use crate::media::{adopt, ffmpeg_command_at};
use std::collections::VecDeque;
use std::io::Read;
use std::path::Path;
use std::process::{Child, Stdio};

const RATE: u64 = 12;
const BUDGET: usize = 12 << 20;
type Image = (u32, u32, Vec<u8>);

struct Stream {
    child: Child,
    next: u64,
}

impl Drop for Stream {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Reset when probing another source, including reloads of the same path.
#[derive(Default)]
pub struct Preview {
    stream: Option<Stream>,
    size: (u32, u32),
    cache: VecDeque<(u64, Vec<u8>)>,
}

impl Preview {
    pub fn active(&self) -> bool {
        self.stream.is_some()
    }

    pub fn finish_drag(&mut self) {
        self.stream = None;
    }

    pub fn sample(&mut self, exe: &Path, file: &Path, time: f64, w: u32, h: u32) -> Option<Image> {
        let (w, h) = ((w / 2).max(2), (h / 2).max(2));
        if self.size != (w, h) {
            self.finish_drag();
            self.cache.clear();
            self.size = (w, h);
        }
        let tick = (time * RATE as f64).floor() as u64;
        if let Some((_, pixels)) = self.cache.iter().find(|(n, _)| *n == tick) {
            return Some((w, h, pixels.clone()));
        }
        let bytes = w as usize * h as usize * 4;
        if bytes > BUDGET { return None; }
        if !self.stream.as_ref().is_some_and(|s| (s.next..=s.next + RATE).contains(&tick)) {
            self.finish_drag();
            let start = tick as f64 / RATE as f64;
            let vf = format!("fps={RATE},scale={w}:{h}:flags=bilinear");
            let child = ffmpeg_command_at(exe)
                .args(["-v", "error", "-nostdin", "-ss", &format!("{start:.6}"), "-i"])
                .arg(file)
                .args(["-an", "-vf", &vf, "-pix_fmt", "bgra", "-f", "rawvideo", "-"])
                .stdout(Stdio::piped()).stderr(Stdio::null()).spawn().ok()?;
            adopt(&child);
            self.stream = Some(Stream { child, next: tick });
        }
        let stream = self.stream.as_mut()?;
        while stream.next <= tick {
            let mut px = vec![0; bytes];
            if stream.child.stdout.as_mut()?.read_exact(&mut px).is_err() {
                self.finish_drag();
                return None;
            }
            while self.cache.len() >= (BUDGET / bytes).min(48) {
                self.cache.pop_front();
            }
            self.cache.push_back((stream.next, px));
            stream.next += 1;
        }
        Some((w, h, self.cache.back()?.1.clone()))
    }
}

#[test]
#[ignore = "requires CLIPPER_TRIM_SAMPLE and FFmpeg"]
fn scrub_reuses_decoder_and_cache() {
    let path = std::env::var("CLIPPER_TRIM_SAMPLE").unwrap();
    let mut preview = Preview::default();
    let sample = |p: &mut Preview, t| p.sample(Path::new("ffmpeg.exe"), Path::new(&path), t, 320, 180).unwrap();
    let first = sample(&mut preview, 0.0);
    let pid = preview.stream.as_ref().unwrap().child.id();
    assert_eq!(first.2.len(), 160 * 90 * 4);
    sample(&mut preview, 0.5);
    assert_eq!(sample(&mut preview, 0.0), first);
    assert_eq!(preview.stream.as_ref().unwrap().child.id(), pid);
    for i in 1..=6 { sample(&mut preview, i as f64); }
    assert!(preview.cache.len() <= 48);
    preview.finish_drag();
    assert!(preview.stream.is_none());
}
