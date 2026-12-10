//! `rexdesk cua SPACE`: a cua Space's desktop in this pane (the `rexcua`
//! command). The cua daemon's viewer link gives a ticket; with it OpenMedia
//! (rpc.rs) gives the Space's media WebSocket, which carries H.264 (Annex B) or
//! raw BGRA frames and takes our input as JSON events (wire.rs, input.rs).
//! Threads: one owns the socket, decodes frames with VideoToolbox and leaves
//! the newest in a slot; the main thread reads the pane's input and shows the
//! newest frame when the terminal is ready for one, as the other backends do.
//! A Space that stops ends the session with exit 0, so its pane closes.

mod input;
pub mod rpc;
mod wire;

use crate::Result;
use crate::agent::{Decoded, KeyframeGate};
use crate::moonlight::session::{MAX_PIXELS, MODES_OFF, MODES_ON, SIGNALLED, catch_signals, log, open_log};
use crate::screen::{Screen, Wake};
use crate::video::annexb::{self, Codec};
use crate::video::vt::{Decoder, Frame};
use input::{Act, Input};
use rpc::{Media, Os, Viewer};
use serde_json::Value;
use std::net::{SocketAddr, TcpStream};
use std::process::Command;
use std::sync::atomic::Ordering;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tungstenite::Message;
use tungstenite::client::IntoClientRequest;
use tungstenite::http::HeaderValue;
use wire::{After, Control, Packet};

/// Media sessions in a row that may fail before giving up (the viewer's limit).
const MAX_FAILURES: u32 = 20;
/// How long a sandbox that runs may take to serve its viewer at first: a macOS
/// guest that just booted starts cua-spacesd at login, and until then
/// `cua sb view` gives a VNC link instead.
const FIRST_OPEN_PATIENCE: Duration = Duration::from_secs(120);
const RETRY_AFTER: Duration = Duration::from_millis(1500);
/// The socket's read timeout: how long the socket thread waits before it sends
/// what the main thread queued.
const SOCKET_POLL: Duration = Duration::from_millis(5);

pub struct Options {
    space: String,
    /// The agent's pane: Ctrl+S sends it a screenshot's path.
    agent: Option<String>,
    fps: u32,
}

impl Options {
    pub fn parse(args: &[String]) -> Result<Options> {
        let mut o = Options { space: String::new(), agent: None, fps: 60 };
        let mut it = args.iter();
        while let Some(a) = it.next() {
            match a.as_str() {
                "--agent" => o.agent = Some(it.next().ok_or("--agent needs a block id")?.clone()),
                "--fps" => o.fps = it.next().and_then(|v| v.parse().ok()).filter(|f| (1..=120).contains(f)).ok_or("--fps needs 1-120")?,
                s if s.starts_with('-') => return Err(format!("unknown option {s}").into()),
                s if o.space.is_empty() => o.space = s.to_string(),
                s => return Err(format!("one Space at a time ({s}?)").into()),
            }
        }
        if o.space.is_empty() {
            return Err("cua needs a Space (a sandbox ref such as local:dev; `cua sb ls` lists them)".into());
        }
        if !o.space.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, ':' | '.' | '_' | '-')) {
            return Err(format!("{:?} is not a sandbox ref", o.space).into());
        }
        Ok(o)
    }
}

#[derive(Default)]
struct Shared {
    newest: Option<Frame>,
    stream_size: Option<(usize, usize)>,
    codec: String,
    /// From session_opened: the session input goes to, and whether it is view only.
    session: Option<(String, bool)>,
    notes: Vec<String>,
    /// The server expects input from this sequence number on.
    resync: Option<u64>,
    /// The streamed target went away.
    target_closed: bool,
    /// The socket closed with this code.
    closed: Option<u16>,
    /// The main thread is done: close the socket.
    stop: bool,
    wake: Option<Sender<Wake>>,
}

fn connect(url: &str) -> Result<tungstenite::WebSocket<TcpStream>> {
    let mut req = url.into_client_request()?;
    req.headers_mut().insert("Sec-WebSocket-Protocol", HeaderValue::from_static(wire::SUBPROTOCOL));
    let addr: SocketAddr =
        req.uri().authority().map(|a| a.as_str().to_string()).unwrap_or_default().parse().map_err(|_| "bad media URL")?;
    let stream = TcpStream::connect_timeout(&addr, Duration::from_secs(5))?;
    stream.set_nodelay(true)?;
    stream.set_read_timeout(Some(Duration::from_secs(10)))?;
    let (ws, _) = tungstenite::client(req, stream).map_err(|e| format!("media socket: {e}"))?;
    ws.get_ref().set_read_timeout(Some(SOCKET_POLL))?;
    // A peer that stops reading must not block a send for good: the main thread
    // waits for this thread at the end of every session.
    ws.get_ref().set_write_timeout(Some(Duration::from_secs(2)))?;
    Ok(ws)
}

/// Marks the socket closed when the socket thread ends, also by a panic, so
/// the main loop never waits on a stream that is gone.
struct ClosedOnDrop(Arc<Mutex<Shared>>);

impl Drop for ClosedOnDrop {
    fn drop(&mut self) {
        let mut sh = match self.0.lock() {
            Ok(sh) => sh,
            Err(poisoned) => poisoned.into_inner(),
        };
        sh.closed.get_or_insert(1006);
        if let Some(w) = &sh.wake {
            let _ = w.send(Wake::Frame);
        }
    }
}

/// Owns the socket: control messages and frames in, queued messages out.
fn socket(mut ws: tungstenite::WebSocket<TcpStream>, out: Receiver<String>, shared: Arc<Mutex<Shared>>) {
    let _closed = ClosedOnDrop(shared.clone());
    let wake = shared.lock().unwrap().wake.clone();
    let notify = || {
        if let Some(w) = &wake {
            let _ = w.send(Wake::Frame);
        }
    };
    let mut dec: Option<(u64, Decoder)> = None;
    let mut gate = KeyframeGate::default();
    let mut session = String::new();
    let code = 'read: loop {
        // What the main thread queued goes out first, also when it is stopping:
        // the last batch lets go of the keys held there.
        let stopping = shared.lock().unwrap().stop;
        while let Ok(m) = out.try_recv() {
            if ws.send(Message::text(m)).is_err() {
                break 'read 1006;
            }
        }
        if stopping {
            let _ = ws.close(None);
            let _ = ws.flush();
            break 1000;
        }
        let got = match ws.read() {
            Ok(m) => m,
            Err(tungstenite::Error::Io(e)) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => {
                let _ = ws.flush();
                continue;
            }
            Err(_) => break 1006,
        };
        match got {
            Message::Text(t) => {
                let mut sh = shared.lock().unwrap();
                match wire::parse_control(t.as_str()) {
                    Control::Opened { session_id, view_only, size } => {
                        session = session_id.clone();
                        dec = None;
                        sh.session = Some((session_id, view_only));
                        if size.is_some() {
                            sh.stream_size = size;
                        }
                    }
                    Control::Closed => sh.target_closed = true,
                    Control::Note(n) => sh.notes.push(n),
                    Control::Resync(n) => sh.resync = Some(n),
                    Control::Other => continue,
                }
                drop(sh);
                notify();
            }
            Message::Binary(b) => {
                let Packet::Video(h, payload) = wire::parse_packet(&b) else { continue };
                if session.is_empty() || h.session_id != session {
                    continue;
                }
                let now = Instant::now();
                let (picture, ask) = match h.codec.as_str() {
                    "h264" => {
                        // A new codec epoch is a new stream: a new decoder, from a keyframe.
                        if dec.as_ref().is_none_or(|(epoch, _)| *epoch != h.codec_epoch) {
                            dec = Some((h.codec_epoch, Decoder::new(Codec::H264)));
                            gate = KeyframeGate::default();
                        }
                        let d = &mut dec.as_mut().expect("decoder").1;
                        let (go, mut ask) = gate.frame(h.keyframe, now);
                        let mut picture = None;
                        if go {
                            d.set_output_size(frame_cap(h.width_px, h.height_px));
                            let got = match d.decode(&annexb::split(payload)) {
                                Ok(Some(f)) => {
                                    picture = Some(f);
                                    Decoded::Picture
                                }
                                Ok(None) => Decoded::Nothing,
                                Err(_) => Decoded::Failed,
                            };
                            ask = gate.result(got, Instant::now());
                        }
                        (picture, ask)
                    }
                    "bgra" => (Frame::from_bgra(h.width_px, h.height_px, payload, frame_cap(h.width_px, h.height_px)).ok(), false),
                    _ => (None, false),
                };
                if ask {
                    let _ = ws.send(Message::text(wire::request_keyframe(&session)));
                }
                if let Some(f) = picture {
                    let mut sh = shared.lock().unwrap();
                    sh.stream_size = Some((h.width_px, h.height_px)).filter(|s| s.0 > 1 && s.1 > 1).or(sh.stream_size);
                    sh.codec = h.codec.clone();
                    sh.newest = Some(f);
                    drop(sh);
                    let _ = ws.send(Message::text(wire::frame_ack(&session, h.sequence)));
                    notify();
                }
            }
            Message::Close(f) => {
                let _ = ws.flush();
                break f.map(|f| u16::from(f.code)).unwrap_or(1005);
            }
            _ => {}
        }
    };
    shared.lock().unwrap().closed = Some(code);
    notify();
}

/// The longest side the stream may have: the pane's longest side at 2x, within
/// sane bounds. Rex reports the pane in points and draws images at the
/// display's 2x, so a stream at the pane's reported size shows text soft. The
/// frames go to the terminal at the stream's size (not scaled down to the
/// pane, as the other backends do): the guest renders at its own resolution,
/// so every scaling step blurs its text.
fn max_dimension(pane: (usize, usize)) -> u32 {
    (2 * pane.0.max(pane.1) as u32).clamp(640, 1920)
}

/// The decoder's output size for a `w` x `h` stream: None up to MAX_PIXELS,
/// else scaled down to it. Rex shows nothing but a faint ghost of a larger
/// image (1920x1440 from a Mac guest).
fn frame_cap(w: usize, h: usize) -> Option<(usize, usize)> {
    if w * h <= MAX_PIXELS {
        return None;
    }
    let scale = (MAX_PIXELS as f64 / (w * h) as f64).sqrt();
    let even = |v: f64| ((v as usize) & !1).max(2);
    Some((even(w as f64 * scale), even(h as f64 * scale)))
}

fn status_line(
    o: &Options,
    stream: Option<(usize, usize)>,
    codec: &str,
    fps: usize,
    view_only: bool,
    note: &Option<(String, Instant)>,
) -> String {
    let tail = match note {
        Some((n, at)) if at.elapsed() < Duration::from_secs(5) => n.clone(),
        _ if o.agent.is_some() => "ctrl+s screenshot  ctrl+opt+shift+q disconnects".into(),
        _ => "ctrl+opt+shift+q disconnects".into(),
    };
    let Some((w, h)) = stream else { return format!(" {}   {tail}", o.space) };
    let vo = if view_only { "  view only" } else { "" };
    format!(" {}  {w}x{h} {}  {fps} fps{vo}   {tail}", o.space, codec.to_uppercase())
}

/// Ctrl+S: the Space's screen at full size into ~/.cache/rexdesk/shots, its
/// path typed into the agent's pane (as rexsim does). Runs on its own thread;
/// the outcome lands in `notes`.
fn screenshot(o: &Options, notes: Arc<Mutex<Vec<String>>>) {
    let Some(agent) = o.agent.clone() else { return };
    let space = o.space.clone();
    std::thread::spawn(move || {
        let res = (|| -> Result<String> {
            let dir = crate::cache_dir()?.join("shots");
            std::fs::create_dir_all(&dir)?;
            let name: String = space.chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' { c } else { '-' }).collect();
            let path = dir.join(format!("rexcua-{name}-{}.png", crate::unix_now()));
            let path = path.to_string_lossy().into_owned();
            let mut c = Command::new(rpc::cua_bin());
            c.args(["sb", "screenshot", &space, "-o", &path]);
            rpc::output_within(c, Duration::from_secs(30))?;
            let mut r = Command::new("rex");
            r.args(["send", "-b", &agent, &path]);
            rpc::output_within(r, Duration::from_secs(10)).map_err(|e| format!("rex send: {e}"))?;
            Ok(path)
        })();
        let note = match res {
            Ok(p) => {
                log(&format!("{space}: screenshot {p}"));
                "screenshot sent to the agent".to_string()
            }
            Err(e) => format!("screenshot failed: {e}"),
        };
        notes.lock().unwrap().push(note);
    });
}

enum Outcome {
    Quit,
    Gone(String),
    Closed(u16),
}

/// One media session's socket, shown in the pane until it ends.
fn stream(
    o: &Options,
    m: &Media,
    screen: &mut Screen,
    input: &mut Input,
    side_notes: &Arc<Mutex<Vec<String>>>,
    seq: &mut u64,
) -> (Outcome, bool) {
    let ws = match connect(&m.ws_url) {
        Ok(ws) => ws,
        Err(e) => {
            log(&format!("{}: {e}", o.space));
            return (Outcome::Closed(1006), false);
        }
    };
    let shared = Arc::new(Mutex::new(Shared { wake: Some(screen.waker()), ..Shared::default() }));
    let (tx, rx) = mpsc::channel::<String>();
    let th = {
        let sh = shared.clone();
        std::thread::spawn(move || socket(ws, rx, sh))
    };
    let mut pending: Vec<Value> = Vec::new();
    let mut note: Option<(String, Instant)> = None;
    let mut last_status = Instant::now() - Duration::from_secs(1);
    let mut opened = false;
    let mut shown_any = false;
    let outcome = 'main: loop {
        for tok in screen.poll(Duration::from_millis(20)) {
            match input.handle(&tok, screen) {
                Act::Quit => break 'main Outcome::Quit,
                Act::Screenshot => {
                    screenshot(o, side_notes.clone());
                    note = Some(("screenshot...".into(), Instant::now()));
                }
                Act::Events(ev) => pending.extend(ev),
            }
        }
        if SIGNALLED.load(Ordering::SeqCst) || screen.input_closed {
            break Outcome::Quit;
        }
        let (session, closed, target_closed, mut notes, resync, stream_size) = {
            let mut sh = shared.lock().unwrap();
            (sh.session.clone(), sh.closed, sh.target_closed, std::mem::take(&mut sh.notes), sh.resync.take(), sh.stream_size)
        };
        notes.append(&mut side_notes.lock().unwrap());
        if let Some(n) = resync {
            *seq = n;
        }
        let view_only = session.as_ref().is_some_and(|s| s.1);
        match &session {
            Some((sid, false)) => {
                opened = true;
                for chunk in pending.chunks(wire::BATCH) {
                    let _ = tx.send(wire::interactive_input(sid, *seq, chunk));
                    *seq += chunk.len() as u64;
                }
                pending.clear();
            }
            // Before the session opens, or a view-only one: input goes nowhere.
            _ => pending.clear(),
        }
        let news = !notes.is_empty();
        for n in notes {
            log(&format!("{}: {n}", o.space));
            note = Some((n, Instant::now()));
        }
        if target_closed {
            break Outcome::Gone("the Space's screen went away".into());
        }
        if let Some(code) = closed {
            break Outcome::Closed(code);
        }
        let codec = shared.lock().unwrap().codec.clone();
        if news || last_status.elapsed() > Duration::from_millis(250) {
            let fps = screen.fps();
            screen.set_status(status_line(o, stream_size, &codec, fps, view_only, &note));
            last_status = Instant::now();
            if news || stream_size.is_none() {
                screen.draw_status();
            }
        }
        if !screen.ready() {
            continue;
        }
        let Some(frame) = shared.lock().unwrap().newest.take() else { continue };
        if !shown_any {
            // The connecting line, which the picture may not cover.
            screen.show_message("");
            shown_any = true;
        }
        if let Err(e) = screen.present(&frame) {
            log(&format!("{}: {e}", o.space));
            break Outcome::Quit;
        }
    };
    // Let go of what is held there before the socket closes.
    let up = input.release_all();
    if let Some((sid, false)) = shared.lock().unwrap().session.clone()
        && !up.is_empty()
    {
        let _ = tx.send(wire::interactive_input(&sid, *seq, &up));
        *seq += up.len() as u64;
    }
    shared.lock().unwrap().stop = true;
    let _ = th.join();
    (outcome, opened)
}

/// Where a media session's input numbering starts (as the viewer: random).
/// A reattach to the same session goes on from where it was.
fn first_sequence() -> u64 {
    let mut b = [0u8; 4];
    let _ = openssl::rand::rand_bytes(&mut b);
    u64::from(u32::from_be_bytes(b) >> 2) + 1
}

/// A new media session: a fresh viewer link, the guest's OS and display, OpenMedia.
fn open(o: &Options, screen: &mut Screen) -> Result<(Media, Os)> {
    let viewer = Viewer::open(&o.space)?;
    let caps = viewer.capabilities()?;
    let m = viewer.open_media(&caps.display_id, max_dimension(screen.pane_pixels()), o.fps)?;
    if m.wire_version != 2 {
        return Err(format!("cua-spacesd there speaks media wire v{}, rexdesk v2: update rexdesk", m.wire_version).into());
    }
    if !matches!(m.codec, rpc::CODEC_H264 | rpc::CODEC_BGRA) {
        return Err(format!("cua-spacesd offered codec {} (rexdesk takes H.264 and BGRA)", m.codec).into());
    }
    if m.policy == rpc::POLICY_VIEW_ONLY {
        log(&format!("{}: view only", o.space));
    }
    log(&format!("{}: media session ({}x{})", o.space, m.frame_size.map_or(0, |s| s.0), m.frame_size.map_or(0, |s| s.1)));
    Ok((m, caps.os))
}

/// Waits `d` while keeping the pane's input read; true when the user quits.
fn wait(screen: &mut Screen, input: &mut Input, d: Duration) -> bool {
    let until = Instant::now() + d;
    while Instant::now() < until {
        for tok in screen.poll(Duration::from_millis(50)) {
            if let Act::Quit = input.handle(&tok, screen) {
                return true;
            }
        }
        if SIGNALLED.load(Ordering::SeqCst) || screen.input_closed {
            return true;
        }
    }
    false
}

fn session(o: &Options, screen: &mut Screen) -> Result<()> {
    screen.show_message(&format!("connecting to {}...", o.space));
    let side_notes = Arc::new(Mutex::new(Vec::new()));
    let mut input = Input::new("command", o.agent.is_some());
    let mut failures = 0u32;
    // The media session to attach again (its ticket still holds), and when it opened.
    let mut again: Option<(Media, Instant)> = None;
    let mut seq = first_sequence();
    let started = Instant::now();
    let mut ever_opened = false;
    loop {
        let (m, opened_at) = match again.take() {
            Some(a) => a,
            None => match open(o, screen) {
                Ok((m, os)) => {
                    input = Input::new(if os == Os::Mac { "command" } else { "control" }, o.agent.is_some());
                    seq = first_sequence();
                    ever_opened = true;
                    (m, Instant::now())
                }
                Err(e) => {
                    log(&format!("{}: {e}", o.space));
                    match rpc::running(&o.space) {
                        // Stopped after it streamed: the session is over. Never ran: say why.
                        Some(false) if ever_opened => {
                            log(&format!("{}: the sandbox stopped", o.space));
                            return Ok(());
                        }
                        Some(false) => return Err(format!("{} is not running (`cua sb ls`)", o.space).into()),
                        // Running but not serving yet (booting), or cua did not answer: try again.
                        _ => {}
                    }
                    failures += 1;
                    let patient = !ever_opened && started.elapsed() < FIRST_OPEN_PATIENCE;
                    if failures > MAX_FAILURES && !patient {
                        return Err(format!("{}: {e}", o.space).into());
                    }
                    let what = if ever_opened { "reconnecting to" } else { "waiting for the viewer of" };
                    screen.show_message(&format!("{what} {}...", o.space));
                    if wait(screen, &mut input, RETRY_AFTER) {
                        return Ok(());
                    }
                    continue;
                }
            },
        };
        let (outcome, opened) = stream(o, &m, screen, &mut input, &side_notes, &mut seq);
        if opened {
            failures = 0;
        }
        let expired = opened_at.elapsed() + Duration::from_secs(5) > rpc::TICKET_TTL;
        match outcome {
            Outcome::Quit => return Ok(()),
            Outcome::Gone(why) => {
                log(&format!("{}: {why}", o.space));
                return Ok(());
            }
            Outcome::Closed(code) => match wire::after_close(code, expired) {
                After::Stop => {
                    log(&format!("{}: the stream ended", o.space));
                    return Ok(());
                }
                After::Gone(why) => {
                    log(&format!("{}: {why}", o.space));
                    return Ok(());
                }
                After::Reopen => {}
                After::Reattach => again = Some((m, opened_at)),
            },
        }
        // A sandbox that stopped closes the socket with no code: the session is over
        // (exit 0 closes the pane), not a stream to attach again.
        if rpc::running(&o.space) == Some(false) {
            log(&format!("{}: the sandbox stopped", o.space));
            return Ok(());
        }
        failures += 1;
        log(&format!("{}: stream closed ({}), reconnecting", o.space, failures));
        if failures > MAX_FAILURES {
            return Err(format!("{}: the stream could not be re-attached", o.space).into());
        }
        screen.show_message(&format!("reconnecting to {}...", o.space));
        if wait(screen, &mut input, RETRY_AFTER) {
            return Ok(());
        }
    }
}

/// `rexdesk cua SPACE [--agent BLOCK] [--fps N]`.
pub fn run(o: Options) -> Result<()> {
    catch_signals();
    open_log();
    // Without it every attempt would look like a sandbox still booting.
    rpc::find_cua().ok_or("the cua command is not installed (https://github.com/trycua/cua)")?;
    let mut screen = Screen::open(MODES_ON, MODES_OFF)?;
    let res = session(&o, &mut screen);
    screen.close();
    res
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(a: &[&str]) -> Vec<String> {
        a.iter().map(|s| s.to_string()).collect()
    }

    /// An rcdp server on loopback: hello, session_opened, a few H.264 access
    /// units, then a close with `close_code`; returns the frame_acks it read.
    fn fake_server(aus: Vec<Vec<u8>>, close_code: u16) -> (String, std::thread::JoinHandle<Vec<u64>>) {
        use tungstenite::handshake::server::{Request, Response};
        use tungstenite::protocol::CloseFrame;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("ws://{}/media?ticket=t", listener.local_addr().unwrap());
        let th = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut ws = tungstenite::accept_hdr(stream, |req: &Request, mut resp: Response| {
                assert_eq!(req.headers()["Sec-WebSocket-Protocol"], "rcdp.v2");
                resp.headers_mut().insert("Sec-WebSocket-Protocol", HeaderValue::from_static("rcdp.v2"));
                Ok(resp)
            })
            .unwrap();
            ws.send(Message::text(r#"{"type":"hello","payload":{"versions":[2]}}"#)).unwrap();
            let opened = r#"{"type":"session_opened","payload":{"session_id":"s1","geometry":{"width_px":320,"height_px":180},"policy":"allow_activation"}}"#;
            ws.send(Message::text(opened)).unwrap();
            let n = aus.len() as u64;
            for (i, au) in aus.into_iter().enumerate() {
                let h = serde_json::json!({"direction": "video", "message": {"session_id": "s1", "sequence": 100 + i, "keyframe": i == 0,
                    "codec": "h264", "codec_epoch": 1, "width_px": 320, "height_px": 180}})
                .to_string();
                let mut b = (h.len() as u32).to_be_bytes().to_vec();
                b.extend_from_slice(&(au.len() as u32).to_be_bytes());
                b.extend_from_slice(h.as_bytes());
                b.extend_from_slice(&au);
                ws.send(Message::binary(b)).unwrap();
            }
            let mut acks = Vec::new();
            ws.get_ref().set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            while (acks.len() as u64) < n {
                let Ok(Message::Text(t)) = ws.read() else { break };
                let v: Value = serde_json::from_str(t.as_str()).unwrap();
                if v["type"] == "frame_ack" {
                    acks.push(v["payload"]["sequence"].as_u64().unwrap());
                }
            }
            let _ = ws.close(Some(CloseFrame { code: close_code.into(), reason: "".into() }));
            while ws.read().is_ok() {}
            acks
        });
        (url, th)
    }

    /// A short H.264 clip as access units (ffmpeg with VideoToolbox), or None without ffmpeg.
    fn clip() -> Option<Vec<Vec<u8>>> {
        let dir = std::env::temp_dir().join(format!("rexdesk-cua-{}", std::process::id()));
        std::fs::create_dir_all(&dir).ok()?;
        let path = dir.join("t.h264");
        let ok = Command::new("ffmpeg")
            .args(["-hide_banner", "-loglevel", "error", "-y", "-f", "lavfi", "-i", "testsrc2=size=320x180:rate=30", "-t", "0.2"])
            .args(["-c:v", "h264_videotoolbox", "-bf", "0", "-f", "h264"])
            .arg(&path)
            .status()
            .is_ok_and(|s| s.success());
        let data = std::fs::read(&path).ok().filter(|_| ok);
        let _ = std::fs::remove_dir_all(&dir);
        let data = data?;
        let nals = annexb::split(&data);
        let aus = annexb::access_units(Codec::H264, &nals);
        Some(aus.iter().map(|au| au.iter().flat_map(|n| [&[0, 0, 0, 1][..], n].concat()).collect()).collect())
    }

    #[test]
    fn socket_decodes_acks_and_reports_the_close() {
        let Some(aus) = clip() else {
            eprintln!("ffmpeg unavailable, skipping");
            return;
        };
        let n = aus.len().min(4);
        let (url, server) = fake_server(aus.into_iter().take(n).collect(), 4410);
        let ws = connect(&url).unwrap();
        let shared = Arc::new(Mutex::new(Shared::default()));
        let (_tx, rx) = mpsc::channel();
        socket(ws, rx, shared.clone());
        let acks = server.join().unwrap();
        assert_eq!(acks, (100..100 + n as u64).collect::<Vec<_>>());
        let sh = shared.lock().unwrap();
        assert_eq!(sh.session, Some(("s1".to_string(), false)));
        assert_eq!((sh.stream_size, sh.codec.as_str(), sh.closed), (Some((320, 180)), "h264", Some(4410)));
        let f = sh.newest.as_ref().expect("a decoded frame");
        assert_eq!((f.width(), f.height()), (320, 180));
        assert_eq!(wire::after_close(4410, false), After::Gone("the window is gone"));
    }

    #[test]
    fn queued_input_goes_out_before_the_socket_closes() {
        use tungstenite::handshake::server::{Request, Response};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("ws://{}/media", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut ws = tungstenite::accept_hdr(stream, |_: &Request, mut resp: Response| {
                resp.headers_mut().insert("Sec-WebSocket-Protocol", HeaderValue::from_static("rcdp.v2"));
                Ok(resp)
            })
            .unwrap();
            let mut got = Vec::new();
            while let Ok(m) = ws.read() {
                if let Message::Text(t) = m {
                    got.push(t.as_str().to_string());
                }
            }
            got
        });
        let ws = connect(&url).unwrap();
        // The main thread queued the key-ups and stopped before the socket thread looked.
        let shared = Arc::new(Mutex::new(Shared { stop: true, ..Shared::default() }));
        let (tx, rx) = mpsc::channel();
        tx.send("key-ups".to_string()).unwrap();
        socket(ws, rx, shared.clone());
        assert_eq!(server.join().unwrap(), vec!["key-ups".to_string()]);
        assert_eq!(shared.lock().unwrap().closed, Some(1000));
    }

    #[test]
    fn parses_options() {
        let o = Options::parse(&args(&["local:dev", "--agent", "block:1", "--fps", "30"])).unwrap();
        assert_eq!((o.space.as_str(), o.agent.as_deref(), o.fps), ("local:dev", Some("block:1"), 30));
        assert!(Options::parse(&args(&[])).is_err());
        assert!(Options::parse(&args(&["a", "b"])).is_err());
        assert!(Options::parse(&args(&["local:dev; rm"])).is_err());
        assert!(Options::parse(&args(&["--nope"])).is_err());
    }

    #[test]
    fn stream_size_follows_the_pane() {
        assert_eq!(max_dimension((700, 500)), 1400);
        assert_eq!(max_dimension((80, 24)), 640);
        assert_eq!(max_dimension((986, 700)), 1920);
        assert_eq!(frame_cap(1600, 1200), None);
        let (w, h) = frame_cap(1920, 1440).unwrap();
        assert!(w * h <= MAX_PIXELS && w % 2 == 0 && h % 2 == 0 && (w as f64 / h as f64 - 4.0 / 3.0).abs() < 0.01);
    }

    #[test]
    fn status_line_says_what_runs() {
        let o = Options { space: "local:dev".into(), agent: Some("b".into()), fps: 60 };
        let s = status_line(&o, Some((1600, 1200)), "h264", 58, false, &None);
        assert_eq!(s, " local:dev  1600x1200 H264  58 fps   ctrl+s screenshot  ctrl+opt+shift+q disconnects");
        let n = Some(("suspended: idle".to_string(), Instant::now()));
        assert!(status_line(&o, None, "", 0, true, &n).ends_with("suspended: idle"));
        assert!(status_line(&o, Some((2, 2)), "bgra", 1, true, &None).contains("view only"));
    }
}
