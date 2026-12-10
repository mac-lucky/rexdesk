//! `rexdesk connect <host>`: one GameStream session in this pane.
//!
//! Threads: `LiStartConnection` runs on its own thread (it blocks through RTSP
//! and the control handshake); a video thread pulls decode units
//! (CAPABILITY_PULL_RENDERER), decodes them with VideoToolbox and leaves the
//! newest frame in a slot; the main thread reads the pane's input, sends it to
//! the host and shows the newest frame when the terminal is ready for one.
//! moonlight-common-c keeps one session per process in globals, so the
//! callbacks talk to the rest through the statics below.

use super::ffi::*;
use super::host::{self, ServerInfo};
use super::http::{Host, hex};
use super::identity::Identity;
use super::pair::random;
use super::xml;
use crate::Result;
use crate::clipboard::{Clip, MAX_TEXT};
use crate::config::{Config, HostConfig, pinned_path};
use crate::keys;
use crate::screen::{Screen, Wake};
use crate::term::events::{self, Event, KeyKind};
use crate::term::input::Token;
use crate::video::annexb::{self, Codec};
use crate::video::vt::{Decoder, Frame};
use openssl::x509::X509;
use std::collections::BTreeSet;
use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::io::Write;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Kitty keyboard flags 1|2|8|16 (disambiguate, event types, every key as an
/// escape, associated text), any-motion pixel mouse, focus, bracketed paste.
pub(crate) const MODES_ON: &str = "\x1b[>27u\x1b[?1000h\x1b[?1002h\x1b[?1003h\x1b[?1006h\x1b[?1016h\x1b[?1004h\x1b[?2004h";
pub(crate) const MODES_OFF: &str = "\x1b[<u\x1b[?2004l\x1b[?1004l\x1b[?1016l\x1b[?1006l\x1b[?1003l\x1b[?1002l\x1b[?1000l";
/// A stream above this many pixels costs more than the pane shows (bench:
/// about 2 Mpx keeps 60 fps comfortably).
pub(crate) const MAX_PIXELS: usize = 2_100_000;

static VIDEO_FORMAT: AtomicI32 = AtomicI32::new(0);
static STARTED: AtomicBool = AtomicBool::new(false);
/// LiStartConnection's return code, i32::MIN while it runs.
static START_RC: AtomicI32 = AtomicI32::new(i32::MIN);
static TERMINATED: AtomicI32 = AtomicI32::new(i32::MIN);
static POOR: AtomicBool = AtomicBool::new(false);
static FRAMES_DECODED: AtomicU64 = AtomicU64::new(0);
static FAILURE: Mutex<Option<String>> = Mutex::new(None);
static LOG: Mutex<Option<std::fs::File>> = Mutex::new(None);

pub(crate) fn log(line: &str) {
    if let Some(f) = LOG.lock().unwrap().as_mut() {
        let _ = writeln!(f, "{} {}", crate::unix_now(), line.trim_end());
    }
}

/// Called by csrc/shim.c with moonlight-common-c's formatted log lines.
#[unsafe(no_mangle)]
pub extern "C" fn rexdesk_log(line: *const c_char) {
    if !line.is_null() {
        log(&unsafe { CStr::from_ptr(line) }.to_string_lossy());
    }
}

extern "C" fn on_setup(format: c_int, w: c_int, h: c_int, rate: c_int, _: *mut c_void, _: c_int) -> c_int {
    VIDEO_FORMAT.store(format, Ordering::SeqCst);
    log(&format!("video setup: format 0x{format:x} {w}x{h}@{rate}"));
    0
}

/// The pull-renderer calls are legal only between the renderer's start and
/// cleanup callbacks (the decode-unit queue exists only then), so the video
/// thread starts in `start` and is joined in `cleanup`, as moonlight-qt does.
static VIDEO_SHARED: Mutex<Option<Arc<Mutex<Video>>>> = Mutex::new(None);
static VIDEO_THREAD: Mutex<Option<std::thread::JoinHandle<()>>> = Mutex::new(None);

extern "C" fn on_video_start() {
    let Some(shared) = VIDEO_SHARED.lock().unwrap().clone() else { return };
    *VIDEO_THREAD.lock().unwrap() = Some(std::thread::spawn(move || video_thread(shared)));
}

extern "C" fn on_video_cleanup() {
    unsafe { LiWakeWaitForVideoFrame() };
    if let Some(t) = VIDEO_THREAD.lock().unwrap().take() {
        let _ = t.join();
    }
}

/// SIGHUP (the pane closed, which is how Shift+Cmd+J ends a session), SIGTERM
/// and SIGINT end the main loop, so held keys are released on the host and the
/// stream is stopped instead of the process just dying.
pub(crate) static SIGNALLED: AtomicBool = AtomicBool::new(false);

extern "C" fn on_signal(_: c_int) {
    SIGNALLED.store(true, Ordering::SeqCst);
}

pub(crate) fn catch_signals() {
    for sig in [libc::SIGHUP, libc::SIGTERM, libc::SIGINT] {
        unsafe { libc::signal(sig, on_signal as *const () as libc::sighandler_t) };
    }
}

extern "C" fn on_stage_failed(stage: c_int, err: c_int) {
    let name = unsafe { CStr::from_ptr(LiGetStageName(stage)) }.to_string_lossy().into_owned();
    *FAILURE.lock().unwrap() = Some(format!("{name} failed (error {err})"));
}

extern "C" fn on_started() {
    STARTED.store(true, Ordering::SeqCst);
}

extern "C" fn on_terminated(err: c_int) {
    TERMINATED.store(err, Ordering::SeqCst);
}

extern "C" fn on_status(status: c_int) {
    POOR.store(status != 0, Ordering::SeqCst);
}

pub struct ConnectOptions {
    pub mode: Option<(usize, usize)>,
    pub fps: Option<u32>,
    /// End another app running on the host instead of refusing.
    pub take_over: bool,
}

impl ConnectOptions {
    pub fn parse(args: &[String]) -> Result<(String, ConnectOptions)> {
        let mut name = None;
        let mut o = ConnectOptions { mode: None, fps: None, take_over: false };
        let mut it = args.iter();
        while let Some(a) = it.next() {
            match a.as_str() {
                "--mode" => {
                    let v = it.next().ok_or("--mode needs WxH")?;
                    let size = v.split_once('x').and_then(|(w, h)| Some((w.parse().ok()?, h.parse().ok()?)));
                    o.mode = Some(size.ok_or("--mode is WxH, such as 1920x1080")?);
                }
                "--fps" => o.fps = Some(it.next().and_then(|v| v.parse().ok()).ok_or("--fps needs a number")?),
                "--take-over" => o.take_over = true,
                n if !n.starts_with("--") && name.is_none() => name = Some(n.to_string()),
                _ => return Err(format!("unknown option {a}").into()),
            }
        }
        Ok((name.unwrap_or_default(), o))
    }
}

/// The stream size for a pane: its pixels, even, scaled down to MAX_PIXELS.
pub fn stream_mode(pane_w: usize, pane_h: usize) -> (usize, usize) {
    let (w, h) = (pane_w.max(640) as f64, pane_h.max(360) as f64);
    let scale = (MAX_PIXELS as f64 / (w * h)).sqrt().min(1.0);
    let even = |v: f64| (v as usize) & !1;
    (even(w * scale), even(h * scale))
}

pub(crate) fn open_log() {
    if let Ok(dir) = crate::cache_dir() {
        *LOG.lock().unwrap() = std::fs::OpenOptions::new().create(true).append(true).open(dir.join("connect.log")).ok();
    }
}

struct Prepared {
    host: Host,
    id: Identity,
    pinned: X509,
    info: ServerInfo,
    app_id: u32,
}

fn prepare(name: &str, cfg: &Config, hc: &HostConfig) -> Result<Prepared> {
    let id = Identity::load()?;
    let pem = std::fs::read(pinned_path(name)?).map_err(|_| format!("{name} is not paired yet: run `rexdesk pair {name}`"))?;
    let pinned = X509::from_pem(&pem)?;
    let mut host = Host { address: hc.address.clone(), https_port: 47984, unique_id: cfg.unique_id.clone() };
    let plain =
        host.get("serverinfo", "", Some(Duration::from_secs(5))).map_err(|e| format!("{name} ({}) does not answer: {e}", hc.address))?;
    host.https_port = host::parse_serverinfo(&plain).https_port;
    let info = host::parse_serverinfo(&host.get_tls(&id, &pinned, "serverinfo", "", Some(Duration::from_secs(5)))?);
    if let Some(m) = host::missing_permissions(info.permission) {
        return Err(m.into());
    }
    let apps = host.get_tls(&id, &pinned, "applist", "", Some(Duration::from_secs(5)))?;
    let app_id = host::find_app(&apps, &hc.app)
        .ok_or_else(|| format!("{name} has no app {:?} (it has: {})", hc.app, host::app_titles(&apps).join(", ")))?;
    Ok(Prepared { host, id, pinned, info, app_id })
}

/// The mode rexdesk last launched `host` at: a resume keeps the virtual
/// display the launch made, so a different pane size needs a fresh launch.
fn mode_file(host: &str) -> Option<std::path::PathBuf> {
    crate::cache_dir().ok().map(|d| d.join(format!("{host}.mode")))
}

/// Starts (or resumes) the app; returns the RTSP session URL.
#[allow(clippy::too_many_arguments)]
fn launch(
    name: &str,
    p: &Prepared,
    hc: &HostConfig,
    w: usize,
    h: usize,
    fps: u32,
    key: &[u8; 16],
    key_id: u32,
    take_over: bool,
) -> Result<String> {
    let mode = format!("{w}x{h}x{fps}");
    let cancel = || p.host.get_tls(&p.id, &p.pinned, "cancel", "", Some(Duration::from_secs(30))).map(|_| ());
    let verb = if p.info.current_game == 0 {
        "launch"
    } else if p.info.current_game == p.app_id {
        let last = mode_file(name).and_then(|f| std::fs::read_to_string(f).ok());
        if hc.virtual_display && last.as_deref().is_some_and(|m| m.trim() != mode) {
            // Our own Desktop session at another size: start it again at this one.
            cancel()?;
            "launch"
        } else {
            "resume"
        }
    } else if take_over {
        cancel()?;
        "launch"
    } else {
        // Another app runs, maybe a game someone is playing: /cancel would end it.
        return Err(format!("{name} is running another app (someone playing?); `rexdesk connect {name} --take-over` ends it").into());
    };
    let corever = unsafe { CStr::from_ptr(LiGetLaunchUrlQueryParameters()) }.to_string_lossy().into_owned();
    let vd = if hc.virtual_display { "&virtualDisplay=1&scaleFactor=100" } else { "" };
    let args = format!(
        "&appid={}&mode={w}x{h}x{fps}&additionalStates=1&sops=1&rikey={}&rikeyid={key_id}&localAudioPlayMode=0\
&surroundAudioInfo=196610&remoteControllersBitmap=0&gcmap=0{vd}{corever}",
        p.app_id,
        hex(key)
    );
    let r = p.host.get_tls(&p.id, &p.pinned, verb, &args, Some(Duration::from_secs(120)))?;
    let ok_tag = if verb == "resume" { "resume" } else { "gamesession" };
    if xml::tag(&r, ok_tag).as_deref() == Some("0") {
        return Err(format!("the host refused to {verb} the app").into());
    }
    log(&format!("{verb} {mode} -> ok"));
    if verb == "launch"
        && let Some(f) = mode_file(name)
    {
        let _ = std::fs::write(f, &mode);
    }
    xml::tag(&r, "sessionUrl0").ok_or_else(|| "the host sent no session URL".into())
}

struct StartArgs {
    address: String,
    app_version: String,
    gfe_version: Option<String>,
    url: String,
    codec_support: i32,
    width: usize,
    height: usize,
    fps: u32,
    bitrate: u32,
    key: [u8; 16],
    iv: [u8; 16],
}

/// Runs LiStartConnection; its C strings are leaked on purpose (one session
/// per process, and the library may hold them until it stops).
fn start(a: StartArgs) -> c_int {
    let leak = |s: String| CString::new(s).map(|c| c.into_raw() as *const c_char).unwrap_or(std::ptr::null());
    unsafe {
        let mut srv: SERVER_INFORMATION = std::mem::zeroed();
        LiInitializeServerInformation(&mut srv);
        srv.address = leak(a.address);
        srv.serverInfoAppVersion = leak(a.app_version);
        srv.serverInfoGfeVersion = a.gfe_version.map(leak).unwrap_or(std::ptr::null());
        srv.rtspSessionUrl = leak(a.url);
        srv.serverCodecModeSupport = a.codec_support;

        let mut cfg: STREAM_CONFIGURATION = std::mem::zeroed();
        LiInitializeStreamConfiguration(&mut cfg);
        cfg.width = a.width as c_int;
        cfg.height = a.height as c_int;
        cfg.fps = a.fps as c_int;
        cfg.bitrate = a.bitrate as c_int;
        // AUTO caps this to 1024 for anything outside RFC1918 (a tailnet address too).
        cfg.packetSize = 1392;
        cfg.streamingRemotely = STREAM_CFG_AUTO;
        cfg.audioConfiguration = AUDIO_CONFIGURATION_STEREO;
        cfg.supportedVideoFormats = VIDEO_FORMAT_H264 | VIDEO_FORMAT_H265;
        cfg.clientRefreshRateX100 = (a.fps * 100) as c_int;
        cfg.colorSpace = COLORSPACE_REC_709;
        cfg.colorRange = COLOR_RANGE_LIMITED;
        cfg.encryptionFlags = ENCFLG_ALL;
        cfg.remoteInputAesKey = a.key.map(|b| b as c_char);
        cfg.remoteInputAesIv = a.iv.map(|b| b as c_char);

        let mut dr: DECODER_RENDERER_CALLBACKS = std::mem::zeroed();
        LiInitializeVideoCallbacks(&mut dr);
        dr.setup = Some(on_setup);
        dr.start = Some(on_video_start);
        dr.cleanup = Some(on_video_cleanup);
        dr.capabilities = CAPABILITY_PULL_RENDERER;

        let mut cl: CONNECTION_LISTENER_CALLBACKS = std::mem::zeroed();
        LiInitializeConnectionCallbacks(&mut cl);
        cl.stageFailed = Some(on_stage_failed);
        cl.connectionStarted = Some(on_started);
        cl.connectionTerminated = Some(on_terminated);
        cl.logMessage = Some(rexdesk_log_shim);
        cl.connectionStatusUpdate = Some(on_status);

        // NULL audio callbacks: the library drops audio (no sound yet).
        LiStartConnection(&mut srv, &mut cfg, &mut cl, &mut dr, std::ptr::null_mut(), std::ptr::null_mut(), 0, std::ptr::null_mut(), 0)
    }
}

/// Shared between the video thread and the main loop.
#[derive(Default)]
struct Video {
    newest: Option<Frame>,
    /// Decoder output size the main loop wants, applied at the next IDR.
    want_size: Option<Option<(usize, usize)>>,
    stream_size: Option<(usize, usize)>,
    overwritten: u64,
    /// Wakes the main loop when a frame is in the slot.
    wake: Option<Sender<Wake>>,
}

fn video_thread(shared: Arc<Mutex<Video>>) {
    let mut dec: Option<Decoder> = None;
    let mut decodable = false;
    let wake = shared.lock().unwrap().wake.clone();
    loop {
        let mut handle: VIDEO_FRAME_HANDLE = std::ptr::null_mut();
        let mut du: *mut DECODE_UNIT = std::ptr::null_mut();
        if !unsafe { LiWaitForNextVideoFrame(&mut handle, &mut du) } {
            // false comes only from the queue's shutdown (the stream stopping) or
            // the wake in cleanup; both are the end, and a shut-down queue keeps
            // returning false at once, so waiting again would spin.
            return;
        }
        let unit = unsafe { &*du };
        let idr = unit.frameType == FRAME_TYPE_IDR;
        let status = if !decodable && !idr {
            DR_NEED_IDR
        } else {
            let mut data = Vec::with_capacity(unit.fullLength.max(0) as usize);
            let mut e = unit.bufferList;
            while !e.is_null() {
                let entry = unsafe { &*e };
                data.extend_from_slice(unsafe { std::slice::from_raw_parts(entry.data as *const u8, entry.length.max(0) as usize) });
                e = entry.next;
            }
            let codec = if VIDEO_FORMAT.load(Ordering::SeqCst) & VIDEO_FORMAT_MASK_H265 != 0 { Codec::Hevc } else { Codec::H264 };
            let d = dec.get_or_insert_with(|| Decoder::new(codec));
            if idr && let Some(size) = shared.lock().unwrap().want_size.take() {
                d.set_output_size(size);
            }
            let nals = annexb::split(&data);
            match d.decode(&nals) {
                Ok(Some(frame)) => {
                    decodable = true;
                    FRAMES_DECODED.fetch_add(1, Ordering::Relaxed);
                    {
                        let mut v = shared.lock().unwrap();
                        v.stream_size = d.stream_size();
                        if v.newest.replace(frame).is_some() {
                            v.overwritten += 1;
                        }
                    }
                    if let Some(w) = &wake {
                        let _ = w.send(Wake::Frame);
                    }
                    DR_OK
                }
                Ok(None) => DR_OK,
                Err(e) => {
                    log(&format!("decode error: {e}"));
                    decodable = false;
                    DR_NEED_IDR
                }
            }
        };
        unsafe { LiCompleteVideoFrame(handle, status) };
    }
}

/// Keys and buttons held on the host, released when focus leaves the pane or
/// the session ends, so nothing stays pressed over there.
#[derive(Default)]
struct Held {
    keys: BTreeSet<i16>,
    buttons: BTreeSet<c_int>,
    /// Keys pressed while Cmd was down: macOS may never report their release,
    /// so they are let go with Cmd.
    with_cmd: BTreeSet<i16>,
    /// This Mac's clipboard as last seen (its change count): Cmd+V types it
    /// there only when something was copied here since.
    clipboard: Option<isize>,
}

impl Held {
    fn release_keys(&mut self) {
        self.with_cmd.clear();
        for vk in std::mem::take(&mut self.keys) {
            unsafe { LiSendKeyboardEvent(vk, KEY_ACTION_UP, 0) };
        }
    }

    fn release_all(&mut self) {
        self.release_keys();
        for b in std::mem::take(&mut self.buttons) {
            unsafe { LiSendMouseButtonEvent(BUTTON_ACTION_RELEASE, b) };
        }
    }
}

/// Types `text` on the host as Unicode, after letting go of every key held
/// there: with Alt or Ctrl down the host would take it as shortcuts.
fn type_text(held: &mut Held, text: &str) {
    if needs_menu_mask(&held.keys) {
        // An unassigned key between Alt down and up stops Windows from opening
        // the menu bar (or, with Shift, switching the input language).
        unsafe {
            LiSendKeyboardEvent(0xE8, KEY_ACTION_DOWN, 0);
            LiSendKeyboardEvent(0xE8, KEY_ACTION_UP, 0);
        }
    }
    held.release_keys();
    unsafe { LiSendUtf8TextEvent(text.as_ptr().cast(), text.len() as u32) };
}

/// Cmd+V's text when something was copied on this Mac since the last Cmd+V
/// (or the session start), with CRLF as LF; None leaves Cmd+V the host's own
/// paste. A concealed copy (a password) is not read: Edit > Paste types it.
fn copied_since(held: &mut Held, clip: Option<Clip>) -> Option<String> {
    let clip = clip?;
    if held.clipboard == Some(clip.count) {
        return None;
    }
    held.clipboard = Some(clip.count);
    if clip.concealed {
        log("concealed clipboard not typed (Edit > Paste types it)");
        return None;
    }
    let text = clip.text?;
    if text.len() > MAX_TEXT {
        log(&format!("clipboard not typed: over {} KiB (Cmd+V stays the host's paste)", MAX_TEXT >> 10));
        return None;
    }
    Some(String::from_utf8_lossy(&text).replace("\r\n", "\n").replace('\r', "\n"))
}

/// Whether letting go of `keys` would be a bare Alt tap on the host.
fn needs_menu_mask(keys: &BTreeSet<i16>) -> bool {
    keys.contains(&0xA4) || keys.contains(&0xA5)
}

fn is_extended(vk: u16) -> bool {
    matches!(vk, 0x21..=0x28 | 0x2C | 0x2D | 0x2E | 0x5B | 0x5C | 0x5D | 0x6F | 0xA3 | 0xA5)
}

/// What the main loop should do after an input event.
enum Flow {
    Go,
    Quit,
}

fn send_input(tok: &Token, screen: &Screen, stream: Option<(usize, usize)>, hc: &HostConfig, held: &mut Held) -> Flow {
    if let Token::Paste(bytes) = tok {
        // Edit > Paste (bracketed paste) brings the Mac clipboard here: type it on the host, with
        // CRLF as LF (as moonlight-qt does).
        if bytes.len() > MAX_TEXT {
            log(&format!("paste not typed: over {} KiB", MAX_TEXT >> 10));
            return Flow::Go;
        }
        let text = String::from_utf8_lossy(bytes).replace("\r\n", "\n").replace('\r', "\n");
        type_text(held, &text);
        return Flow::Go;
    }
    match events::decode(tok) {
        Event::Key { name, mods, kind, text } => {
            let chord = mods.contains(&"ctrl") && mods.contains(&"alt") && mods.contains(&"shift");
            if chord && kind == KeyKind::Press && name == "q" {
                return Flow::Quit;
            }
            if kind == KeyKind::Repeat {
                // The host repeats held keys itself.
                return Flow::Go;
            }
            if kind == KeyKind::Press
                && let Some(t) = keys::text_instead_of_key(&mods, text.as_deref())
            {
                type_text(held, &t);
                return Flow::Go;
            }
            // Cmd+V types what was copied here since the last one; otherwise it
            // goes on as the host's paste (Ctrl+V).
            if kind == KeyKind::Press
                && name == "v"
                && mods.contains(&"super")
                && let Some(t) = copied_since(held, crate::clipboard::read())
            {
                type_text(held, &t);
                return Flow::Go;
            }
            let cmd_down = mods.contains(&"super");
            let releasing_cmd = kind == KeyKind::Release && matches!(name.as_str(), "left_super" | "right_super");
            let kp_enter = name == "kp_enter";
            let cmd_is_ctrl = hc.cmd == "ctrl";
            let name = match (cmd_is_ctrl, name.as_str()) {
                (true, "left_super") => "left_ctrl".to_string(),
                (true, "right_super") => "right_ctrl".to_string(),
                _ => name,
            };
            let mods: Vec<&str> = mods.iter().map(|m| if cmd_is_ctrl && *m == "super" { "ctrl" } else { m }).collect();
            let Some(vk) = keys::windows_vk(&name) else { return Flow::Go };
            let mut flags = keys::modifier_flags(&mods) as c_char;
            if is_extended(vk) || kp_enter {
                flags |= MODIFIER_EXTENDED;
            }
            let is_modifier = matches!(vk, 0xA0..=0xA5 | 0x5B | 0x5C);
            let vk = vk as i16;
            if kind == KeyKind::Press {
                held.keys.insert(vk);
                if cmd_down && !is_modifier {
                    held.with_cmd.insert(vk);
                }
                unsafe { LiSendKeyboardEvent(vk, KEY_ACTION_DOWN, flags) };
            } else {
                held.keys.remove(&vk);
                held.with_cmd.remove(&vk);
                unsafe { LiSendKeyboardEvent(vk, KEY_ACTION_UP, flags) };
            }
            if releasing_cmd {
                for k in std::mem::take(&mut held.with_cmd) {
                    if held.keys.remove(&k) {
                        unsafe { LiSendKeyboardEvent(k, KEY_ACTION_UP, 0) };
                    }
                }
            }
        }
        Event::Mouse { button, action, x, y, .. } => {
            let Some((sw, sh)) = stream else { return Flow::Go };
            if let Some((px, py)) = screen.to_stream(x, y, sw, sh) {
                unsafe { LiSendMousePositionEvent(px as i16, py as i16, sw as i16, sh as i16) };
            }
            let b = match button.as_str() {
                "left" => BUTTON_LEFT,
                "middle" => BUTTON_MIDDLE,
                "right" => BUTTON_RIGHT,
                "wheel_up" | "wheel_down" if action == "press" => {
                    unsafe { LiSendHighResScrollEvent(if button == "wheel_up" { 120 } else { -120 }) };
                    return Flow::Go;
                }
                "wheel_left" | "wheel_right" if action == "press" => {
                    unsafe { LiSendHighResHScrollEvent(if button == "wheel_right" { 120 } else { -120 }) };
                    return Flow::Go;
                }
                _ => return Flow::Go,
            };
            match action {
                "press" => {
                    held.buttons.insert(b);
                    unsafe { LiSendMouseButtonEvent(BUTTON_ACTION_PRESS, b) };
                }
                "release" => {
                    held.buttons.remove(&b);
                    unsafe { LiSendMouseButtonEvent(BUTTON_ACTION_RELEASE, b) };
                }
                _ => {}
            }
        }
        Event::Focus(false) => held.release_all(),
        _ => {}
    }
    Flow::Go
}

pub fn run(name: &str, o: ConnectOptions) -> Result<()> {
    open_log();
    let cfg = Config::load()?;
    let picked;
    let name = if name.is_empty() {
        picked = super::cli::pick_host(&cfg)?;
        picked.as_str()
    } else {
        name
    };
    let hc = cfg.host(name)?.clone();
    if hc.kind == "agent" {
        return crate::agent::run(name, &hc, o.mode, o.fps);
    }
    let p = prepare(name, &cfg, &hc)?;
    // Only from here is there a pane to restore; before it, Ctrl+C or a closed
    // pane should just end the process (agent::run catches them itself).
    catch_signals();
    let mut screen = Screen::open(MODES_ON, MODES_OFF)?;
    let res = session(name, &hc, &p, o, &mut screen);
    screen.close();
    res
}

fn session(name: &str, hc: &HostConfig, p: &Prepared, o: ConnectOptions, screen: &mut Screen) -> Result<()> {
    let (pw, ph) = screen.pane_pixels();
    let (w, h) = o.mode.unwrap_or_else(|| stream_mode(pw, ph));
    let fps = o.fps.unwrap_or(hc.fps);
    screen.show_message(&format!("starting {} on {name} at {w}x{h}@{fps}...", hc.app));
    let key: [u8; 16] = random();
    let key_id = u32::from_be_bytes(random::<4>()) & 0x7fff_ffff;
    let mut iv = [0u8; 16];
    iv[..4].copy_from_slice(&key_id.to_be_bytes());
    // The pane closed while this was getting ready: do not start the app on the host.
    if SIGNALLED.load(Ordering::SeqCst) {
        return Ok(());
    }
    let url = launch(name, p, hc, w, h, fps, &key, key_id, o.take_over)?;

    let args = StartArgs {
        address: hc.address.clone(),
        app_version: p.info.app_version.clone(),
        gfe_version: p.info.gfe_version.clone(),
        url,
        codec_support: p.info.codec_support,
        width: w,
        height: h,
        fps,
        bitrate: hc.bitrate_kbps,
        key,
        iv,
    };
    // Published before the start: on_video_start reads it to start the video thread.
    let shared = Arc::new(Mutex::new(Video { wake: Some(screen.waker()), ..Video::default() }));
    *VIDEO_SHARED.lock().unwrap() = Some(shared.clone());
    let starter = std::thread::spawn(move || START_RC.store(start(args), Ordering::SeqCst));

    let mut held = Held { clipboard: crate::clipboard::change_count(), ..Held::default() };
    let mut last_status = Instant::now() - Duration::from_secs(1);
    let mut wanted: Option<(usize, usize)> = None;
    let began = Instant::now();
    let mut result = Ok(());
    'main: loop {
        let stream = shared.lock().unwrap().stream_size;
        // The video thread wakes this as soon as a frame is decoded; the wait
        // only paces the checks below.
        for tok in screen.poll(Duration::from_millis(20)) {
            if let Flow::Quit = send_input(&tok, screen, stream, hc, &mut held) {
                break 'main;
            }
        }
        if SIGNALLED.load(Ordering::SeqCst) || screen.input_closed {
            break;
        }
        let rc = START_RC.load(Ordering::SeqCst);
        if rc != i32::MIN && rc != 0 {
            let why = FAILURE.lock().unwrap().take().unwrap_or_else(|| format!("error {rc}"));
            result = Err(format!("could not start the stream from {name}: {why} (see ~/.cache/rexdesk/connect.log)").into());
            break;
        }
        if let Some(msg) = FAILURE.lock().unwrap().take() {
            result = Err(format!("connection to {name}: {msg}").into());
            break;
        }
        let term = TERMINATED.load(Ordering::SeqCst);
        if term != i32::MIN {
            if term != ML_ERROR_GRACEFUL_TERMINATION {
                result = Err(format!("{name} ended the stream (error {term})").into());
            }
            break;
        }
        if !STARTED.load(Ordering::SeqCst) {
            if began.elapsed() > Duration::from_secs(1) && last_status.elapsed() > Duration::from_millis(500) {
                screen.show_message(&format!("connecting to {name} ({:.0} s)...", began.elapsed().as_secs_f64()));
                last_status = Instant::now();
            }
            continue;
        }
        // Scale in the decoder to what the pane shows (a pane resize mid-session).
        if let Some((sw, sh)) = stream {
            let want = screen.display_size(sw, sh);
            let want = if want == (sw, sh) { None } else { Some(want) };
            if wanted != want {
                wanted = want;
                shared.lock().unwrap().want_size = Some(want);
                unsafe { LiRequestIdrFrame() };
            }
        }
        // While the terminal is busy the newest frame waits in the slot, and a
        // newer one replaces it there.
        if !screen.ready() {
            continue;
        }
        let Some(frame) = shared.lock().unwrap().newest.take() else { continue };
        if last_status.elapsed() > Duration::from_millis(250) {
            let (sw, sh) = stream.unwrap_or((0, 0));
            let codec = if VIDEO_FORMAT.load(Ordering::SeqCst) & VIDEO_FORMAT_MASK_H265 != 0 { "HEVC" } else { "H.264" };
            let poor = if POOR.load(Ordering::SeqCst) { "  POOR NETWORK" } else { "" };
            let fps_shown = screen.fps();
            screen.set_status(format!(" {name}  {sw}x{sh} {codec}  {fps_shown} fps{poor}   ctrl+opt+shift+q disconnects"));
            last_status = Instant::now();
        }
        if let Err(e) = screen.present(&frame) {
            result = Err(e);
            break;
        }
    }

    held.release_all();
    if !starter.is_finished() {
        unsafe { LiInterruptConnection() };
    }
    let _ = starter.join();
    // On failure LiStartConnection has stopped itself already.
    if START_RC.load(Ordering::SeqCst) == 0 {
        unsafe { LiStopConnection() };
    }
    // LiStopConnection ran the cleanup callback, which joined the video thread.
    *VIDEO_SHARED.lock().unwrap() = None;
    log(&format!("session end: {} frames decoded", FRAMES_DECODED.load(Ordering::Relaxed)));
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stream_mode_fits_the_pane() {
        assert_eq!(stream_mode(1224, 1750), (1210, 1732));
        let (w, h) = stream_mode(3000, 1900);
        assert!(w * h <= MAX_PIXELS && w % 2 == 0 && h % 2 == 0);
        assert!(((w as f64 / h as f64) - 3000.0 / 1900.0).abs() < 0.01);
        assert_eq!(stream_mode(100, 100), (640, 360));
    }

    #[test]
    fn parses_connect_options() {
        let args: Vec<String> = ["gaming-pc", "--mode", "1920x1080", "--fps", "30"].iter().map(|s| s.to_string()).collect();
        let (n, o) = ConnectOptions::parse(&args).unwrap();
        assert_eq!(n, "gaming-pc");
        assert_eq!(o.mode, Some((1920, 1080)));
        assert_eq!(o.fps, Some(30));
    }

    #[test]
    fn cmd_v_types_only_a_new_copy() {
        let clip =
            |count, concealed, text: &str| Some(Clip { count, concealed, text: (!text.is_empty()).then(|| text.as_bytes().to_vec()) });
        let mut held = Held { clipboard: Some(4), ..Held::default() };
        // Nothing copied here since the session began: the host's own paste.
        assert_eq!(copied_since(&mut held, clip(4, false, "a")), None);
        assert_eq!(copied_since(&mut held, clip(5, false, "a\r\nb\rc")).as_deref(), Some("a\nb\nc"));
        // Cmd+V again with nothing copied since: the host's paste again.
        assert_eq!(copied_since(&mut held, clip(5, false, "a")), None);
        // A concealed copy is not typed, then or later.
        assert_eq!(copied_since(&mut held, clip(6, true, "")), None);
        assert_eq!(copied_since(&mut held, clip(6, true, "")), None);
        // No pasteboard, or no text on it (an image).
        assert_eq!(copied_since(&mut held, None), None);
        assert_eq!(copied_since(&mut held, clip(7, false, "")), None);
        assert_eq!(held.clipboard, Some(7));
        // Too long to type: the host's paste.
        let big = "a".repeat(MAX_TEXT + 1);
        assert_eq!(copied_since(&mut held, clip(8, false, &big)), None);
        assert_eq!(held.clipboard, Some(8));
    }

    #[test]
    fn masks_a_bare_alt_release() {
        assert!(needs_menu_mask(&BTreeSet::from([0xA4])));
        assert!(needs_menu_mask(&BTreeSet::from([0xA0, 0xA5])));
        assert!(!needs_menu_mask(&BTreeSet::from([0xA0])));
        assert!(!needs_menu_mask(&BTreeSet::new()));
    }
}
