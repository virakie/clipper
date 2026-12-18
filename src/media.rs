//! Common process setup and lifetime management for capture, playback and exports.
use std::os::windows::io::AsRawHandle;
use std::os::windows::process::CommandExt;
use std::process::{Child, Command};
use std::sync::OnceLock;
use windows::Win32::Foundation::HANDLE;
use windows::Win32::System::JobObjects::*;

const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Every ffmpeg we start joins this job, so it dies with Clipper even if
/// Clipper crashes.
fn job() -> HANDLE {
    static JOB: OnceLock<isize> = OnceLock::new();
    let h = *JOB.get_or_init(|| unsafe {
        let h = CreateJobObjectW(None, None).unwrap_or_default();
        let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        let _ = SetInformationJobObject(
            h,
            JobObjectExtendedLimitInformation,
            &info as *const _ as *const _,
            std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        );
        h.0 as isize
    });
    HANDLE(h as *mut _)
}

pub fn ffmpeg_command_at(exe: &std::path::Path) -> Command {
    let mut c = Command::new(exe);
    c.creation_flags(CREATE_NO_WINDOW);
    c
}

pub fn adopt(child: &Child) {
    unsafe {
        let _ = AssignProcessToJobObject(job(), HANDLE(child.as_raw_handle()));
    }
}

/// Read continuously so a full diagnostic pipe cannot stall FFmpeg.
pub fn diagnostics(mut pipe: std::process::ChildStderr) -> std::thread::JoinHandle<String> {
    std::thread::spawn(move || {
        use std::io::Read;
        let mut tail = Vec::new();
        let mut chunk = [0; 4096];
        while let Ok(n) = pipe.read(&mut chunk) {
            if n == 0 { break; }
            tail.extend_from_slice(&chunk[..n]);
            if tail.len() > 16384 { tail.drain(..8192); }
        }
        String::from_utf8_lossy(&tail).trim().to_owned()
    })
}

/// One operation may run several encoder passes. Serialize cancellation
/// with publication so a cancelled job never replaces the destination.
#[derive(Default)]
pub struct Operation(std::sync::Mutex<OperationState>);

#[derive(Default)]
struct OperationState {
    child: Option<Child>,
    cancelled: bool,
    published: bool,
}

pub const CANCELLED: &str = "Cancelled";

impl Operation {
    pub fn cancel(&self) -> bool {
        let mut state = self.0.lock().unwrap();
        if state.published { return false; }
        state.cancelled = true;
        if let Some(child) = state.child.as_mut() {
            let _ = child.kill();
        }
        true
    }

    pub fn start(&self, mut command: Command) -> Result<(std::process::ChildStdout, std::process::ChildStderr), String> {
        use std::process::Stdio;
        let mut state = self.0.lock().unwrap();
        if state.cancelled { return Err(CANCELLED.into()); }
        let mut child = command.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped())
            .spawn().map_err(|e| format!("ffmpeg: {e}"))?;
        adopt(&child);
        let pipes = (child.stdout.take().unwrap(), child.stderr.take().unwrap());
        state.child = Some(child);
        Ok(pipes)
    }

    pub fn wait(&self) -> Result<std::process::ExitStatus, String> {
        loop {
            {
                let mut state = self.0.lock().unwrap();
                let child = state.child.as_mut().ok_or("No running encoder")?;
                if let Some(status) = child.try_wait().map_err(|e| e.to_string())? {
                    state.child = None;
                    if state.cancelled { return Err(CANCELLED.into()); }
                    return Ok(status);
                }
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }

    pub fn publish(&self, stage: &std::path::Path, dst: &std::path::Path) -> Result<(), String> {
        let mut state = self.0.lock().unwrap();
        if state.cancelled { return Err(CANCELLED.into()); }
        std::fs::rename(stage, dst).map_err(|e| format!("Cannot finalize export: {e}"))?;
        state.published = true;
        Ok(())
    }
}
