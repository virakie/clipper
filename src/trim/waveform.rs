//! Reduce mono PCM to a fixed number of peaks without keeping the audio.
use crate::media::{Operation, diagnostics, ffmpeg_command_at};
use std::io::Read;
use std::path::Path;

const BINS: usize = 360;
const RATE: usize = 8000;

fn peaks(input: impl Read, samples: usize) -> std::io::Result<Vec<f32>> {
    let mut peaks = vec![0.0f32; BINS];
    let mut bytes = std::io::BufReader::new(input).bytes();
    let mut n = 0usize;
    while let Some(lo) = bytes.next() {
        let Some(hi) = bytes.next() else { break };
        let level = i16::from_le_bytes([lo?, hi?]).unsigned_abs() as f32 / 32768.0;
        let bin = (n * BINS / samples.max(1)).min(BINS - 1);
        peaks[bin] = peaks[bin].max(level);
        n += 1;
    }
    // Compress the display range so quiet dialogue stays visible.
    for peak in &mut peaks { *peak = peak.sqrt(); }
    Ok(peaks)
}

pub fn read(exe: &Path, file: &Path, duration: f64, op: &Operation) -> Result<Vec<f32>, String> {
    let mut command = ffmpeg_command_at(exe);
    command.args(["-v", "error", "-nostdin", "-i"]).arg(file)
        .args(["-map", "0:a:0", "-ac", "1", "-ar", &RATE.to_string(), "-f", "s16le", "-"]);
    let (out, err) = op.start(command)?;
    let errors = diagnostics(err);
    let result = peaks(out, (duration * RATE as f64).round() as usize);
    let status = op.wait();
    let err = errors.join().unwrap_or_default();
    if !status?.success() { return Err(err); }
    result.map_err(|e| e.to_string())
}

#[test]
fn peaks_align_with_time_and_preserve_silence() {
    let mut data = vec![0; BINS * 4];
    data[4..6].copy_from_slice(&i16::MIN.to_le_bytes());
    data[BINS * 4 - 2..].copy_from_slice(&8192i16.to_le_bytes());
    let p = peaks(&data[..], BINS * 2).unwrap();
    assert_eq!((p[0], p[1], p[BINS - 1]), (0.0, 1.0, 0.5));
}
