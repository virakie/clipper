//! Audio half: WASAPI loopback capture into the shared AudioRing.
//! Game mode records only the game's process tree (the API OBS's
//! "Capture Audio" uses), so a podcast in the background stays out.
//! Otherwise it records everything one output device plays (the Windows
//! default, or one picked in the tray menu, e.g. a SteelSeries Sonar channel).

use crate::buffer::{AudioRing, RATE};
use crate::util::{TICKS_PER_SEC, log, now_100ns};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use windows::Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName;
use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0};
use windows::Win32::Media::Audio::*;
use windows::Win32::System::Com::StructuredStorage::PROPVARIANT;
use windows::Win32::System::Com::*;
use windows::Win32::System::Threading::{CreateEventW, SetEvent, WaitForSingleObject};
use windows::Win32::System::Variant::VT_BLOB;
use windows_core::{Interface, Ref, implement};

#[derive(Clone, Debug)]
pub enum AudioSource {
    /// only this process (and its children)
    Process(u32),
    /// everything on an output device; None = the Windows default
    Device(Option<String>),
    /// a microphone / input device; None = the Windows default
    Mic(Option<String>),
}

pub struct DeviceInfo {
    pub id: String,
    pub name: String,
}

fn list(flow: EDataFlow) -> Vec<DeviceInfo> {
    unsafe {
        let mut out = Vec::new();
        let Ok(en) = CoCreateInstance::<_, IMMDeviceEnumerator>(&MMDeviceEnumerator, None, CLSCTX_ALL) else {
            return out;
        };
        let Ok(col) = en.EnumAudioEndpoints(flow, DEVICE_STATE_ACTIVE) else { return out };
        for i in 0..col.GetCount().unwrap_or(0) {
            if let Ok(d) = col.Item(i) {
                out.push(DeviceInfo { id: device_id(&d), name: device_name(&d) });
            }
        }
        out
    }
}

fn default_name(flow: EDataFlow) -> String {
    unsafe {
        CoCreateInstance::<_, IMMDeviceEnumerator>(&MMDeviceEnumerator, None, CLSCTX_ALL)
            .and_then(|en| en.GetDefaultAudioEndpoint(flow, eConsole))
            .map(|d| device_name(&d))
            .unwrap_or_else(|_| "none".into())
    }
}

/// Active playback devices, by endpoint id and friendly name.
/// Call from a thread that has COM initialised.
pub fn list_devices() -> Vec<DeviceInfo> {
    list(eRender)
}

/// Active microphones / input devices.
pub fn list_mics() -> Vec<DeviceInfo> {
    list(eCapture)
}

/// Friendly name of the current Windows default playback device.
pub fn default_device_name() -> String {
    default_name(eRender)
}

/// Friendly name of the current Windows default microphone.
pub fn default_mic_name() -> String {
    default_name(eCapture)
}

unsafe fn device_id(d: &IMMDevice) -> String {
    unsafe {
        match d.GetId() {
            Ok(p) => {
                let s = p.to_string().unwrap_or_default();
                CoTaskMemFree(Some(p.0 as *const _));
                s
            }
            Err(_) => String::new(),
        }
    }
}

unsafe fn device_name(d: &IMMDevice) -> String {
    unsafe {
        d.OpenPropertyStore(STGM_READ)
            .and_then(|ps| ps.GetValue(&PKEY_Device_FriendlyName))
            .map(|v| v.to_string())
            .unwrap_or_default()
    }
}

pub struct AudioCapture {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl AudioCapture {
    pub fn start(src: AudioSource, ring: Arc<Mutex<AudioRing>>) -> AudioCapture {
        let stop = Arc::new(AtomicBool::new(false));
        let stop2 = stop.clone();
        let thread = std::thread::spawn(move || {
            let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
            keep_going(&stop2, std::time::Duration::from_secs(1), |e| log(format!("audio {src:?} failed, retrying: {e}")), || unsafe {
                run(&src, &ring, &stop2)
            });
        });
        AudioCapture { stop, thread: Some(thread) }
    }

    pub fn stop(mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// Run `capture` again whenever it ends before `stop`. Windows closes the
/// stream when a device is unplugged, reset or changes format; the sound has
/// to come back by itself. `report` hears about each different error once.
fn keep_going<E: std::fmt::Display>(
    stop: &AtomicBool,
    pause: std::time::Duration,
    report: impl Fn(&E),
    mut capture: impl FnMut() -> Result<(), E>,
) {
    let mut last = String::new();
    while !stop.load(Ordering::SeqCst) {
        let began = std::time::Instant::now();
        let result = capture();
        // it worked for a while: the next failure is news again
        if began.elapsed().as_secs() >= 10 {
            last.clear();
        }
        if let Err(e) = result {
            let text = e.to_string();
            if text != last {
                report(&e);
                last = text;
            }
            let until = std::time::Instant::now() + pause;
            while !stop.load(Ordering::SeqCst) && std::time::Instant::now() < until {
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
        }
    }
}

#[test]
fn capture_restarts_until_stopped() {
    let stop = AtomicBool::new(false);
    let (mut runs, reports) = (0, std::cell::Cell::new(0));
    keep_going(&stop, std::time::Duration::ZERO, |_: &&str| reports.set(reports.get() + 1), || {
        runs += 1;
        match runs {
            1 | 2 => Err("device invalidated"),
            3 => Ok(()), // default device changed
            4 => Err("no device"),
            _ => {
                stop.store(true, Ordering::SeqCst);
                Ok(())
            }
        }
    });
    assert_eq!((runs, reports.get()), (5, 2));
}

/// Closes an event handle when the capture ends.
struct Event(HANDLE);

impl Drop for Event {
    fn drop(&mut self) {
        let _ = unsafe { CloseHandle(self.0) };
    }
}

unsafe fn default_id(flow: EDataFlow) -> Option<String> {
    unsafe {
        let en: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).ok()?;
        en.GetDefaultAudioEndpoint(flow, eConsole).ok().map(|d| device_id(&d))
    }
}

#[implement(IActivateAudioInterfaceCompletionHandler, IAgileObject)]
struct Activated {
    event: isize,
}

// IAgileObject has no methods: marking it lets the async activation call us
// back from any thread.
impl IAgileObject_Impl for Activated_Impl {}

impl IActivateAudioInterfaceCompletionHandler_Impl for Activated_Impl {
    fn ActivateCompleted(
        &self,
        _op: Ref<IActivateAudioInterfaceAsyncOperation>,
    ) -> windows_core::Result<()> {
        unsafe { SetEvent(HANDLE(self.event as *mut _)) }
    }
}

unsafe fn process_client(pid: u32) -> windows_core::Result<IAudioClient> {
    unsafe {
        let mut params = AUDIOCLIENT_ACTIVATION_PARAMS {
            ActivationType: AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
            Anonymous: AUDIOCLIENT_ACTIVATION_PARAMS_0 {
                ProcessLoopbackParams: AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS {
                    TargetProcessId: pid,
                    ProcessLoopbackMode: PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE,
                },
            },
        };
        // ManuallyDrop: PROPVARIANT's Drop calls PropVariantClear, which would
        // CoTaskMemFree our stack-allocated blob and corrupt the heap.
        let mut pv = std::mem::ManuallyDrop::new(PROPVARIANT::default());
        let inner = &mut *pv.Anonymous.Anonymous;
        inner.vt = VT_BLOB;
        inner.Anonymous.blob.cbSize = std::mem::size_of::<AUDIOCLIENT_ACTIVATION_PARAMS>() as u32;
        inner.Anonymous.blob.pBlobData = &mut params as *mut _ as *mut u8;

        log("audio: activating process loopback");
        let event = CreateEventW(None, false, false, None)?;
        let handler: IActivateAudioInterfaceCompletionHandler =
            Activated { event: event.0 as isize }.into();
        let op = ActivateAudioInterfaceAsync(
            VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK,
            &IAudioClient::IID,
            Some(&*pv),
            &handler,
        )?;
        if WaitForSingleObject(event, 5000) != WAIT_OBJECT_0 {
            return Err(windows_core::Error::new(
                windows_core::HRESULT(0x8000_000Au32 as i32),
                "process loopback activation timed out",
            ));
        }
        let _ = CloseHandle(event);
        log("audio: activation completed");
        let mut hr = windows_core::HRESULT(0);
        let mut unk: Option<windows_core::IUnknown> = None;
        op.GetActivateResult(&mut hr, &mut unk)?;
        hr.ok()?;
        unk.ok_or_else(|| windows_core::Error::from_hresult(windows_core::HRESULT(0x80004003u32 as i32)))?
            .cast()
    }
}

unsafe fn device_client(id: Option<&str>, flow: EDataFlow) -> windows_core::Result<IAudioClient> {
    unsafe {
        let en: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
        let dev = match id {
            Some(id) => {
                let w = crate::util::wide(id);
                en.GetDevice(windows_core::PCWSTR(w.as_ptr()))?
            }
            None => en.GetDefaultAudioEndpoint(flow, eConsole)?,
        };
        log(format!("audio: device '{}'", device_name(&dev)));
        dev.Activate(CLSCTX_ALL, None)
    }
}

/// Ok = stopped, or the Windows default device changed (start again on it).
unsafe fn run(src: &AudioSource, ring: &Mutex<AudioRing>, stop: &AtomicBool) -> windows_core::Result<()> {
    unsafe {
        // following the Windows default: notice when it becomes another device
        let follow = match src {
            AudioSource::Device(None) => Some(eRender),
            AudioSource::Mic(None) => Some(eCapture),
            _ => None,
        };
        let device = follow.and_then(|f| default_id(f));
        let client = match src {
            AudioSource::Process(pid) => process_client(*pid)?,
            AudioSource::Device(id) => device_client(id.as_deref(), eRender)?,
            AudioSource::Mic(id) => device_client(id.as_deref(), eCapture)?,
        };
        // a mic is captured directly; everything else is a loopback of playback
        let loopback = if matches!(src, AudioSource::Mic(_)) { 0 } else { AUDCLNT_STREAMFLAGS_LOOPBACK };
        log("audio: client activated");
        // Ask for 48 kHz 16-bit stereo; Windows converts whatever the device runs at.
        let fmt = WAVEFORMATEX {
            wFormatTag: 1, // WAVE_FORMAT_PCM
            nChannels: 2,
            nSamplesPerSec: RATE as u32,
            nAvgBytesPerSec: RATE as u32 * 4,
            nBlockAlign: 4,
            wBitsPerSample: 16,
            cbSize: 0,
        };
        client.Initialize(
            AUDCLNT_SHAREMODE_SHARED,
            loopback
                | AUDCLNT_STREAMFLAGS_EVENTCALLBACK
                | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
                | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
            2_000_000, // 200 ms
            0,
            &fmt,
            None,
        )?;
        log("audio: initialized");
        let event = Event(CreateEventW(None, false, false, None)?);
        client.SetEventHandle(event.0)?;
        let cap: IAudioCaptureClient = client.GetService()?;
        client.Start()?;
        log(format!("audio {src:?} started"));

        let mut logged_first = false;
        let mut checked = std::time::Instant::now();
        // test hook: act once as if the device had been reset
        static FAIL_AFTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(u64::MAX);
        if let Some(s) = std::env::var("CLIPPER_AUDIO_FAIL").ok().and_then(|v| v.parse().ok()) {
            let _ = FAIL_AFTER.compare_exchange(u64::MAX, s, Ordering::SeqCst, Ordering::SeqCst);
        }
        let began = checked;
        while !stop.load(Ordering::SeqCst) {
            // loopback stays quiet during silence; the timeout keeps us responsive
            WaitForSingleObject(event.0, 100);
            if FAIL_AFTER.load(Ordering::SeqCst) <= began.elapsed().as_secs() {
                FAIL_AFTER.store(u64::MAX - 1, Ordering::SeqCst);
                return Err(windows_core::Error::from_hresult(AUDCLNT_E_DEVICE_INVALIDATED));
            }
            if let Some(flow) = follow
                && checked.elapsed().as_secs() >= 2
            {
                checked = std::time::Instant::now();
                let now = default_id(flow);
                if now.is_some() && now != device {
                    let _ = client.Stop();
                    log("audio: the Windows default device changed, following it");
                    return Ok(());
                }
            }
            loop {
                let n = cap.GetNextPacketSize()?;
                if n == 0 {
                    break;
                }
                let mut data: *mut u8 = std::ptr::null_mut();
                let mut frames = 0u32;
                let mut flags = 0u32;
                let mut qpc = 0u64;
                cap.GetBuffer(&mut data, &mut frames, &mut flags, None, Some(&mut qpc))?;
                let count = frames as usize * 2;
                let silent = flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0;
                let pcm: Vec<i16> = if silent || data.is_null() {
                    vec![0; count]
                } else {
                    std::slice::from_raw_parts(data as *const i16, count).to_vec()
                };
                cap.ReleaseBuffer(frames)?;
                // packet time; fall back to "now minus its length" if not reported
                let t = if qpc != 0 {
                    qpc as i64
                } else {
                    now_100ns() - frames as i64 * TICKS_PER_SEC / RATE
                };
                ring.lock().unwrap().push(&pcm, t);
                if !logged_first {
                    logged_first = true;
                    log(format!("audio: first packet {frames} frames, flags {flags:#x}, qpc {qpc}"));
                }
            }
        }
        let _ = client.Stop();
        log(format!("audio {src:?} stopped"));
        Ok(())
    }
}
