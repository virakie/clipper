//! The rolling replay buffers. Video holds encoded H.264 frames, audio holds
//! raw 48 kHz stereo PCM; both are placed on the shared QPC timeline.

use crate::util::TICKS_PER_SEC;
use std::collections::VecDeque;
use std::sync::Arc;

pub struct Clip {
    pub data: Vec<Arc<Vec<u8>>>,
    pub start: i64,
}

pub struct Frame {
    pub idx: u64,
    pub key: bool,
    pub data: Arc<Vec<u8>>,
}

pub struct VideoRing {
    pub encoder: crate::encoder::Encoder,
    pub seconds: u32,
    pub fps: u32,
    keep: usize,
    limit: usize,
    frames: VecDeque<Frame>,
    bytes: usize,
    arrivals: VecDeque<i64>,
    pub memory_limited: bool,
    /// Earliest estimate of when frame 0 was captured: min(arrival - idx/fps).
    /// Pipe/encoder jitter only ever makes frames arrive late, so the minimum
    /// is the cleanest estimate.
    t0: i64,
}

impl VideoRing {
    pub fn new(fps: u32, seconds: u32, video_mib: u32) -> Self {
        VideoRing {
            fps,
            encoder: Default::default(),
            seconds,
            limit: (video_mib as usize) << 20,
            keep: ((seconds + 3) * fps) as usize,
            frames: VecDeque::new(),
            bytes: 0,
            arrivals: VecDeque::new(),
            memory_limited: false,
            t0: i64::MAX,
        }
    }

    pub fn push(&mut self, f: Frame, arrival: i64) {
        let t = arrival - f.idx as i64 * TICKS_PER_SEC / self.fps as i64;
        self.t0 = self.t0.min(t);
        self.arrivals.push_back(arrival);
        while self.arrivals.front().is_some_and(|a| arrival - a > 2 * TICKS_PER_SEC) {
            self.arrivals.pop_front();
        }
        self.bytes += f.data.len();
        self.frames.push_back(f);
        while self.frames.len() > self.keep || self.bytes > self.limit {
            self.memory_limited = self.bytes > self.limit;
            self.pop();
        }
        // a clip must start on a keyframe
        while self.frames.front().is_some_and(|f| !f.key) {
            self.pop();
        }
    }

    fn pop(&mut self) {
        if let Some(f) = self.frames.pop_front() {
            self.bytes -= f.data.len();
        }
    }

    /// When the newest frame arrived (None = nothing buffered).
    pub fn last_arrival(&self) -> Option<i64> {
        if self.frames.is_empty() { None } else { self.arrivals.back().copied() }
    }

    pub fn frame_time(&self, idx: u64) -> i64 {
        self.t0 + idx as i64 * TICKS_PER_SEC / self.fps as i64
    }

    pub fn seconds_buffered(&self) -> f64 {
        match (self.frames.front(), self.frames.back()) {
            (Some(a), Some(b)) => (b.idx - a.idx + 1) as f64 / self.fps as f64,
            _ => 0.0,
        }
    }

    /// Rate of encoded frames delivered by FFmpeg, including CFR repeats.
    pub fn delivery(&self, now: i64) -> Option<(f64, f64)> {
        let first = *self.arrivals.front()?;
        let last = *self.arrivals.back()?;
        let age = (now - last).max(0) as f64 / TICKS_PER_SEC as f64;
        let fps = if last > first && age < 1.0 {
            (self.arrivals.len() - 1) as f64 * TICKS_PER_SEC as f64 / (last - first) as f64
        } else { 0.0 };
        Some((fps, age))
    }

    pub fn megabytes(&self) -> f64 {
        self.bytes as f64 / 1_048_576.0
    }

    /// The last `seconds` of video starting on a keyframe:
    pub fn take_clip(&self, seconds: u32) -> Option<Clip> {
        let last = self.frames.back()?.idx;
        let want = last.saturating_sub((seconds * self.fps) as u64 - 1);
        let start = self.frames.iter().position(|f| f.key && f.idx >= want).unwrap_or(0);
        Some(Clip {
            data: self.frames.range(start..).map(|f| f.data.clone()).collect(),
            start: self.frame_time(self.frames[start].idx),
        })
    }
}

pub const RATE: i64 = 48_000;

pub struct AudioRing {
    keep_frames: usize,
    /// interleaved stereo i16
    samples: VecDeque<i16>,
    /// QPC time of the first sample frame
    start: i64,
    /// when the capture thread last delivered anything (0 = never)
    pub last_push: i64,
}

impl AudioRing {
    pub fn new(seconds: u32) -> Self {
        AudioRing {
            keep_frames: ((seconds + 5) as i64 * RATE) as usize,
            samples: VecDeque::new(),
            start: 0,
            last_push: 0,
        }
    }

    fn frames(&self) -> i64 {
        (self.samples.len() / 2) as i64
    }

    fn end(&self) -> i64 {
        self.start + self.frames() * TICKS_PER_SEC / RATE
    }

    /// Append a packet whose first sample was captured at time `t`.
    /// Loopback capture sends nothing during silence, so gaps are filled
    /// with zeros to keep the timeline honest.
    pub fn push(&mut self, data: &[i16], t: i64) {
        self.last_push = crate::util::now_100ns();
        if self.samples.is_empty() {
            self.start = t;
        } else {
            let gap = t - self.end();
            if gap > TICKS_PER_SEC / 50 {
                let n = (gap * RATE / TICKS_PER_SEC) as usize;
                if n >= self.keep_frames {
                    self.samples.clear();
                    self.start = t;
                } else {
                    self.samples.extend(std::iter::repeat_n(0i16, n * 2));
                }
            }
        }
        self.samples.extend(data.iter().copied());
        let excess = self.frames() - self.keep_frames as i64;
        if excess > 0 {
            self.samples.drain(..(excess as usize) * 2);
            self.start += excess * TICKS_PER_SEC / RATE;
        }
    }

    /// Peak level of the newest `secs` of audio, in dBFS (-inf for silence).
    pub fn level_db(&self, secs: f64) -> f32 {
        let n = ((secs * RATE as f64) as usize * 2).min(self.samples.len());
        let peak = self.samples.iter().rev().take(n).map(|s| s.unsigned_abs()).max().unwrap_or(0);
        if peak == 0 { f32::NEG_INFINITY } else { 20.0 * (peak as f32 / 32768.0).log10() }
    }

    /// PCM covering [from, from + frames/RATE), zero-padded where missing.
    pub fn extract(&self, from: i64, frames: usize) -> Vec<i16> {
        let mut out = vec![0i16; frames * 2];
        if self.samples.is_empty() {
            return out;
        }
        let offset = ((from - self.start) as i128 * RATE as i128 / TICKS_PER_SEC as i128) as i64;
        let src = offset.max(0).min(self.frames()) as usize * 2;
        let dst = (-offset).max(0).min(frames as i64) as usize * 2;
        let len = (self.samples.len() - src).min(out.len() - dst);
        if len > 0 {
            let (first, second) = self.samples.as_slices();
            let a = &first[src.min(first.len())..(src + len).min(first.len())];
            let b = &second[src.saturating_sub(first.len())..(src + len).saturating_sub(first.len())];
            out[dst..dst + a.len()].copy_from_slice(a);
            out[dst + a.len()..dst + len].copy_from_slice(b);
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snapshot_shares_bytes_and_survives_keyframe_eviction() {
        let mut v = VideoRing::new(30, 120, 1);
        let insert = |v: &mut VideoRing, idx| {
            v.push(Frame { idx, key: idx % 2 == 0, data: Arc::new(vec![0; 500_000]) }, 0);
        };
        insert(&mut v, 0);
        insert(&mut v, 1);
        let clip = v.take_clip(120).unwrap();
        assert!(Arc::ptr_eq(&clip.data[0], &v.frames[0].data));
        insert(&mut v, 2);
        assert_eq!(v.frames.front().unwrap().idx, 2);
        assert_eq!(v.bytes, 500_000);
        assert_eq!(clip.data.len(), 2);
    }

    #[test]
    fn audio_wrap_padding_and_long_silence() {
        let mut a = AudioRing::new(5);
        a.samples = VecDeque::with_capacity(6);
        a.samples.extend([0,0,1,2,3,4]);
        a.samples.drain(..2);
        a.samples.extend([5,6]);
        assert_eq!(a.extract(-209, 5), [0,0,1,2,3,4,5,6,0,0]);
        assert_eq!(a.extract(417, 2), [5,6,0,0]);
        a.push(&[7,8], 3600 * TICKS_PER_SEC);
        assert_eq!(a.frames(), 1);
        assert_eq!(a.extract(a.start, 1), [7,8]);
    }
}

#[test]
fn delivery_reports_rate_and_stalls() {
    let mut v = VideoRing::new(50, 5, 64);
    for i in 0..201 {
        v.push(Frame { idx: i, key: true, data: Arc::new(vec![1]) }, i as i64 * 200_000);
    }
    assert_eq!(v.arrivals.len(), 101);
    assert_eq!(v.delivery(40_000_000), Some((50.0, 0.0)));
    assert_eq!(v.delivery(60_000_000), Some((0.0, 2.0)));
}
