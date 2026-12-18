use super::{Codec, Plan, cmd};
use std::io::{BufRead, BufReader};
use std::path::Path;
use std::process::Command;
use crate::media::{Operation, CANCELLED};

fn run(c: Command, dur: f64, op: &Operation, progress: &dyn Fn(f32)) -> Result<(), String> {
    let (out, stderr) = op.start(c)?;
    let errors = crate::media::diagnostics(stderr);
    for line in BufReader::new(out).lines().map_while(Result::ok) {
        if let Some(us) = line.strip_prefix("out_time_us=")
            && let Ok(us) = us.trim().parse::<f64>()
        {
            let f = (us / 1e6 / dur).clamp(0.0, 1.0);
            progress(f as f32);
        }
    }
    let st = op.wait();
    let err = errors.join().unwrap_or_default();
    if !st?.success() {
        return Err(format!("ffmpeg failed: {}", err.lines().last().unwrap_or("").trim()));
    }
    Ok(())
}

fn stage(src: &Path, dst: &Path) -> Result<crate::util::Scratch, String> {
    if dst.exists() && src.canonicalize().ok() == dst.canonicalize().ok() {
        return Err("Choose a different file from the original".into());
    }
    crate::util::Scratch::new(dst.parent().unwrap_or(Path::new(".")), "partial.mp4")
}

/// Keep the preceding keyframe. No bitrate or output size constraint.
pub fn copy_selection(ffmpeg: &Path, src: &Path, start: f64, end: f64, dst: &Path,
                      op: &Operation, progress: &dyn Fn(f32)) -> Result<u64, String> {
    let stage = stage(src, dst)?;
    let dur = (end - start).max(0.1);
    let mut c = cmd(ffmpeg);
    c.args(["-v", "error", "-nostdin", "-y", "-progress", "pipe:1", "-nostats",
            "-ss", &format!("{start:.6}"), "-i"]).arg(src)
        .args(["-t", &format!("{dur:.6}"), "-map", "0:v:0", "-map", "0:a?",
               "-c", "copy", "-avoid_negative_ts", "make_zero", "-movflags", "+faststart"])
        .arg(&stage.0);
    run(c, dur, op, progress)?;
    let size = stage.0.metadata().map_err(|e| e.to_string())?.len();
    super::probe(ffmpeg, &stage.0)?;
    op.publish(&stage.0, dst)?;
    Ok(size)
}

/// Size-limited export of [start, end) to `dst` (always .mp4). `progress`
/// gets 0..1. If the result overshoots the target it is redone smaller.
pub fn export(
    ffmpeg: &Path,
    src: &Path,
    start: f64,
    end: f64,
    plan: &Plan,
    src_fps: f64,
    target_mb: f64,
    dst: &Path,
    op: &Operation,
    progress: &dyn Fn(f32),
) -> Result<u64, String> {
    let dur = (end - start).max(0.1);
    let limit = (target_mb * 1_000_000.0) as u64;
    let mut vkbps = plan.vkbps as f64;
    let stage = stage(src, dst)?;
    let prefix = crate::util::Scratch::new(&crate::util::temp_dir(), "pass")?;
    struct PassLog<'a>(&'a Path);
    impl Drop for PassLog<'_> {
        fn drop(&mut self) { cleanup(self.0); }
    }
    let log = &prefix.0;
    let _guard = PassLog(log);
    let passes = if plan.codec == Codec::H264 { 2 } else { 1 };
    for attempt in 0..3 {
        for pass in 1..=passes {
            // Discard unnecessary frames before the expensive Lanczos scale.
            let mut vf = String::new();
            if plan.fps < src_fps - 0.5 {
                vf.push_str(&format!("fps={},", plan.fps));
            }
            vf.push_str(&format!("scale={}:{}:flags=lanczos,format=yuv420p", plan.w, plan.h));
            let v = format!("{}k", vkbps as u32);
            let maxr = format!("{}k", (vkbps * 1.6) as u32);
            let buf = format!("{}k", (vkbps * 2.0) as u32);
            let mut c = cmd(ffmpeg);
            c.args(["-hide_banner", "-v", "error", "-nostdin", "-y", "-progress", "pipe:1", "-nostats"])
                .args(["-ss", &format!("{start:.3}"), "-t", &format!("{dur:.3}"), "-i"])
                .arg(src)
                .args(["-vf", &vf]);
            if plan.codec == Codec::H264 {
                c.args(["-c:v", "libx264", "-preset", "medium", "-profile:v", "high"])
                    .args(["-b:v", &v, "-maxrate", &maxr, "-bufsize", &buf])
                    .args(["-pass", &pass.to_string(), "-passlogfile"])
                    .arg(log);
            } else if matches!(plan.codec, Codec::GpuAv1 | Codec::GpuH264) {
                c.args(["-c:v", plan.codec.key(), "-preset", "p5", "-rc", "vbr",
                        "-b:v", &v, "-maxrate", &maxr, "-bufsize", &buf]);
            } else {
                // SVT-AV1 VBR; preset 8 = as fast as x264 two-pass here
                let gop = (plan.fps * 5.0).round().to_string();
                c.args(["-c:v", "libsvtav1", "-preset", "8", "-b:v", &v, "-g", &gop]);
            }
            if pass < passes {
                c.args(["-an", "-f", "null", "NUL"]);
            } else {
                if plan.akbps > 0 {
                    c.args(["-c:a", "aac", "-b:a", &format!("{}k", plan.akbps), "-ac", "2"]);
                } else {
                    c.arg("-an");
                }
                c.args(["-movflags", "+faststart", "-f", "mp4"]).arg(&stage.0);
            }
            let update = |f: f32| progress(((pass - 1) as f32 + f) / passes as f32);
            if let Err(err) = run(c, dur, op, &update) {
                if err == CANCELLED { return Err(err); }
                if matches!(plan.codec, Codec::GpuH264 | Codec::GpuAv1) {
                    return Err(format!("NVENC failed. Try a CPU codec. {err}"));
                }
                return Err(err);
            }
        }
        let size = stage.0.metadata().map_err(|e| e.to_string())?.len();
        if size == 0 { return Err("FFmpeg produced an empty file".into()); }
        if size <= limit {
            op.publish(&stage.0, dst)?;
            progress(1.0);
            return Ok(size);
        }
        if attempt == 2 || vkbps * limit as f64 / size as f64 * 0.97 < 1.0 {
            return Err(format!("Still over the size limit ({size} > {limit} bytes). Shorten the clip or increase the target."));
        }
        // overshot: shrink the video bitrate by the overshoot and redo
        vkbps *= limit as f64 / size as f64 * 0.97;
        crate::util::log(format!("trim: {size} bytes > {limit}, retrying at {} kbps", vkbps as u32));
    }
    unreachable!()
}

fn cleanup(log: &Path) {
    for ext in ["-0.log", "-0.log.mbtree", "-0.log.temp", "-0.log.mbtree.temp"] {
        let _ = std::fs::remove_file(format!("{}{}", log.display(), ext));
    }
}
