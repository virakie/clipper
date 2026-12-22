//! Shift+F3: write the last N seconds to an MP4. The video is already
//! encoded, so this is a stream copy plus a quick AAC encode of the audio.
//! Mic audio is mixed into the same track (one track plays everywhere).

use crate::buffer::{Clip, AudioRing, RATE, VideoRing};
use crate::util::{Scratch, log, stamp, wide};
use crate::media::{adopt, ffmpeg_command_at};
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::Media::Audio::{PlaySoundW, SND_ASYNC, SND_FILENAME, SND_NODEFAULT};
use windows::Win32::UI::WindowsAndMessaging::PostMessageW;
use windows_core::PCWSTR;

/// audio boost: target peak (-3 dBFS) and the most it may lift (+20 dB)
const BOOST_PEAK: f32 = 23197.0;
const BOOST_MAX: f32 = 10.0;

pub fn play(path: &str) {
    let w = wide(path);
    unsafe {
        let _ = PlaySoundW(PCWSTR(w.as_ptr()), None, SND_FILENAME | SND_ASYNC | SND_NODEFAULT);
    }
}

/// Everything a save needs, copied at the moment Shift+F3 was pressed.
pub struct SaveJob {
    pub encoder: crate::encoder::Encoder,
    pub ffmpeg: PathBuf,
    pub out_dir: PathBuf,
    pub seconds: u32,
    pub fps: u32,
    pub audio_kbps: u32,
    pub av_offset_ms: i64,
    pub save_sound: String,
    pub error_sound: String,
    /// multiplier for the recorded sound
    pub audio_gain: f32,
    /// raise quiet sound so its peak sits at BOOST_PEAK
    pub audio_boost: bool,
    /// None when the mic is off
    pub mic_gain: Option<f32>,
    /// file name before the date: the game's name in Game mode, else "Clip"
    pub name: String,
    /// told with WM_SAVED when the save finishes
    pub notify: isize,
    pub notify_msg: u32,
}

/// Result of the last save: (text for the window, success).
pub static LAST: Mutex<Option<(String, bool, PathBuf)>> = Mutex::new(None);


struct Snapshot {
    job: SaveJob,
    clip: Clip,
    pcm: Vec<i16>,
    mic: Option<Vec<i16>>,
    timestamp: String,
}

pub struct Queue {
    tx: Option<std::sync::mpsc::Sender<Snapshot>>,
    worker: Option<std::thread::JoinHandle<()>>,
    pending: Arc<AtomicUsize>,
}

impl Queue {
    pub fn pending(&self) -> usize {
        self.pending.load(Ordering::Acquire)
    }

    pub fn new() -> Self {
        let (tx, rx) = std::sync::mpsc::channel::<Snapshot>();
        let pending = Arc::new(AtomicUsize::new(0));
        let count = pending.clone();
        let worker = std::thread::spawn(move || {
            for snapshot in rx {
                let result = save(&snapshot);
                report(&snapshot.job, result);
                drop(snapshot);
                count.fetch_sub(1, Ordering::Release);
            }
        });
        Self { tx: Some(tx), pending, worker: Some(worker) }
    }

    /// Too many saves waiting? One key press may add several clips (see
    /// App::save), so the limit is checked once per press.
    pub fn full(&self, job: &SaveJob) -> bool {
        let full = self.pending.load(Ordering::Acquire) >= 2;
        if full {
            report(job, Err("save queue full (2 clips pending)".into()));
        }
        full
    }

    pub fn submit(&self, job: SaveJob, video: &Mutex<VideoRing>, audio: &Mutex<AudioRing>, mic: &Mutex<AudioRing>) {
        // Only the UI thread submits. Snapshot now, before the replay rolls over.
        let Some(clip) = video.lock().unwrap().take_clip(job.seconds) else {
            return report(&job, Err("nothing buffered yet".into()));
        };
        let frames = (clip.data.len() as i64 * RATE / job.fps as i64) as usize;
        let from = clip.start - job.av_offset_ms * 10_000;
        let pcm = audio.lock().unwrap().extract(from, frames);
        let mic = job.mic_gain.map(|_| mic.lock().unwrap().extract(from, frames));
        self.pending.fetch_add(1, Ordering::Release);
        if let Err(e) = self.tx.as_ref().unwrap().send(Snapshot { job, clip, pcm, mic, timestamp: stamp() }) {
            self.pending.fetch_sub(1, Ordering::Release);
            report(&e.0.job, Err("save worker stopped".into()));
        }
    }
}

fn report(job: &SaveJob, r: Result<(PathBuf, String), String>) {
    match r {
        Ok((path, info)) => {
            log(format!("saved {} {info}", path.display()));
            play(&job.save_sound);
            let name = path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
            *LAST.lock().unwrap() = Some((format!("{name}  {info}"), true, path));
        }
        Err(e) => {
            log(format!("save failed: {e}"));
            play(&job.error_sound);
            *LAST.lock().unwrap() = Some((format!("Save failed: {e}"), false, PathBuf::new()));
        }
    }
    unsafe {
        let _ = PostMessageW(Some(HWND(job.notify as *mut _)), job.notify_msg, WPARAM(0), LPARAM(0));
    }
}

fn save(snapshot: &Snapshot) -> Result<(PathBuf, String), String> {
    let job = &snapshot.job;
    let frames = snapshot.clip.data.len();
    let pcm = &snapshot.pcm;
    let mut gain = job.audio_gain;
    if job.audio_boost {
        // Loopback records the game before Windows / Sonar volume, so most
        // games come out ~15 dB quieter than they sound. Lift the clip so its
        // loudest moment sits at -3 dB (room for the mic), at most +20 dB so
        // a silent clip doesn't turn into hiss. Never turns anything down.
        let peak = pcm.iter().map(|s| s.unsigned_abs()).max().unwrap_or(0) as f32;
        if peak > 0.0 {
            let lift = (BOOST_PEAK / peak).clamp(1.0, BOOST_MAX);
            log(format!("audio boost x{lift:.2} (peak {:.1} dB)", 20.0 * (peak / 32768.0).log10()));
            gain *= lift;
        }
    }

    let audio = Scratch::new(&crate::util::temp_dir(), "pcm")?;
    {
        use std::io::Write;
        let mut file = std::io::BufWriter::new(std::fs::File::create(&audio.0).map_err(|e| e.to_string())?);
        let mut bytes = Vec::with_capacity(65536);
        let mic = snapshot.mic.as_deref();
        let mg = job.mic_gain.unwrap_or_default();
        for (j, block) in pcm.chunks(32768).enumerate() {
            bytes.clear();
            for (i, &sample) in block.iter().enumerate() {
                let mut v = (sample as f32 * gain).clamp(-32768.0, 32767.0) as i16;
                if let Some(m) = mic {
                    v = (v as f32 + m[j * 32768 + i] as f32 * mg).clamp(-32768.0, 32767.0) as i16;
                }
                bytes.extend_from_slice(&v.to_le_bytes());
            }
            file.write_all(&bytes).map_err(|e| e.to_string())?;
        }
        file.flush().map_err(|e| e.to_string())?;
    }
    std::fs::create_dir_all(&job.out_dir).map_err(|e| format!("{}: {e}", job.out_dir.display()))?;
    let base = format!("{}_{}", job.name, snapshot.timestamp);
    let mut out = job.out_dir.join(format!("{base}.mp4"));
    let mut n = 2;
    while out.exists() {
        out = job.out_dir.join(format!("{base}_{n}.mp4"));
        n += 1;
    }

    let stage = Scratch::new(&job.out_dir, "partial.mp4")?;
    let fps = job.fps.to_string();
    let rate = RATE.to_string();
    let ab = format!("{}k", job.audio_kbps);
    let mut child = ffmpeg_command_at(&job.ffmpeg)
        .args(["-hide_banner", "-loglevel", "error", "-nostdin", "-y"])
        .args(["-framerate", &fps, "-f", job.encoder.format(), "-i"])
        .arg("pipe:0")
        .args(["-f", "s16le", "-ar", &rate, "-ac", "2", "-i"])
        .arg(&audio.0)
        .args(["-map", "0:v:0", "-map", "1:a:0", "-c:v", "copy", "-c:a", "aac", "-b:a", &ab])
        .args(["-movflags", "+faststart"])
        .arg(&stage.0)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("ffmpeg: {e}"))?;
    adopt(&child);

    let errors = crate::media::diagnostics(child.stderr.take().unwrap());
    let write = {
        use std::io::Write;
        let mut input = std::io::BufWriter::with_capacity(262144, child.stdin.take().unwrap());
        snapshot.clip.data.iter().try_for_each(|f| input.write_all(f)).and_then(|_| input.flush())
    };
    let status = child.wait().map_err(|e| e.to_string())?;
    let err = errors.join().unwrap_or_default();
    if !status.success() || write.is_err() || !stage.0.metadata().is_ok_and(|m| m.len() > 0) {
        return Err(format!("mux failed ({status}): {err} {}", write.err().map(|e| e.to_string()).unwrap_or_default()));
    }
    // MoveFileW refuses to replace a clip created concurrently.
    use std::os::windows::ffi::OsStrExt;
    let wide_path = |p: &PathBuf| p.as_os_str().encode_wide().chain([0]).collect::<Vec<_>>();
    unsafe {
        windows::Win32::Storage::FileSystem::MoveFileW(
            PCWSTR(wide_path(&stage.0).as_ptr()), PCWSTR(wide_path(&out).as_ptr())
        ).map_err(|e| e.to_string())?;
    }
    let info = format!(
        "({:.0} s, {:.0} MB)",
        frames as f64 / job.fps as f64,
        std::fs::metadata(&out).map(|m| m.len()).unwrap_or(0) as f64 / 1_048_576.0
    );
    Ok((out, info))
}

impl Drop for Queue {
    fn drop(&mut self) {
        // Shutdown runs after the message loop. Finish accepted saves first.
        drop(self.tx.take());
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::buffer::Frame;

    #[test]
    #[ignore = "requires ffmpeg and ffprobe on PATH"]
    fn replay_queue_round_trip() {
        let dir = std::env::temp_dir().join(format!("clipper-test-{}", crate::util::now_100ns()));
        std::fs::create_dir(&dir).unwrap();
        let job = || SaveJob {
            encoder: Default::default(), ffmpeg: "ffmpeg.exe".into(), out_dir: dir.clone(), seconds: 2, fps: 30,
            audio_kbps: 128, av_offset_ms: 0, save_sound: String::new(),
            error_sound: String::new(), audio_gain: 1.0, audio_boost: true,
            mic_gain: Some(0.5), name: "Test".into(), notify: 0, notify_msg: 0,
        };
        let encoded = std::process::Command::new("ffmpeg.exe")
            .args(["-v","error","-f","lavfi","-i","testsrc2=size=160x90:rate=30",
                   "-frames:v","60","-c:v","libx264","-bf","0","-g","30","-x264-params","aud=1","-f","h264","-"])
            .output().unwrap();
        assert!(encoded.status.success());
        let bytes = encoded.stdout;
        let mut offsets: Vec<_> = bytes.windows(5).enumerate()
            .filter_map(|(i, b)| (b == [0,0,0,1,9]).then_some(i)).collect();
        assert_eq!(offsets.len(), 60);
        offsets.push(bytes.len());
        let video = Mutex::new(VideoRing::new(30, 2, 64));
        let audio = Mutex::new(AudioRing::new(2));
        audio.lock().unwrap().push(&vec![1200; 192000], 0);
        let queue = Queue::new();
        for (i, pair) in offsets.windows(2).enumerate() {
            video.lock().unwrap().push(Frame {
                idx: i as u64, key: i % 30 == 0,
                data: Arc::new(bytes[pair[0]..pair[1]].to_vec()),
            }, i as i64 * 10_000_000 / 30);
            if i == 29 || i == 59 { queue.submit(job(), &video, &audio, &audio); }
        }
        drop(queue);
        let mut durations = Vec::new();
        for file in std::fs::read_dir(&dir).unwrap() {
            let path = file.unwrap().path();
            let probe = crate::trim::probe(&job().ffmpeg, &path).unwrap();
            assert!(probe.audio);
            durations.push(probe.dur);
            std::fs::remove_file(path).unwrap();
        }
        std::fs::remove_dir(dir).unwrap();
        durations.sort_by(f64::total_cmp);
        assert_eq!(durations.len(), 2);
        assert!((durations[0] - 1.0).abs() < 0.05 && (durations[1] - 2.0).abs() < 0.05);
    }
}

#[test]
#[ignore = "requires FFmpeg and ffprobe on PATH"]
fn recording_encoder_round_trips() {
    use crate::encoder::Encoder;
    let exe = std::path::Path::new("ffmpeg.exe");
    let mut verified = Vec::new();
    for enc in Encoder::ALL {
        if let Err(e) = enc.check(exe, 21) {
            println!("{} unavailable: {e}", enc.label());
            continue;
        }
        let mut cmd = ffmpeg_command_at(exe);
        cmd.args(["-v", "error", "-f", "lavfi", "-i", "testsrc2=size=640x360:rate=30,format=nv12", "-frames:v", "90"]);
        enc.output(&mut cmd, 30, 21);
        let output = cmd.output().unwrap();
        assert!(output.status.success());
        let ring = Arc::new(Mutex::new(VideoRing::new(30, 4, 64)));
        crate::video::read_frames(&mut &output.stdout[..], ring.clone(), enc == Encoder::Hevc);
        let clip = ring.lock().unwrap().take_clip(2).unwrap();
        assert_eq!(clip.data.len(), 59, "{enc:?}");
        let dir = std::env::temp_dir().join(format!("clipper-codec-{}", crate::util::now_100ns()));
        let job = SaveJob {
            encoder: enc, ffmpeg: exe.into(), out_dir: dir.clone(), seconds: 2, fps: 30,
            audio_kbps: 128, av_offset_ms: 0, save_sound: String::new(),
            error_sound: String::new(), audio_gain: 1.0, audio_boost: false,
            mic_gain: None, name: "test".into(), notify: 0, notify_msg: 0,
        };
        let snap = Snapshot { job, clip, pcm: vec![0; 59 * 3200], mic: None, timestamp: stamp() };
        let (path, _) = save(&snap).unwrap();
        let p = crate::trim::probe(exe, &path).unwrap();
        let decoded = ffmpeg_command_at(exe).args(["-v", "error", "-xerror", "-i"]).arg(&path)
            .args(["-f", "null", "NUL"]).output().unwrap();
        std::fs::remove_file(path).unwrap();
        std::fs::remove_dir(dir).unwrap();
        assert!(decoded.status.success(), "{enc:?}: {}", String::from_utf8_lossy(&decoded.stderr));
        assert!(p.audio && (p.dur - 59.0 / 30.0).abs() < 0.06, "{enc:?}: {p:?}");
        println!("Verified {}: {p:?}", enc.label());
        verified.push(enc);
    }
    assert!(verified.contains(&Encoder::Cpu));
    if std::env::var_os("CLIPPER_TEST_NVENC").is_some() {
        assert!(verified.contains(&Encoder::Nvidia) && verified.contains(&Encoder::Hevc));
    }
}
