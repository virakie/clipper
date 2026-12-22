//! Clipper: a background replay buffer. Tray icon + a small window;
//! Shift+F3 saves the last N seconds. Portable: everything lives next to the exe.
//!
//!   clipper.exe [--mode main|second|game|off] [--window TITLE]   start / switch capture
//!   clipper.exe --show | --toggle                                 open / toggle the window
//!   clipper.exe --audio game|device|off  --device "NAME"          sound source
//!   clipper.exe --mic on|off  --mic-device "NAME"                 microphone
//!   clipper.exe --save | --quit
//!
//! A second launch forwards its command to the running instance.

#![windows_subsystem = "windows"]

mod audio;
mod buffer;
mod config;
mod detect;
mod encoder;
mod hotkey;
mod media;
mod save;
mod trim;
mod ui;
mod update;
mod util;
mod video;

use audio::{AudioCapture, AudioSource, DeviceInfo};
use buffer::{AudioRing, VideoRing};
use config::Config;
use detect::Target;
use std::cell::RefCell;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use ui::Ui;
use util::{log, wide};
use video::{Source, VideoPipeline};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::Com::*;
use windows::Win32::System::DataExchange::COPYDATASTRUCT;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Registry::*;
use windows::Win32::UI::HiDpi::{DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext};
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::Shell::*;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows_core::{PCWSTR, PWSTR, w};

/// The single-instance key. Test runs (env CLIPPER_TEST) get their own, so a
/// test copy can never forward commands to (or quit) the live Clipper.
fn class() -> PCWSTR {
    static NAME: std::sync::OnceLock<Vec<u16>> = std::sync::OnceLock::new();
    let n = NAME.get_or_init(|| {
        let suffix = if std::env::var_os("CLIPPER_TEST").is_some() { "Test" } else { "" };
        wide(&format!("ClipperHiddenWindow{suffix}"))
    });
    PCWSTR(n.as_ptr())
}
const WM_TRAY: u32 = WM_APP + 1;
/// the page posted commands into ui::QUEUE
pub const WM_UI_CMD: u32 = WM_APP + 2;
/// a save finished
const WM_SAVED: u32 = WM_APP + 3;
const TIMER_TICK: usize = 1;
/// after an automatic switch, seconds without the game before going back
const AUTO_BACK_SECS: u32 = 30;
const TIMER_UI: usize = 2;
const HOTKEY_SAVE: i32 = 1;
const HOTKEY_WINDOW: i32 = 2;
const ID_SHOW: u32 = 5;
/// tray menu monitor modes: ID_MONITOR + index
const ID_MONITOR: u32 = 40;
const ID_GAME: u32 = 12;
const ID_OFF: u32 = 13;
const ID_SAVE: u32 = 20;
const ID_FOLDER: u32 = 21;
const ID_UPDATE: u32 = 22;
const ID_QUIT: u32 = 30;
const RED: (u8, u8, u8) = (0xC9, 0x36, 0x1B);
const GREY: (u8, u8, u8) = (0x6e, 0x6e, 0x74);

#[derive(Clone, Copy, PartialEq, Debug)]
enum Mode {
    /// 0 = main (primary) display, 1 = second, ... (detect::monitors order)
    Monitor(usize),
    Game,
    Off,
}

impl Mode {
    fn parse(s: &str) -> Option<Mode> {
        let s = s.to_lowercase();
        match s.as_str() {
            "ultrawide" => Some(Mode::Monitor(0)),
            "game" => Some(Mode::Game),
            "off" => Some(Mode::Off),
            _ => detect::MONITOR_NAMES.iter().position(|(k, _)| *k == s).map(Mode::Monitor),
        }
    }
    fn key(self) -> &'static str {
        match self {
            Mode::Monitor(i) => detect::MONITOR_NAMES[i].0,
            Mode::Game => "game",
            Mode::Off => "off",
        }
    }
    fn label(self) -> String {
        match self {
            Mode::Monitor(i) => format!("{} monitor", detect::MONITOR_NAMES[i].1),
            Mode::Game => "Game".into(),
            Mode::Off => "Off".into(),
        }
    }
}

struct App {
    cfg: Arc<Config>,
    hwnd: HWND,
    mode: Mode,
    video: Arc<Mutex<VideoRing>>,
    audio: Arc<Mutex<AudioRing>>,
    mic: Arc<Mutex<AudioRing>>,
    pipe: Option<VideoPipeline>,
    acap: Option<AudioCapture>,
    mcap: Option<AudioCapture>,
    /// game mode: the window being captured
    target: Option<Target>,
    source_name: String,
    /// what the current buffer saves as: the game's name or "Clip"; kept
    /// after the game closes
    buf_name: String,
    /// the current buffer has mic sound in it
    buf_mic: bool,
    /// buffers replaced by a newer capture, still within the clip length
    previous: Vec<Replaced>,
    /// captures in a row that died before giving a second of video
    fails: u32,
    /// ffmpeg itself could not be started
    no_ffmpeg: bool,
    /// test hook: capture this window instead of detecting a game
    force_title: Option<String>,
    saving: save::Queue,
    ticks: u32,
    retry_at: u32,
    icon_on: HICON,
    icon_off: HICON,
    /// same discs with a G, shown in Game mode
    icon_game_on: HICON,
    icon_game_off: HICON,
    // settings the window changes (written back to clipper.ini)
    audio_mode: String,
    /// chosen frame rate / output lines, and what the current capture uses
    fps: u32,
    cur_fps: u32,
    encoder: encoder::Encoder,
    testing: Option<encoder::Encoder>,
    previous_encoder: Option<encoder::Encoder>,
    profiles: std::collections::BTreeMap<String, config::Profile>,
    res_height: u32,
    /// source width, height, refresh (0 = nothing captured)
    src: (u32, u32, u32),
    /// sound mode to return to when sound is switched back on
    last_audio_on: String,
    audio_device: String,
    audio_volume: u32,
    mic_on: bool,
    mic_device: String,
    mic_volume: u32,
    seconds: u32,
    out_dir: PathBuf,
    pinned: bool,
    window_pos: Option<(i32, i32)>,
    ui: Option<Ui>,
    devices: Vec<DeviceInfo>,
    mics: Vec<DeviceInfo>,
    prefs: std::collections::BTreeMap<String, String>,
    startup_mode: String,
    /// monitor modes jump to Game mode while a game is in front
    auto_game: bool,
    /// the monitor mode to go back to after an automatic switch to Game mode
    auto_from: Option<Mode>,
    /// seconds the auto-switched game has been gone
    auto_idle: u32,
    /// global shortcuts as text ("Shift+F3", "off"), and why one didn't register
    hotkey_save: String,
    hotkey_window: String,
    hotkey_error: String,
    /// look for new releases (ini update_check), and the version already announced
    update_check: bool,
    update_told: String,
}

/// A replay buffer that made way for another capture (game opened, closed,
/// settings changed). A save right after the switch still includes it.
struct Replaced {
    video: Mutex<VideoRing>,
    audio: Mutex<AudioRing>,
    mic: Mutex<AudioRing>,
    has_mic: bool,
    name: String,
    ended: i64,
    seconds: u32,
}

impl Replaced {
    /// How much of it still falls inside "the last N seconds".
    fn left(&self, now: i64) -> u32 {
        self.seconds.saturating_sub(((now - self.ended).max(0) / util::TICKS_PER_SEC) as u32)
    }
}

/// shorter leftovers than this aren't worth a file of their own
const MIN_LEFTOVER: u32 = 5;
/// tell the user after this many failed starts in a row
const FAILS_TO_TELL: u32 = 2;

const RUN_KEY: PCWSTR = w!("Software\\Microsoft\\Windows\\CurrentVersion\\Run");

/// Is Clipper in the user's Run key (starts with Windows)?
fn startup_enabled() -> bool {
    unsafe {
        let mut key = HKEY::default();
        if RegOpenKeyExW(HKEY_CURRENT_USER, RUN_KEY, Some(0), KEY_READ, &mut key).is_err() {
            return false;
        }
        let ok = RegQueryValueExW(key, w!("Clipper"), None, None, None, None).is_ok();
        let _ = RegCloseKey(key);
        ok
    }
}

/// Add or remove the Run entry. It points at this exe, wherever the portable
/// folder currently is, and starts in `mode`.
fn set_startup(on: bool, mode: &str) {
    unsafe {
        let mut key = HKEY::default();
        if RegOpenKeyExW(HKEY_CURRENT_USER, RUN_KEY, Some(0), KEY_SET_VALUE, &mut key).is_err() {
            log("startup: cannot open the Run key");
            return;
        }
        if on {
            let exe = std::env::current_exe().map(|p| p.display().to_string()).unwrap_or_default();
            let cmd = format!("\"{exe}\" --mode {mode}");
            let w: Vec<u16> = cmd.encode_utf16().chain(std::iter::once(0)).collect();
            let bytes = std::slice::from_raw_parts(w.as_ptr() as *const u8, w.len() * 2);
            let r = RegSetValueExW(key, w!("Clipper"), Some(0), REG_SZ, Some(bytes));
            log(format!("startup on ({cmd}): {r:?}"));
        } else {
            let _ = RegDeleteValueW(key, w!("Clipper"));
            log("startup off");
        }
        let _ = RegCloseKey(key);
    }
}

thread_local! {
    static APP: RefCell<Option<App>> = const { RefCell::new(None) };
}

/// Win32 calls like SetWindowTextW, TrackPopupMenu or a dialog re-enter the
/// window procedure while the app is borrowed; those nested calls are skipped
/// instead of panicking.
fn with_app<R>(f: impl FnOnce(&mut App) -> R) -> Option<R> {
    APP.with(|a| match a.try_borrow_mut() {
        Ok(mut g) => g.as_mut().map(f),
        Err(_) => None,
    })
}

static TASKBAR_CREATED: AtomicU32 = AtomicU32::new(0);

/// Device names look like "SteelSeries Sonar - Gaming (SteelSeries Sonar
/// Virtual Audio Device)"; accept the full name or just the part before " (".
fn device_matches(full: &str, wanted: &str) -> bool {
    let short = full.split(" (").next().unwrap_or(full);
    full.eq_ignore_ascii_case(wanted) || short.eq_ignore_ascii_case(wanted)
}

fn find_device(list: &[DeviceInfo], wanted: &str) -> Option<String> {
    if wanted.eq_ignore_ascii_case("default") {
        return None;
    }
    let found = list.iter().find(|d| device_matches(&d.name, wanted));
    if found.is_none() {
        log(format!("device '{wanted}' not found, using the Windows default"));
    }
    found.map(|d| d.id.clone())
}

/// "Phantom Blade Zero  " -> "PhantomBladeZero": the window title made safe
/// for a file name, no spaces (falls back to the exe name, then "Clip").
fn file_name_for(t: &Target) -> String {
    let clean = |s: &str| {
        let s: String = s
            .chars()
            .map(|c| if c.is_control() || r#"<>:"/\|?*"#.contains(c) { ' ' } else { c })
            .collect();
        // no spaces in file names: "Phantom Blade Zero" -> "PhantomBladeZero"
        let s: String = s
            .split_whitespace()
            .map(|w| {
                let mut c = w.chars();
                c.next().map(|f| f.to_uppercase().chain(c).collect::<String>()).unwrap_or_default()
            })
            .collect();
        s.trim_matches('.').chars().take(60).collect::<String>()
    };
    let title = clean(&t.title);
    if !title.is_empty() {
        return title;
    }
    let exe = clean(t.exe.trim_end_matches(".exe"));
    if exe.is_empty() { "Clip".into() } else { exe }
}

/// Output size for a source of `sw` x `sh`: its own shape at `lines` lines
/// (never above the source), so a 21:9 source stays 21:9.
fn fit_size(sw: u32, sh: u32, lines: u32) -> (u32, u32) {
    let h = sh.min(lines).max(2) as u64;
    let w = ((sw as u64 * h / sh.max(1) as u64) as u32) & !1;
    (w.max(2), (h as u32) & !1)
}

/// A game window's client size (falls back to 1920x1080).
fn game_client(hwnd: HWND) -> (u32, u32) {
    let mut r = RECT::default();
    if unsafe { GetClientRect(hwnd, &mut r) }.is_err() || r.right <= 0 || r.bottom <= 0 {
        return (1920, 1080);
    }
    (r.right as u32, r.bottom as u32)
}

fn level_text(ring: &Mutex<AudioRing>, running: bool) -> (f32, String) {
    if !running {
        return (-100.0, "off".into());
    }
    let a = ring.lock().unwrap();
    if a.last_push == 0 || util::now_100ns() - a.last_push > 15_000_000 {
        return (-100.0, "silent".into());
    }
    let db = a.level_db(0.4);
    if db < -60.0 { (-100.0, "silent".into()) } else { (db, format!("{db:.0} dB")) }
}

impl App {
    fn game_key(&self) -> Option<&str> {
        self.target.as_ref().map(|t| t.exe.as_str()).filter(|s| !s.is_empty() && !s.contains('='))
    }

    fn profile(&self) -> config::Profile {
        self.game_key().and_then(|k| self.profiles.get(k)).copied()
            .unwrap_or(config::Profile { height: self.res_height, fps: self.fps, seconds: self.seconds })
    }

    fn restart_video(&mut self) {
        if let Some(t) = self.target.clone() {
            let (cw, ch) = game_client(t.hwnd);
            self.set_source(cw, ch, detect::monitor_of(t.hwnd).map(|m| m.refresh).unwrap_or(0));
            let (w, h) = fit_size(cw, ch, self.profile().height);
            let name = if t.title.is_empty() { t.exe.clone() } else { t.title.clone() };
            self.start_capture(Source::Window(t.hwnd.0 as u64), w, h, Some(t.pid), name);
            if self.pipe.is_none() { self.target = None; }
        } else if matches!(self.mode, Mode::Monitor(_)) {
            self.start_monitor();
        }
        self.push_ui();
    }

    fn stop_capture(&mut self) {
        if let Some(p) = self.pipe.take() {
            p.stop();
        }
        if let Some(a) = self.acap.take() {
            a.stop();
        }
        if let Some(m) = self.mcap.take() {
            m.stop();
        }
    }

    /// What to record for sound. `game_pid` is set when a game is captured:
    /// then only the game's own sound goes in, never music or videos playing
    /// beside it. Other modes record everything on the chosen device.
    fn audio_source(&self, game_pid: Option<u32>) -> Option<AudioSource> {
        match (self.audio_mode.as_str(), game_pid) {
            ("off", _) => None,
            (_, Some(pid)) => Some(AudioSource::Process(pid)),
            _ => Some(AudioSource::Device(find_device(&audio::list_devices(), &self.audio_device))),
        }
    }

    fn start_capture(&mut self, src: Source, w: u32, h: u32, game_pid: Option<u32>, name: String) {
        self.stop_capture();
        self.keep_buffer();
        self.buf_name = match &self.target {
            Some(t) if game_pid.is_some() => file_name_for(t),
            _ => "Clip".into(),
        };
        self.buf_mic = false;
        let seconds = self.profile().seconds;
        let mut ring = VideoRing::new(self.cur_fps, seconds, self.cfg.video_mib);
        ring.encoder = self.encoder;
        *self.video.lock().unwrap() = ring;
        *self.audio.lock().unwrap() = AudioRing::new(seconds);
        *self.mic.lock().unwrap() = AudioRing::new(seconds);
        match VideoPipeline::start(&self.cfg, self.encoder, src, w, h, self.cur_fps, self.video.clone()) {
            Ok(p) => {
                self.pipe = Some(p);
                self.no_ffmpeg = false;
            }
            Err(e) => {
                self.no_ffmpeg = true;
                self.capture_failed();
                log(format!("could not start ffmpeg ({}): {e}", self.cfg.ffmpeg.display()));
                return;
            }
        }
        if std::env::var_os("CLIPPER_NOAUDIO").is_none() {
            if let Some(a) = self.audio_source(game_pid) {
                self.acap = Some(AudioCapture::start(a, self.audio.clone()));
            }
            self.start_mic();
        }
        log(format!("capturing {name} at {w}x{h} {} fps", self.cur_fps));
        self.source_name = name;
    }

    /// Set the buffer aside before a new capture overwrites it.
    fn keep_buffer(&mut self) {
        let (seconds, fps) = (self.seconds, self.cur_fps);
        let video = std::mem::replace(&mut *self.video.lock().unwrap(), VideoRing::new(fps, seconds, self.cfg.video_mib));
        let audio = std::mem::replace(&mut *self.audio.lock().unwrap(), AudioRing::new(seconds));
        let mic = std::mem::replace(&mut *self.mic.lock().unwrap(), AudioRing::new(seconds));
        self.drop_old_buffers();
        if let Some(ended) = video.last_arrival()
            && video.seconds_buffered() >= MIN_LEFTOVER as f64
        {
            let seconds = video.seconds;
            // two at most: each can be hundreds of MB
            if self.previous.len() >= 2 {
                self.previous.remove(0);
            }
            self.previous.push(Replaced {
                video: Mutex::new(video),
                audio: Mutex::new(audio),
                mic: Mutex::new(mic),
                has_mic: self.buf_mic,
                name: self.buf_name.clone(),
                ended,
                seconds,
            });
        }
    }

    fn drop_old_buffers(&mut self) {
        let now = util::now_100ns();
        self.previous.retain(|p| p.left(now) >= MIN_LEFTOVER);
    }

    /// A capture died before giving any video: wait longer each time, and
    /// say so once instead of failing silently forever.
    fn capture_failed(&mut self) {
        self.fails += 1;
        self.retry_at = self.ticks + 3 * self.fails.min(10);
        if self.fails != FAILS_TO_TELL {
            return;
        }
        if self.no_ffmpeg {
            self.notify("Clipper isn't recording", "ffmpeg.exe could not be started. It belongs next to clipper.exe.");
        } else if self.testing.is_none() {
            self.find_encoder();
        }
    }

    /// Is the encoder the problem? Then look for one that works on this PC.
    fn find_encoder(&mut self) {
        let current = self.encoder;
        self.testing = Some(current);
        log(format!("capture keeps failing, testing {}", current.key()));
        let (exe, qp, owner) = (self.cfg.ffmpeg.clone(), self.cfg.qp, self.hwnd.0 as isize);
        std::thread::spawn(move || {
            let works = |e: encoder::Encoder| match e.check(&exe, qp) {
                Ok(()) => true,
                Err(err) => {
                    log(format!("{} test failed: {err}", e.key()));
                    false
                }
            };
            let found = if works(current) {
                "same"
            } else {
                encoder::Encoder::ALL.into_iter().filter(|e| *e != current).find(|e| works(*e)).map_or("none", |e| e.key())
            };
            ui::send(HWND(owner as *mut _), format!("encoder_found {found}"));
        });
    }

    fn encoder_found(&mut self, found: &str) {
        self.testing = None;
        let old = self.encoder;
        match encoder::Encoder::parse(found) {
            Some(enc) => {
                log(format!("encoder {} doesn't work here, using {}", old.key(), enc.key()));
                self.encoder = enc;
                self.fails = 0;
                self.retry_at = 0;
                // no NVIDIA driver = never going to work: remember the switch.
                // Otherwise it may be a passing hiccup, so only for this run.
                if old.impossible() {
                    config::set_value("encoder", enc.key());
                }
                self.notify("Clipper changed its encoder", &format!("{} doesn't work on this PC right now. Recording with {}.", old.label(), enc.label()));
            }
            // a game window that closed at once also lands here: stay quiet
            None if found == "same" && self.mode == Mode::Game => {}
            None => self.notify("Clipper isn't recording", "The capture keeps stopping. Details are in ffmpeg.log next to clipper.exe."),
        }
        self.push_ui();
    }

    fn start_mic(&mut self) {
        if !self.mic_on {
            self.buf_mic = false;
        }
        if let Some(m) = self.mcap.take() {
            m.stop();
        }
        if self.mic_on && self.capturing() {
            let id = find_device(&audio::list_mics(), &self.mic_device);
            self.mcap = Some(AudioCapture::start(AudioSource::Mic(id), self.mic.clone()));
            self.buf_mic = true;
        }
    }

    /// Swap only the sound source; the video buffer keeps running.
    fn restart_audio(&mut self) {
        if let Some(a) = self.acap.take() {
            a.stop();
        }
        if !self.capturing() {
            return;
        }
        let pid = if self.mode == Mode::Game { self.target.as_ref().map(|t| t.pid) } else { None };
        match self.audio_source(pid) {
            Some(src) => {
                log(format!("audio -> {src:?}"));
                self.acap = Some(AudioCapture::start(src, self.audio.clone()));
            }
            None => log("audio -> off"),
        }
    }

    fn set_mode(&mut self, mode: Mode) {
        log(format!("mode -> {mode:?}"));
        self.mode = mode;
        self.auto_from = None;
        self.auto_idle = 0;
        self.stop_capture();
        self.target = None;
        self.source_name.clear();
        if matches!(mode, Mode::Monitor(_)) {
            self.start_monitor();
        }
        let t = wide(&format!("Clipper - {}", self.mode.label()));
        unsafe {
            let _ = SetWindowTextW(self.hwnd, PCWSTR(t.as_ptr()));
        }
        self.tick();
    }

    /// Remember what is being captured (for the size / fps menus) and pick the
    /// frame rate: the chosen one, but never above the display refresh rate.
    fn set_source(&mut self, w: u32, h: u32, refresh: u32) {
        self.src = (w, h, refresh);
        let fps = self.profile().fps;
        self.cur_fps = if refresh >= 10 { fps.min(refresh) } else { fps };
    }

    /// When nothing is captured, the menus offer what the biggest display allows.
    fn source_or_largest(&self) -> (u32, u32, u32) {
        if self.capturing() && self.src.1 > 0 {
            return self.src;
        }
        detect::monitors()
            .iter()
            .map(|m| (m.width as u32, m.height as u32, m.refresh))
            .max_by_key(|m| (m.1, m.2))
            .unwrap_or((1920, 1080, 60))
    }

    fn start_monitor(&mut self) {
        let mons = detect::monitors();
        let Mode::Monitor(i) = self.mode else { return };
        // a display that's gone (unplugged third screen) falls back to the main one
        let Some(m) = mons.get(i).or(mons.first()) else {
            log("no monitor found");
            return;
        };
        let (mw, mh, mr) = (m.width as u32, m.height as u32, m.refresh);
        let handle = m.handle.0 as u64;
        self.set_source(mw, mh, mr);
        let (w, h) = fit_size(mw, mh, self.res_height);
        let name = format!("{} ({}x{})", self.mode.label(), m.width, m.height);
        self.start_capture(Source::Monitor(handle), w, h, None, name);
    }

    fn tick(&mut self) {
        self.ticks += 1;
        // look for a new release 15 s after start, then every 6 hours
        if self.update_check && (self.ticks == 15 || self.ticks % 21600 == 0) {
            update::check(self.hwnd.0 as isize, false);
        }
        // A synthetic check cannot exercise the graphics capture adapter.
        // Keep the last working encoder until real video arrives.
        if let Some(previous) = self.previous_encoder && self.pipe.is_some() {
            if self.video.lock().unwrap().seconds_buffered() >= 1.0 {
                self.previous_encoder = None;
            } else if self.pipe.as_ref().is_some_and(|p| !p.alive.load(Ordering::SeqCst)) {
                self.previous_encoder = None;
                self.encoder = previous;
                config::set_value("encoder", previous.key());
                self.notify("Capture did not start", &format!("Restored {}.", previous.label()));
            }
        }
        self.drop_old_buffers();
        let working = self.pipe.is_some() && self.video.lock().unwrap().seconds_buffered() >= 1.0;
        if working {
            self.fails = 0;
        }
        // ffmpeg died (window closed mid-capture, driver hiccup, ...)
        if self.pipe.as_ref().is_some_and(|p| !p.alive.load(Ordering::SeqCst)) {
            log("capture ended");
            self.stop_capture();
            self.target = None;
            if working {
                self.retry_at = self.ticks + 3;
            } else {
                self.capture_failed();
            }
        }
        match self.mode {
            Mode::Game => {
                // closed, or hidden (an overlay that's done) counts as gone
                if let Some(t) = &self.target
                    && !unsafe { IsWindow(Some(t.hwnd)).as_bool() && IsWindowVisible(t.hwnd).as_bool() }
                {
                    log(format!("{} closed", t.exe));
                    self.stop_capture(); // keep the buffer: it can still be saved
                    self.target = None;
                }
                let found = match &self.force_title {
                    Some(title) => detect::window_by_title(title),
                    None => detect::foreground_game(&self.cfg),
                };
                if let Some(t) = found
                    && self.target.as_ref().map(|c| c.hwnd) != Some(t.hwnd)
                    && self.ticks >= self.retry_at
                {
                    log(format!("game: {} (pid {})", t.exe, t.pid));
                    self.target = Some(t);
                    self.restart_video();
                }
                // auto-switched here: go back once the game has been gone a while
                // (the grace period leaves time to save the last moments)
                if let Some(back) = self.auto_from {
                    if self.target.is_some() {
                        self.auto_idle = 0;
                    } else {
                        self.auto_idle += 1;
                        if self.auto_idle >= AUTO_BACK_SECS {
                            log("auto: game gone, back to the monitor");
                            self.set_mode(back);
                            return;
                        }
                    }
                }
            }
            Mode::Monitor(_) => {
                // a game in front: record just the game (and only its sound)
                if self.auto_game && detect::foreground_game(&self.cfg).is_some() {
                    let back = self.mode;
                    log("auto: game in front, switching to Game mode");
                    self.set_mode(Mode::Game);
                    self.auto_from = Some(back);
                    self.push_ui();
                    return;
                }
                if self.pipe.is_none() && self.ticks >= self.retry_at {
                    self.start_monitor();
                }
            }
            Mode::Off => {}
        }
        if self.ticks == 4 {
            promote_tray_icon();
        }
        self.update_tray(false);
    }

    fn capturing(&self) -> bool {
        self.pipe.is_some()
    }

    fn what(&self) -> String {
        match self.mode {
            Mode::Off => "off".into(),
            _ if self.capturing() => self.source_name.clone(),
            Mode::Game => "waiting for a fullscreen game".into(),
            _ => "starting...".into(),
        }
    }

    fn tooltip(&self) -> String {
        let secs = self.video.lock().unwrap().seconds_buffered() as u32;
        let (_, snd) = level_text(&self.audio, self.acap.is_some());
        let (_, mic) = level_text(&self.mic, self.mcap.is_some());
        format!(
            "Clipper: {} - {}\nbuffer {}:{:02}\nsound {snd}, mic {mic}",
            self.mode.label(),
            self.what(),
            secs / 60,
            secs % 60
        )
    }

    /// Everything the window shows.
    fn ui_state(&mut self) -> ui::UiState {
        // device lists are cheap but not free; refresh them every few pushes
        if self.devices.is_empty() || self.ticks % 5 == 0 {
            self.devices = audio::list_devices();
            self.mics = audio::list_mics();
        }
        let (buffer, mb, delivery, limited) = {
            let v = self.video.lock().unwrap();
            (v.seconds_buffered(), v.megabytes(), v.delivery(util::now_100ns()), v.memory_limited)
        };
        let (level, snd_text) = level_text(&self.audio, self.acap.is_some());
        let (mic_level, mic_text) = level_text(&self.mic, self.mcap.is_some());
        // the full device name, even if the ini holds the short one
        let full = |list: &[DeviceInfo], want: &str| {
            list.iter()
                .find(|d| device_matches(&d.name, want))
                .map(|d| d.name.clone())
                .unwrap_or_else(|| "default".into())
        };
        let names = |l: &[DeviceInfo]| l.iter().map(|d| d.name.clone()).collect::<Vec<_>>();
        let (last, last_ok) = save::LAST
            .lock()
            .unwrap()
            .as_ref()
            .map(|(t, ok, _)| (t.clone(), *ok))
            .unwrap_or_default();
        // one lock, released before the struct is built (two locks in the
        // literal below deadlocked: the first guard lives to the end of it)
        let (update_ver, update_busy) = {
            let s = update::STATE.lock().unwrap();
            (s.available.as_ref().map(|r| r.version.clone()).unwrap_or_default(), s.busy.clone())
        };
        ui::UiState {
            capturing: self.capturing(),
            mode: self.mode.key().into(),
            what: self.what(),
            buffer,
            seconds: self.profile().seconds,
            encoder: self.encoder,
            testing: self.testing,
            game: self.game_key().unwrap_or_default().to_owned(),
            custom: self.game_key().is_some_and(|k| self.profiles.contains_key(k)),
            mb,
            delivery,
            limited,
            budget: self.cfg.video_mib,
            pending: self.saving.pending(),
            save_notice: self.prefs.get("save_notice").is_some_and(|v| v == "on"),
            audio: self.audio_mode.clone(),
            device: full(&self.devices, &self.audio_device),
            devices: names(&self.devices),
            default_device: audio::default_device_name(),
            level,
            level_text: snd_text,
            mic_on: self.mic_on,
            mic: full(&self.mics, &self.mic_device),
            mics: names(&self.mics),
            default_mic: audio::default_mic_name(),
            mic_level,
            mic_level_text: mic_text,
            mic_volume: self.mic_volume,
            volume: self.audio_volume,
            out: self.out_dir.to_string_lossy().into(),
            pinned: self.pinned,
            last,
            last_ok,
            startup: startup_enabled(),
            auto_game: self.auto_game,
            startup_mode: self.startup_mode.clone(),
            compact: self.prefs.get("view").is_some_and(|v| v == "compact"),
            height: self.profile().height,
            fps: self.profile().fps,
            cur_fps: self.cur_fps,
            src: self.source_or_largest(),
            trim_mb: self.prefs.get("trim_mb").and_then(|v| v.parse().ok()).unwrap_or(20.0),
            trim_codec: self.prefs.get("trim_codec").cloned().unwrap_or_else(|| "av1".into()),
            monitors: detect::monitors().iter().take(detect::MONITOR_NAMES.len()).map(|m| format!("{}x{}", m.width, m.height)).collect(),
            hotkey_save: self.hotkey_save.clone(),
            hotkey_window: self.hotkey_window.clone(),
            hotkey_error: self.hotkey_error.clone(),
            version: update::current(),
            update_check: self.update_check,
            update_ver,
            update_busy,
        }
    }

    /// A Windows notification from the tray icon.
    fn notify(&self, title: &str, text: &str) {
        let mut nid = NOTIFYICONDATAW {
            cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: self.hwnd,
            uID: 1,
            uFlags: NIF_INFO,
            dwInfoFlags: NIIF_INFO,
            ..Default::default()
        };
        let t: Vec<u16> = title.encode_utf16().take(63).collect();
        nid.szInfoTitle[..t.len()].copy_from_slice(&t);
        let b: Vec<u16> = text.encode_utf16().take(255).collect();
        nid.szInfo[..b.len()].copy_from_slice(&b);
        unsafe {
            let _ = Shell_NotifyIconW(NIM_MODIFY, &nid);
        }
    }

    /// An update thread finished.
    fn update_event(&mut self, ev: usize) {
        let (available, message, manual) = {
            let s = update::STATE.lock().unwrap();
            (s.available.as_ref().map(|r| r.version.clone()), s.message.clone(), s.manual)
        };
        match ev {
            update::EV_CHECKED => match available {
                // tell once per version, or whenever the user asked
                Some(v) if manual || self.update_told != v => {
                    self.notify(&format!("Clipper v{v} is available"), "Open Clipper's menu (or right-click the tray icon) and pick \"Update to ...\".");
                    self.update_told = v;
                }
                None if manual => self.notify("Clipper is up to date", &message),
                _ => {}
            },
            update::EV_READY => {
                let mut args = vec!["--mode".to_string(), self.mode.key().to_string()];
                if self.ui_visible() {
                    args.push("--show".into());
                }
                *update::RESTART.lock().unwrap() = Some(args);
                // quit outside this borrow of the app (quit needs it too)
                ui::QUEUE.lock().unwrap().push_back("quit".into());
                unsafe {
                    let _ = PostMessageW(Some(self.hwnd), WM_UI_CMD, WPARAM(0), LPARAM(0));
                }
                return;
            }
            _ => {
                // auto checks fail quietly (offline); asked-for ones and installs don't
                if manual || message.starts_with("Update failed") {
                    self.notify("Clipper update", &message);
                }
            }
        }
        self.push_ui();
    }

    /// (Re)register both global shortcuts; a combo another app already owns
    /// is reported in the window instead.
    fn register_hotkeys(&mut self) {
        let mut errors = Vec::new();
        for (id, text) in [(HOTKEY_SAVE, self.hotkey_save.clone()), (HOTKEY_WINDOW, self.hotkey_window.clone())] {
            unsafe {
                let _ = UnregisterHotKey(Some(self.hwnd), id);
            }
            let Some((mods, vk)) = hotkey::parse(&text) else { continue }; // "off"
            let ok = unsafe { RegisterHotKey(Some(self.hwnd), id, HOT_KEY_MODIFIERS(mods) | MOD_NOREPEAT, vk) }.is_ok();
            if !ok {
                errors.push(text);
            }
        }
        // just the combos ("Shift+F3 and Ctrl+Alt+C"); the window words it
        self.hotkey_error = errors.join(" and ");
        log(format!("hotkeys: save {}, window {} {}", self.hotkey_save, self.hotkey_window, self.hotkey_error));
    }

    fn unregister_hotkeys(&self) {
        unsafe {
            let _ = UnregisterHotKey(Some(self.hwnd), HOTKEY_SAVE);
            let _ = UnregisterHotKey(Some(self.hwnd), HOTKEY_WINDOW);
        }
    }

    fn push_ui(&mut self) {
        if self.ui.as_ref().is_some_and(|u| u.visible()) {
            let s = self.ui_state();
            if let Some(ui) = &self.ui {
                ui.update(s);
            }
        }
    }

    fn ui_visible(&self) -> bool {
        self.ui.as_ref().is_some_and(|u| u.visible())
    }

    /// The window is created once and then only shown / hidden.
    fn show_ui(&mut self) {
        if self.ui.is_none() {
            self.ui = Ui::create(self.hwnd, self.window_pos, self.pinned, self.cfg.ffmpeg.clone());
        }
        let s = self.ui_state();
        if let Some(ui) = &self.ui {
            ui.update(s);
            ui.show();
            unsafe { SetTimer(Some(self.hwnd), TIMER_UI, 250, None) };
        }
    }

    fn hide_ui(&mut self) {
        if let Some(ui) = &self.ui
            && ui.visible()
        {
            if let Some((x, y)) = ui.position() {
                self.window_pos = Some((x, y));
                config::set_value("window_x", &x.to_string());
                config::set_value("window_y", &y.to_string());
            }
            ui.hide();
            unsafe {
                let _ = KillTimer(Some(self.hwnd), TIMER_UI);
            }
        }
    }

    fn update_tray(&self, add: bool) {
        let mut nid = NOTIFYICONDATAW {
            cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: self.hwnd,
            uID: 1,
            uFlags: NIF_MESSAGE | NIF_ICON | NIF_TIP,
            uCallbackMessage: WM_TRAY,
            hIcon: match (self.mode == Mode::Game, self.capturing()) {
                (false, true) => self.icon_on,
                (false, false) => self.icon_off,
                (true, true) => self.icon_game_on,
                (true, false) => self.icon_game_off,
            },
            ..Default::default()
        };
        let tip: Vec<u16> = self.tooltip().encode_utf16().take(127).collect();
        nid.szTip[..tip.len()].copy_from_slice(&tip);
        unsafe {
            if add || !Shell_NotifyIconW(NIM_MODIFY, &nid).as_bool() {
                let _ = Shell_NotifyIconW(NIM_ADD, &nid);
            }
        }
    }

    fn remove_tray(&self) {
        let nid = NOTIFYICONDATAW {
            cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: self.hwnd,
            uID: 1,
            ..Default::default()
        };
        unsafe {
            let _ = Shell_NotifyIconW(NIM_DELETE, &nid);
        }
    }

    /// Save the last N seconds. If the capture changed within that time (a
    /// game opened or closed), the part before the change becomes its own file.
    fn save(&mut self) {
        self.drop_old_buffers();
        let current = self.video.lock().unwrap().seconds_buffered() >= 1.0;
        if !current && self.previous.is_empty() {
            log("save requested with an empty buffer");
            save::play(&self.cfg.error_sound);
            return;
        }
        let job = self.save_job(&self.video, self.buf_mic, &self.buf_name);
        if self.saving.full(&job) {
            return;
        }
        let now = util::now_100ns();
        for p in std::mem::take(&mut self.previous) {
            let mut old = self.save_job(&p.video, p.has_mic, &p.name);
            old.seconds = p.left(now);
            self.saving.submit(old, &p.video, &p.audio, &p.mic);
        }
        if current {
            self.saving.submit(job, &self.video, &self.audio, &self.mic);
        }
    }

    fn save_job(&self, video: &Mutex<VideoRing>, has_mic: bool, name: &str) -> save::SaveJob {
        let (encoder, seconds, fps) = {
            let ring = video.lock().unwrap();
            (ring.encoder, ring.seconds, ring.fps)
        };
        save::SaveJob {
            encoder,
            ffmpeg: self.cfg.ffmpeg.clone(),
            out_dir: self.out_dir.clone(),
            seconds,
            fps,
            audio_kbps: self.cfg.audio_kbps,
            av_offset_ms: self.cfg.av_offset_ms,
            save_sound: self.cfg.save_sound.clone(),
            error_sound: self.cfg.error_sound.clone(),
            audio_gain: self.audio_volume as f32 / 100.0,
            audio_boost: self.cfg.audio_boost,
            mic_gain: has_mic.then_some(self.mic_volume as f32 / 100.0),
            notify: self.hwnd.0 as isize,
            notify_msg: WM_SAVED,
            name: name.into(),
        }
    }

    /// Shows the tray menu and returns the chosen command id (0 = none).
    fn menu(&self) -> u32 {
        unsafe {
            let Ok(m) = CreatePopupMenu() else { return 0 };
            let add = |flags: MENU_ITEM_FLAGS, id: u32, text: &str| {
                let t = wide(text);
                let _ = AppendMenuW(m, flags, id as usize, PCWSTR(t.as_ptr()));
            };
            add(MF_STRING | MF_DEFAULT, ID_SHOW, "Open Clipper");
            add(MF_SEPARATOR, 0, "");
            let count = detect::monitors().len().clamp(1, detect::MONITOR_NAMES.len());
            let mut modes: Vec<(u32, Mode, String)> = (0..count).map(|i| (ID_MONITOR + i as u32, Mode::Monitor(i), Mode::Monitor(i).label())).collect();
            modes.push((ID_GAME, Mode::Game, "Game (auto-detect)".into()));
            modes.push((ID_OFF, Mode::Off, "Off".into()));
            for (id, mode, text) in modes {
                let chk = if self.mode == mode { MF_CHECKED } else { MF_UNCHECKED };
                add(MF_STRING | chk, id, &text);
            }
            add(MF_SEPARATOR, 0, "");
            add(MF_STRING, ID_SAVE, &format!("Save clip now\t{}", self.hotkey_save));
            add(MF_STRING, ID_FOLDER, "Open clips folder");
            add(MF_SEPARATOR, 0, "");
            let (avail, busy) = {
                let s = update::STATE.lock().unwrap();
                (s.available.as_ref().map(|r| r.version.clone()), s.busy.clone())
            };
            if !busy.is_empty() {
                add(MF_STRING | MF_GRAYED, 0, &busy);
            } else if let Some(v) = avail {
                add(MF_STRING, ID_UPDATE, &format!("Update to v{v}"));
            }
            add(MF_STRING, ID_QUIT, "Quit Clipper");
            let mut p = POINT::default();
            let _ = GetCursorPos(&mut p);
            let _ = SetForegroundWindow(self.hwnd);
            let id = TrackPopupMenu(m, TPM_RIGHTBUTTON | TPM_RETURNCMD | TPM_NONOTIFY, p.x, p.y, None, self.hwnd, None);
            let _ = PostMessageW(Some(self.hwnd), WM_NULL, WPARAM(0), LPARAM(0));
            let _ = DestroyMenu(m);
            id.0 as u32
        }
    }
}

/// Windows 11 hides new tray icons under the ^ overflow. Mark ours as
/// promoted so it sits in the visible tray (takes effect on next launch the
/// first time).
fn promote_tray_icon() {
    let Ok(exe) = std::env::current_exe() else { return };
    let exe = exe.to_string_lossy().to_lowercase();
    unsafe {
        let mut root = HKEY::default();
        if RegOpenKeyExW(HKEY_CURRENT_USER, w!("Control Panel\\NotifyIconSettings"), Some(0), KEY_READ, &mut root).is_err() {
            return;
        }
        let mut i = 0u32;
        loop {
            let mut name = [0u16; 64];
            let mut len = name.len() as u32;
            if RegEnumKeyExW(root, i, Some(PWSTR(name.as_mut_ptr())), &mut len, None, None, None, None).is_err() {
                break;
            }
            i += 1;
            let mut key = HKEY::default();
            if RegOpenKeyExW(root, PCWSTR(name.as_ptr()), Some(0), KEY_READ | KEY_SET_VALUE, &mut key).is_err() {
                continue;
            }
            let mut buf = [0u16; 520];
            let mut size = (buf.len() * 2) as u32;
            let got = RegQueryValueExW(key, w!("ExecutablePath"), None, None, Some(buf.as_mut_ptr() as *mut u8), Some(&mut size));
            if got.is_ok() {
                let path = String::from_utf16_lossy(&buf[..(size as usize / 2)]).trim_end_matches('\0').to_lowercase();
                if path == exe {
                    let one = 1u32.to_le_bytes();
                    let _ = RegSetValueExW(key, w!("IsPromoted"), Some(0), REG_DWORD, Some(&one));
                }
            }
            let _ = RegCloseKey(key);
        }
        let _ = RegCloseKey(root);
    }
}

/// Inside a white "G" drawn on the disc? Coordinates relative to the centre,
/// in pixels of a 32 px icon: a ring open at the upper right plus a bar
/// pointing into the middle.
fn in_g(dx: f32, dy: f32) -> bool {
    let (r, w) = (8.0, 3.6); // ring radius and stroke width
    let d = (dx * dx + dy * dy).sqrt();
    let angle = dy.atan2(dx).to_degrees(); // 0 = right, -90 = up (y points down)
    let ring = (d - r).abs() <= w / 2.0 && !(-75.0..-5.0).contains(&angle);
    let bar = dy.abs() <= w / 2.0 && dx >= 0.0 && dx <= r + w / 2.0;
    ring || bar
}

/// GuideBook's icon shape: a flat disc (r = 120/256 of the canvas), with a
/// white G on it in Game mode so it's obvious only the game is heard.
fn make_icon(rgb: (u8, u8, u8), g: bool) -> HICON {
    const S: i32 = 32;
    const SS: i32 = 4; // 4x4 samples per pixel for smooth edges
    let r = 120.0 / 256.0 * S as f32;
    let mut px = vec![0u32; (S * S) as usize];
    for y in 0..S {
        for x in 0..S {
            let (mut disc, mut white) = (0.0f32, 0.0f32);
            for sy in 0..SS {
                for sx in 0..SS {
                    let dx = x as f32 + (sx as f32 + 0.5) / SS as f32 - S as f32 / 2.0;
                    let dy = y as f32 + (sy as f32 + 0.5) / SS as f32 - S as f32 / 2.0;
                    if dx * dx + dy * dy <= r * r {
                        disc += 1.0;
                        if g && in_g(dx, dy) {
                            white += 1.0;
                        }
                    }
                }
            }
            let a = disc / (SS * SS) as f32;
            if a > 0.0 {
                let wf = if disc > 0.0 { white / disc } else { 0.0 };
                let c = |v: u8| ((v as f32 * (1.0 - wf) + 255.0 * wf) * a) as u32; // premultiplied
                px[(y * S + x) as usize] = ((a * 255.0) as u32) << 24 | c(rgb.0) << 16 | c(rgb.1) << 8 | c(rgb.2);
            }
        }
    }
    unsafe {
        let bi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: S,
                biHeight: -S,
                biPlanes: 1,
                biBitCount: 32,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits: *mut std::ffi::c_void = std::ptr::null_mut();
        let color = CreateDIBSection(None, &bi, DIB_RGB_COLORS, &mut bits, None, 0).unwrap_or_default();
        std::ptr::copy_nonoverlapping(px.as_ptr(), bits as *mut u32, px.len());
        let mask = CreateBitmap(S, S, 1, 1, None);
        let info = ICONINFO { fIcon: TRUE, hbmMask: mask, hbmColor: color, ..Default::default() };
        let icon = CreateIconIndirect(&info).unwrap_or_default();
        let _ = DeleteObject(color.into());
        let _ = DeleteObject(mask.into());
        icon
    }
}

/// Windows' folder picker, starting at `start`.
fn pick_folder(owner: HWND, start: &std::path::Path) -> Option<PathBuf> {
    unsafe {
        let dlg: IFileOpenDialog = CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER).ok()?;
        let opts = dlg.GetOptions().ok()?;
        dlg.SetOptions(opts | FOS_PICKFOLDERS | FOS_FORCEFILESYSTEM).ok()?;
        let s = wide(&start.to_string_lossy());
        if let Ok(item) = SHCreateItemFromParsingName::<_, _, IShellItem>(PCWSTR(s.as_ptr()), None) {
            let _ = dlg.SetFolder(&item);
        }
        let t = wide("Save clips to");
        let _ = dlg.SetTitle(PCWSTR(t.as_ptr()));
        dlg.Show(Some(owner)).ok()?;
        let item = dlg.GetResult().ok()?;
        let p = item.GetDisplayName(SIGDN_FILESYSPATH).ok()?;
        let path = p.to_string().ok();
        CoTaskMemFree(Some(p.0 as *const _));
        path.map(PathBuf::from)
    }
}

fn open_path(p: &std::path::Path) {
    let d = wide(&p.to_string_lossy());
    unsafe {
        ShellExecuteW(None, w!("open"), PCWSTR(d.as_ptr()), None, None, SW_SHOWNORMAL);
    }
}

fn run_menu_command(hwnd: HWND, id: u32) {
    match id {
        ID_SHOW => handle_command(hwnd, "show"),
        id if (ID_MONITOR..ID_MONITOR + detect::MONITOR_NAMES.len() as u32).contains(&id) => {
            handle_command(hwnd, &format!("mode {}", detect::MONITOR_NAMES[(id - ID_MONITOR) as usize].0))
        }
        ID_GAME => handle_command(hwnd, "mode game"),
        ID_OFF => handle_command(hwnd, "mode off"),
        ID_SAVE => handle_command(hwnd, "save"),
        ID_FOLDER => handle_command(hwnd, "openfolder"),
        ID_UPDATE => handle_command(hwnd, "update install"),
        ID_QUIT => handle_command(hwnd, "quit"),
        _ => {}
    }
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_TIMER if wp.0 == TIMER_TICK => {
            with_app(|a| a.tick());
            LRESULT(0)
        }
        WM_TIMER if wp.0 == TIMER_UI => {
            with_app(|a| a.push_ui());
            LRESULT(0)
        }
        WM_HOTKEY if wp.0 as i32 == HOTKEY_SAVE => {
            with_app(|a| a.save());
            LRESULT(0)
        }
        WM_HOTKEY if wp.0 as i32 == HOTKEY_WINDOW => {
            handle_command(hwnd, "toggle");
            LRESULT(0)
        }
        WM_TRAY => {
            match (lp.0 & 0xffff) as u32 {
                WM_LBUTTONUP => handle_command(hwnd, "toggle"),
                WM_RBUTTONUP => {
                    let id = with_app(|a| a.menu()).unwrap_or(0);
                    if id != 0 {
                        run_menu_command(hwnd, id);
                    }
                }
                _ => {}
            }
            LRESULT(0)
        }
        WM_UI_CMD => {
            let cmds: Vec<String> = ui::QUEUE.lock().unwrap().drain(..).collect();
            for c in cmds {
                handle_command(hwnd, &c);
            }
            LRESULT(0)
        }
        WM_SAVED => {
            with_app(|a| {
                let notice = save::LAST.lock().unwrap().clone();
                if notice.as_ref().is_some_and(|(_, ok, _)| *ok)
                    && let Some(ui) = &a.ui && ui.visible()
                {
                    ui.flash_saved();
                }
                a.push_ui();
                if let Some((text, ok, _)) = notice
                    && (!ok || a.prefs.get("save_notice").is_some_and(|v| v == "on"))
                {
                    a.notify(if ok { "Clip saved" } else { "Clipper" }, &text);
                }
            });
            LRESULT(0)
        }
        update::WM_UPDATE => {
            with_app(|a| a.update_event(wp.0));
            LRESULT(0)
        }
        WM_COPYDATA => {
            let cds = unsafe { &*(lp.0 as *const COPYDATASTRUCT) };
            let bytes = unsafe { std::slice::from_raw_parts(cds.lpData as *const u8, cds.cbData as usize) };
            let cmd = String::from_utf8_lossy(bytes).to_string();
            log(format!("command: {cmd}"));
            // handled after SendMessage returns, so the sender isn't blocked
            for c in cmd.split('|') {
                ui::QUEUE.lock().unwrap().push_back(c.to_string());
            }
            unsafe {
                let _ = PostMessageW(Some(hwnd), WM_UI_CMD, WPARAM(0), LPARAM(0));
            }
            LRESULT(1)
        }
        // Windows is shutting down or signing out: finish saves, close the log
        WM_ENDSESSION if wp.0 != 0 => {
            // or the next tick would start a new capture
            let _ = unsafe { KillTimer(Some(hwnd), TIMER_TICK) };
            with_app(|a| {
                a.hide_ui();
                a.stop_capture();
                a.saving = save::Queue::new(); // dropping the old one waits for its saves
                a.remove_tray();
            });
            log("--- Clipper exit (Windows is shutting down)");
            LRESULT(0)
        }
        WM_DESTROY => {
            with_app(|a| {
                a.hide_ui();
                a.stop_capture();
                a.remove_tray();
            });
            unsafe { PostQuitMessage(0) };
            LRESULT(0)
        }
        _ => {
            if msg != 0 && msg == TASKBAR_CREATED.load(Ordering::SeqCst) {
                with_app(|a| a.update_tray(true)); // Explorer restarted
                return LRESULT(0);
            }
            unsafe { DefWindowProcW(hwnd, msg, wp, lp) }
        }
    }
}

/// One command, from the command line, the tray menu or the window.
fn handle_command(hwnd: HWND, cmd: &str) {
    let (verb, arg) = cmd.split_once(' ').unwrap_or((cmd, ""));
    let arg = arg.trim();
    let on = matches!(arg, "on" | "1" | "true");
    match verb {
        "mode" => {
            if let Some(m) = Mode::parse(arg) {
                with_app(|a| {
                    a.force_title = None;
                    a.set_mode(m);
                    a.push_ui();
                });
            }
        }
        "window" => {
            with_app(|a| {
                a.force_title = Some(arg.to_string());
                a.set_mode(Mode::Game)
            });
        }
        "audio" if matches!(arg, "game" | "device" | "off" | "on") => {
            with_app(|a| {
                // "on" (the window's speaker toggle) brings back the last sound mode
                let m = if arg == "on" { a.last_audio_on.clone() } else { arg.to_string() };
                if m != "off" {
                    a.last_audio_on = m.clone();
                }
                a.audio_mode = m.clone();
                config::set_value("audio", &m);
                a.restart_audio();
                a.push_ui();
            });
        }
        "device" => {
            with_app(|a| {
                a.audio_device = arg.to_string();
                config::set_value("audio_device", arg);
                if a.audio_mode == "off" {
                    a.audio_mode = "device".into();
                    config::set_value("audio", "device");
                }
                a.restart_audio();
                a.push_ui();
            });
        }
        "mic" => {
            with_app(|a| {
                a.mic_on = on;
                config::set_value("mic", if on { "on" } else { "off" });
                a.start_mic();
                a.push_ui();
            });
        }
        "micdevice" => {
            with_app(|a| {
                a.mic_device = arg.to_string();
                config::set_value("mic_device", arg);
                a.start_mic();
                a.push_ui();
            });
        }
        "volume" => {
            if let Ok(v) = arg.parse::<u32>() {
                with_app(|a| {
                    a.audio_volume = v.min(200);
                    config::set_value("audio_volume", &a.audio_volume.to_string());
                });
            }
        }
        "micvolume" => {
            if let Ok(v) = arg.parse::<u32>() {
                with_app(|a| {
                    a.mic_volume = v.min(200);
                    config::set_value("mic_volume", &a.mic_volume.to_string());
                });
            }
        }
        "profile" => {
            with_app(|a| {
                let Some(key) = a.game_key().map(str::to_owned) else { return };
                if on {
                    let profile = a.profile();
                    profile.persist(&key);
                    a.profiles.insert(key, profile);
                    a.push_ui();
                } else if arg == "off" {
                    config::set_value(&format!("profile.{key}"), "off");
                    let previous = a.profile();
                    a.profiles.remove(&key);
                    if previous != a.profile() { a.restart_video(); } else { a.push_ui(); }
                }
            });
        }
        "encoder" => {
            let Some(enc) = encoder::Encoder::parse(arg) else { return };
            with_app(|a| {
                if a.testing.is_some() || a.encoder == enc { return; }
                a.testing = Some(enc);
                let (exe, qp, owner) = (a.cfg.ffmpeg.clone(), a.cfg.qp, hwnd.0 as isize);
                a.push_ui();
                std::thread::spawn(move || {
                    let result = match enc.check(&exe, qp) {
                        Ok(()) => "ok",
                        Err(e) => { log(format!("{} test failed: {e}", enc.key())); "failed" }
                    };
                    ui::send(HWND(owner as *mut _), format!("encoder_result {result}"));
                });
            });
        }
        "encoder_result" => {
            with_app(|a| {
                let Some(enc) = a.testing.take() else { return };
                if arg == "ok" {
                    a.previous_encoder.get_or_insert(a.encoder);
                    a.encoder = enc;
                    config::set_value("encoder", enc.key());
                    a.restart_video();
                } else {
                    a.notify("Encoder unavailable", &format!("{} failed its test. Keeping {}.", enc.label(), a.encoder.label()));
                    a.push_ui();
                }
            });
        }
        "encoder_found" => {
            with_app(|a| a.encoder_found(arg));
        }
        "height" | "fps" | "seconds" => {
            if let Ok(v) = arg.parse::<u32>() {
                with_app(|a| {
                    let mut p = a.profile();
                    let value = match verb {
                        "height" => { p.height = v.clamp(240, 4320); p.height }
                        "fps" => { p.fps = v.clamp(10, 360); p.fps }
                        _ => { p.seconds = v.clamp(5, config::MAX_SECONDS); p.seconds }
                    };
                    if p == a.profile() { return; }
                    if let Some(key) = a.game_key().filter(|k| a.profiles.contains_key(*k)).map(str::to_owned) {
                        p.persist(&key);
                        a.profiles.insert(key, p);
                    } else {
                        a.res_height = p.height;
                        a.fps = p.fps;
                        a.seconds = p.seconds;
                        config::set_value(verb, &value.to_string());
                    }
                    a.restart_video();
                });
            }
        }
        "out" if !arg.is_empty() => {
            with_app(|a| {
                a.out_dir = PathBuf::from(arg);
                config::set_value("output_dir", arg);
                a.push_ui();
            });
        }
        "browse" => {
            // the dialog runs its own message loop, so keep the app unborrowed
            let Some((owner, start)) = with_app(|a| (a.ui.as_ref().map(|u| u.hwnd).unwrap_or(a.hwnd), a.out_dir.clone())) else {
                return;
            };
            if let Some(p) = pick_folder(owner, &start) {
                handle_command(hwnd, &format!("out {}", p.display()));
            }
        }
        "openfolder" => {
            if let Some(d) = with_app(|a| a.out_dir.clone()) {
                let _ = std::fs::create_dir_all(&d);
                open_path(&d);
            }
        }
        "showlast" => {
            let last = save::LAST.lock().unwrap().as_ref().map(|(_, ok, p)| (*ok, p.clone()));
            if let Some((true, p)) = last {
                let _ = std::process::Command::new("explorer.exe").arg(format!("/select,{}", p.display())).spawn();
            }
        }
        "pin" => {
            with_app(|a| {
                a.pinned = on;
                config::set_value("pinned", if on { "on" } else { "off" });
                if let Some(ui) = &a.ui {
                    ui.set_pinned(on);
                }
                a.push_ui();
            });
        }
        "show" => {
            with_app(|a| a.show_ui());
        }
        "hide" => {
            with_app(|a| a.hide_ui());
        }
        "toggle" => {
            with_app(|a| if a.ui_visible() { a.hide_ui() } else { a.show_ui() });
        }
        "ready" => {
            with_app(|a| a.push_ui());
        }
        "pref" => {
            // "pref view compact" / "pref view full"
            let (k, v) = arg.split_once(' ').unwrap_or((arg, ""));
            if config::PREF_KEYS.contains(&k) && !v.is_empty() {
                with_app(|a| {
                    a.prefs.insert(k.to_string(), v.to_string());
                    config::set_value(&format!("ui_{k}"), v);
                    a.push_ui();
                });
            }
        }
        "auto" => {
            with_app(|a| {
                a.auto_game = on;
                config::set_value("auto_game", if on { "on" } else { "off" });
                // turned off while auto-switched: back to the monitor now
                if !on && let Some(back) = a.auto_from {
                    a.set_mode(back);
                }
                a.push_ui();
            });
        }
        "startup" => {
            with_app(|a| {
                set_startup(on, &a.startup_mode);
                a.push_ui();
            });
        }
        "startupmode" if Mode::parse(arg).is_some() => {
            with_app(|a| {
                a.startup_mode = arg.to_string();
                config::set_value("startup_mode", arg);
                if startup_enabled() {
                    set_startup(true, arg); // rewrite the entry with the new mode
                }
                a.push_ui();
            });
        }
        "hotkey" => {
            // "hotkey save Ctrl+F9" / "hotkey window off"
            let (which, combo) = arg.split_once(' ').unwrap_or((arg, ""));
            let combo = combo.trim();
            let text = if combo.eq_ignore_ascii_case("off") {
                Some("off".to_string())
            } else {
                hotkey::parse(combo).and_then(|(m, vk)| hotkey::format(m, vk))
            };
            if let Some(text) = text
                && matches!(which, "save" | "window")
            {
                with_app(|a| {
                    if which == "save" { a.hotkey_save = text.clone() } else { a.hotkey_window = text.clone() }
                    config::set_value(&format!("hotkey_{which}"), &text);
                    a.register_hotkeys();
                    a.push_ui();
                });
            }
        }
        "bind" => {
            with_app(|a| {
                a.show_ui();
                if let Some(ui) = &a.ui {
                    ui.bind(arg);
                }
            });
        }
        "hotkeys" => {
            // the window is waiting for a new combo: let the current ones through
            with_app(|a| if arg == "pause" { a.unregister_hotkeys() } else { a.register_hotkeys() });
        }
        "trim" if !arg.is_empty() => {
            // open the window with this clip in the trimmer
            with_app(|a| {
                a.show_ui();
                if let Some(ui) = &a.ui {
                    ui.trim_file(PathBuf::from(arg));
                }
            });
        }
        "save" => {
            with_app(|a| a.save());
        }
        "update" => {
            // "update check" / "update install" / "update on|off" (automatic checks)
            match arg {
                "check" => update::check(hwnd.0 as isize, true),
                "install" => update::install(hwnd.0 as isize),
                _ => {
                    with_app(|a| a.update_check = on);
                    config::set_value("update_check", if on { "on" } else { "off" });
                }
            }
            with_app(|a| a.push_ui());
        }
        "quit" => {
            // close the window first: Windows destroys owned windows before
            // our WM_DESTROY, which would lose the window position
            with_app(|a| a.hide_ui());
            unsafe {
                let _ = DestroyWindow(hwnd);
            }
        }
        _ => {}
    }
}

fn send_to_running(existing: HWND, cmd: &str) {
    let cds = COPYDATASTRUCT {
        dwData: 0,
        cbData: cmd.len() as u32,
        lpData: cmd.as_ptr() as *mut _,
    };
    unsafe {
        SendMessageW(existing, WM_COPYDATA, Some(WPARAM(0)), Some(LPARAM(&cds as *const _ as isize)));
    }
}

fn main() {
    std::panic::set_hook(Box::new(|info| log(format!("PANIC: {info}"))));
    // command line -> one command string, e.g. "mode game|show"
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut cmds: Vec<String> = Vec::new();
    let mut i = 0;
    while i < args.len() {
        let next = args.get(i + 1).cloned().unwrap_or_default();
        let (verb, takes) = match args[i].as_str() {
            "--mode" => ("mode", true),
            "--window" => ("window", true),
            "--audio" => ("audio", true),
            "--device" => ("device", true),
            "--mic" => ("mic", true),
            "--mic-device" => ("micdevice", true),
            "--height" => ("height", true),
            "--fps" => ("fps", true),
            "--trim" => ("trim", true),
            "--bind" => ("bind", true),
            "--hotkey" => ("hotkey", true),
            "--show" => ("show", false),
            "--toggle" => ("toggle", false),
            "--save" => ("save", false),
            "--quit" => ("quit", false),
            "--update" => ("update", true),
            _ => ("", false),
        };
        if !verb.is_empty() {
            cmds.push(if takes { format!("{verb} {next}") } else { verb.into() });
        }
        i += if takes { 2 } else { 1 };
    }
    let cmd = cmds.join("|");

    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        if let Ok(existing) = FindWindowW(class(), None) {
            if !cmd.is_empty() {
                send_to_running(existing, &cmd);
            }
            return;
        }
        if cmds.iter().any(|c| c == "quit" || c == "save") {
            return; // nothing running to quit / save from
        }

        // the UI thread lists devices and hosts WebView2: single-threaded COM
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let cfg = Arc::new(Config::load());
        log(format!("--- Clipper v{} start, ffmpeg = {}", update::current(), cfg.ffmpeg.display()));
        update::cleanup();
        log(format!(
            "audio = {} on '{}', mic = {} on '{}' (Windows defaults: '{}', '{}')",
            cfg.audio,
            cfg.audio_device,
            cfg.mic,
            cfg.mic_device,
            audio::default_device_name(),
            audio::default_mic_name()
        ));
        let hinst: HINSTANCE = GetModuleHandleW(None).unwrap_or_default().into();
        let wc = WNDCLASSW { lpfnWndProc: Some(wndproc), hInstance: hinst, lpszClassName: class(), ..Default::default() };
        RegisterClassW(&wc);
        let hwnd = CreateWindowExW(
            WINDOW_EX_STYLE(0), class(), w!("Clipper - Off"), WS_OVERLAPPED,
            0, 0, 0, 0, None, None, Some(hinst), None,
        )
        .expect("window");

        let app = App {
            cfg: cfg.clone(),
            hwnd,
            mode: Mode::Off,
            video: Arc::new(Mutex::new(VideoRing::new(cfg.fps, cfg.seconds, cfg.video_mib))),
            fps: cfg.fps,
            cur_fps: cfg.fps,
            encoder: cfg.encoder,
            testing: None,
            previous_encoder: None,
            profiles: cfg.profiles.clone(),
            res_height: cfg.height,
            src: (0, 0, 0),
            audio: Arc::new(Mutex::new(AudioRing::new(cfg.seconds))),
            mic: Arc::new(Mutex::new(AudioRing::new(cfg.seconds))),
            pipe: None,
            acap: None,
            mcap: None,
            target: None,
            source_name: String::new(),
            buf_name: "Clip".into(),
            buf_mic: false,
            previous: Vec::new(),
            fails: 0,
            no_ffmpeg: false,
            force_title: None,
            saving: save::Queue::new(),
            ticks: 0,
            retry_at: 0,
            icon_on: make_icon(RED, false),
            icon_off: make_icon(GREY, false),
            icon_game_on: make_icon(RED, true),
            icon_game_off: make_icon(GREY, true),
            audio_mode: cfg.audio.clone(),
            last_audio_on: if cfg.audio == "off" { "game".into() } else { cfg.audio.clone() },
            audio_device: cfg.audio_device.clone(),
            audio_volume: cfg.audio_volume,
            mic_on: cfg.mic,
            mic_device: cfg.mic_device.clone(),
            mic_volume: cfg.mic_volume,
            seconds: cfg.seconds,
            out_dir: cfg.output_dir.clone(),
            pinned: cfg.pinned,
            window_pos: cfg.window_pos,
            ui: None,
            devices: Vec::new(),
            mics: Vec::new(),
            prefs: cfg.prefs.clone(),
            startup_mode: cfg.startup_mode.clone(),
            auto_game: cfg.auto_game,
            auto_from: None,
            auto_idle: 0,
            hotkey_save: cfg.hotkey_save.clone(),
            hotkey_window: cfg.hotkey_window.clone(),
            hotkey_error: String::new(),
            update_check: cfg.update_check,
            update_told: String::new(),
        };
        TASKBAR_CREATED.store(RegisterWindowMessageW(w!("TaskbarCreated")), Ordering::SeqCst);
        APP.with(|a| *a.borrow_mut() = Some(app));
        with_app(|a| {
            a.update_tray(true);
            a.register_hotkeys();
        });
        SetTimer(Some(hwnd), TIMER_TICK, 1000, None);
        // a plain launch (double-click) records in the "Start in" mode
        // instead of sitting in Off
        if !cmds.iter().any(|c| c.starts_with("mode ") || c.starts_with("window ")) {
            let m = if Mode::parse(&cfg.startup_mode).is_some() { cfg.startup_mode.clone() } else { "main".into() };
            log(format!("no --mode given: starting in '{m}'"));
            handle_command(hwnd, &format!("mode {m}"));
        }
        for c in &cmds {
            handle_command(hwnd, c);
        }

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        APP.with(|a| *a.borrow_mut() = None);
        log("--- Clipper exit");
        update::restart_if_asked();
    }
}
