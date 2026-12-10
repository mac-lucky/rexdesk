//! A Mac host through rexdesk-agent (agent/main.swift): the agent captures and
//! encodes the screen there and posts our input; we reach its Unix socket
//! through `rex -S <server> forward`, so the Mac needs nothing open on its
//! network but its Rex server. Wire format in agent/main.swift.

use crate::Result;
use crate::clipboard::{self, MAX_TEXT};
use crate::config::HostConfig;
use crate::keychain::{self, Store};
use crate::keys;
use crate::latency::{Clock, Offset, Stamp, Window};
use crate::moonlight::session::{MODES_OFF, MODES_ON, SIGNALLED, catch_signals, log, open_log, stream_mode};
use crate::screen::{Screen, Wake};
use crate::scroll_source::{self, Device};
use crate::term::events::{self, Event, KeyKind};
use crate::term::input::Token;
use crate::video::annexb::{self, Codec};
use crate::video::vt::{Decoder, Frame};
use std::collections::BTreeSet;
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::Ordering;
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const HELLO: u8 = 1;
const MOVE: u8 = 2;
const BUTTON: u8 = 3;
const SCROLL: u8 = 4;
const KEY: u8 = 5;
const TEXT: u8 = 6;
const RESIZE: u8 = 7;
/// KEY's last byte for a held key's repeat (0 up, 1 down).
const KEY_REPEAT: u8 = 2;
const KEYFRAME: u8 = 8;
const PING: u8 = 9;
const CLIPBOARD: u8 = 10;

const INFO: u8 = 1;
const FRAME: u8 = 2;
const ERROR: u8 = 3;
const PONG: u8 = 4;
const CHALLENGE: u8 = 5;
const AUTH: u8 = 11;

/// The wire format version; the agent reports its own in INFO.
const PROTO: u64 = 3;
/// Modifier names in key events and the keys that hold them.
const MODIFIERS: [(&str, &str, &str); 4] = [
    ("super", "left_super", "right_super"),
    ("ctrl", "left_ctrl", "right_ctrl"),
    ("alt", "left_alt", "right_alt"),
    ("shift", "left_shift", "right_shift"),
];

/// The session on the agent's Rex server that holds our tunnel blocks, made
/// once and reused, so tunnels never land in the sessions someone works in.
const TUNNEL_SESSION: &str = "rexdesk";

fn rex() -> Command {
    Command::new("rex")
}

/// Runs `cmd` and returns its stdout, or an error after `timeout`.
fn output_within(mut cmd: Command, timeout: Duration) -> Result<String> {
    let mut child = cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn()?;
    let until = Instant::now() + timeout;
    loop {
        if let Some(st) = child.try_wait()? {
            let mut out = String::new();
            child.stdout.take().map(|mut o| o.read_to_string(&mut out));
            let mut err = String::new();
            child.stderr.take().map(|mut e| e.read_to_string(&mut err));
            return if st.success() { Ok(out) } else { Err(err.trim().to_string().into()) };
        }
        if Instant::now() > until {
            let _ = child.kill();
            return Err("rex did not answer in time".into());
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Whether the Rex server `server` answers (the agent host is up).
pub fn reachable(server: &str) -> bool {
    let mut c = rex();
    c.args(["-S", server, "ls"]);
    output_within(c, Duration::from_secs(4)).is_ok()
}

fn tunnel_session(server: &str) -> Result<String> {
    let mut c = rex();
    c.args(["-S", server, "ls", "--json"]);
    let ls: serde_json::Value = serde_json::from_str(&output_within(c, Duration::from_secs(8))?)?;
    if let Some(id) =
        ls["sessions"].as_array().and_then(|s| s.iter().find(|s| s["label"] == TUNNEL_SESSION)).and_then(|s| s["session_id"].as_str())
    {
        return Ok(id.to_string());
    }
    // A session needs a terminal: an idle one.
    let mut c = rex();
    c.args(["-S", server, "new", TUNNEL_SESSION, "--shell=none", "--json", "--", "/bin/sleep", "2147483647"]);
    let made: serde_json::Value = serde_json::from_str(&output_within(c, Duration::from_secs(8))?)?;
    made["session_id"].as_str().map(String::from).ok_or_else(|| "could not make the tunnel session".into())
}

/// A `rex forward` from a socket in a private temp dir here to the agent's
/// socket there, closed (with its dir) on drop.
struct Tunnel {
    child: Child,
    dir: PathBuf,
    local: PathBuf,
}

impl Tunnel {
    fn open(server: &str, remote_socket: &str) -> Result<Tunnel> {
        let session = tunnel_session(server)?;
        let dir = std::env::temp_dir().join(format!("rexdesk-{}", std::process::id()));
        std::fs::create_dir_all(&dir)?;
        std::fs::set_permissions(&dir, std::os::unix::fs::PermissionsExt::from_mode(0o700))?;
        let local = dir.join("agent.sock");
        let spec = format!("{}:{remote_socket}", local.display());
        // Its own process group: the pane's SIGHUP reaches only us, and Drop
        // interrupts the forward, which then closes its block. If we die without
        // unwinding, the next connect stops it (stop_dead_forwards).
        let child = rex()
            .args(["-S", server, "forward", "new", "--session", &session, "-L", &spec])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0)
            .spawn()?;
        let t = Tunnel { child, dir, local };
        std::fs::write(t.dir.join("forward.pid"), t.child.id().to_string())?;
        let until = Instant::now() + Duration::from_secs(10);
        while !t.local.exists() {
            if Instant::now() > until {
                return Err(format!("rex -S {server} forward did not open a tunnel").into());
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        // Blocks that killed forwards left behind (each had its own local
        // socket path, so none is ever taken over).
        let server = server.to_string();
        std::thread::spawn(move || {
            stop_dead_forwards(&std::env::temp_dir());
            let mut c = rex();
            c.args(["-S", &server, "forward", "close", "--orphaned", "--session", &session]);
            let _ = output_within(c, Duration::from_secs(8));
        });
        Ok(t)
    }
}

/// Stops the forwards of rexdesks that died without unwinding (a crash or
/// SIGKILL: nothing else reaches a forward in its own process group, and its
/// block stays up on the server). Each ran from a rexdesk-PID dir in `base`
/// whose PID is gone; the forward's command line names that dir, so a reused
/// PID is never hit. Interrupted, a forward closes its block itself.
fn stop_dead_forwards(base: &Path) {
    let Ok(entries) = std::fs::read_dir(base) else { return };
    for e in entries.flatten() {
        let Some(pid) = e.file_name().to_str().and_then(|n| n.strip_prefix("rexdesk-")).and_then(|p| p.parse::<i32>().ok()) else {
            continue;
        };
        let gone = unsafe { libc::kill(pid, 0) } == -1 && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH);
        if !gone {
            continue;
        }
        let dir = e.path();
        if let Some(fpid) = std::fs::read_to_string(dir.join("forward.pid")).ok().and_then(|s| s.trim().parse::<i32>().ok()) {
            let ps = Command::new("/bin/ps").args(["-ww", "-o", "command=", "-p", &fpid.to_string()]).stderr(Stdio::null()).output();
            if ps.is_ok_and(|o| String::from_utf8_lossy(&o.stdout).contains(&*dir.to_string_lossy())) {
                unsafe { libc::kill(fpid, libc::SIGINT) };
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}

impl Drop for Tunnel {
    fn drop(&mut self) {
        // Interrupted, rex forward new closes its block on the server; killed,
        // it leaves the block behind.
        unsafe { libc::kill(self.child.id() as i32, libc::SIGINT) };
        let until = Instant::now() + Duration::from_secs(2);
        while matches!(self.child.try_wait(), Ok(None)) && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(50));
        }
        if let Ok(None) = self.child.try_wait() {
            let _ = self.child.kill();
        }
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// The agent key: 32 random bytes as 64 hex digits, from this variable or else
/// the login Keychain. The agent keeps its copy in the other Mac's Keychain
/// (scripts/install-agent.sh puts it there).
pub const KEY_ENV: &str = "REXDESK_AGENT_KEY";
const KEY_ACCOUNT: &str = "agent-key";
/// What the HMAC covers besides the challenge (agent/main.swift has the same).
const AUTH_CONTEXT: &[u8] = b"rexdesk-agent auth v1\n";

fn parse_key(hex: &str) -> Option<[u8; 32]> {
    let hex = hex.trim();
    if hex.len() != 64 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let mut key = [0u8; 32];
    for (i, k) in key.iter_mut().enumerate() {
        *k = u8::from_str_radix(&hex[2 * i..2 * i + 2], 16).ok()?;
    }
    Some(key)
}

/// The key from the environment, else from the login Keychain; None when
/// neither has it.
fn load_key() -> Result<Option<[u8; 32]>> {
    load_key_from(keychain::env(KEY_ENV), &keychain::Login)
}

fn load_key_from(from_env: Option<String>, store: &dyn Store) -> Result<Option<[u8; 32]>> {
    match keychain::first(from_env, store, KEY_ACCOUNT)? {
        Some(v) => parse_key(&v).map(Some).ok_or_else(|| "the agent key is not 64 hex digits".into()),
        None => Ok(None),
    }
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|b| format!("{b:02x}")).collect()
}

fn auth_mac(key: &[u8; 32], challenge: &[u8]) -> Result<Vec<u8>> {
    use openssl::{hash::MessageDigest, pkey::PKey, sign::Signer};
    let pkey = PKey::hmac(key)?;
    let mut s = Signer::new(MessageDigest::sha256(), &pkey)?;
    s.update(AUTH_CONTEXT)?;
    s.update(challenge)?;
    Ok(s.sign_to_vec()?)
}

/// The agent's challenge and our answer, before anything else. Without a key
/// (a local test agent with --any-peer) the answer is zeros.
fn authenticate(s: &mut UnixStream, key: Option<&[u8; 32]>) -> Result<()> {
    s.set_read_timeout(Some(Duration::from_secs(10)))?;
    let first = read_msg(s);
    s.set_read_timeout(None)?;
    match first {
        Some((CHALLENGE, challenge)) if challenge.len() == 32 => {
            let mac = match key {
                Some(k) => auth_mac(k, &challenge)?,
                None => vec![0; 32],
            };
            send(s, AUTH, &mac)
        }
        // Instead of a challenge: the agent does not take this peer (not signed
        // by Rex), and says why.
        Some((ERROR, body)) => Err(agent_message(&body).unwrap_or_else(|| "the agent refused the connection".into()).into()),
        Some(_) => Err("rexdesk-agent there is a different version: run scripts/install-agent.sh".into()),
        None => Err("the agent did not answer".into()),
    }
}

/// Text from the peer, safe to print in the pane: no control characters, so
/// no escape sequences reach the terminal.
fn printable(s: &str) -> String {
    s.chars().filter(|c| !c.is_control()).collect()
}

/// An ERROR's message, printable; None when it has none.
fn agent_message(body: &[u8]) -> Option<String> {
    let v: serde_json::Value = serde_json::from_slice(body).ok()?;
    let m = printable(v["message"].as_str()?);
    (!m.is_empty()).then_some(m)
}

fn new_key() -> Result<String> {
    let mut key = [0u8; 32];
    openssl::rand::rand_bytes(&mut key)?;
    Ok(hex(&key))
}

/// SHA-256 of the key's hex form, what the agent's --key-sha256 reports and
/// its build pins. Safe to show: the key is 256 random bits.
fn key_sha(key: &[u8; 32]) -> Result<String> {
    Ok(hex(&openssl::hash::hash(openssl::hash::MessageDigest::sha256(), hex(key).as_bytes())?))
}

/// The key goes only into a pipe: a terminal would show it, a file would keep it on disk.
fn pipe_only() -> Result<()> {
    if crate::moonlight::identity::stdout_is_pipe() { Ok(()) } else { Err("this prints a key: pipe it".into()) }
}

/// `rexdesk agent-key new [--rotate | --print]`, `check`, `sha256` and `export`.
pub fn key_command(args: &[String]) -> Result<()> {
    let stored = || -> Result<[u8; 32]> { Ok(load_key()?.ok_or("no agent key yet: run `rexdesk agent-key new`")?) };
    match args.iter().map(String::as_str).collect::<Vec<_>>()[..] {
        ["new"] => create_key(false),
        ["new", "--rotate"] => create_key(true),
        // For a secret manager of your own, kept nowhere here.
        ["new", "--print"] => {
            pipe_only()?;
            print!("{}", serde_json::json!({ "key": new_key()? }));
            Ok(())
        }
        // Says nothing about the key.
        ["check"] => {
            stored()?;
            println!("agent key reads back: 64 hex digits");
            Ok(())
        }
        ["sha256"] => {
            println!("{}", key_sha(&stored()?)?);
            Ok(())
        }
        ["export"] => {
            pipe_only()?;
            print!("{}", hex(&stored()?));
            Ok(())
        }
        _ => Err("agent-key takes new [--rotate | --print], check, sha256 or export".into()),
    }
}

/// A new key into the Keychain.
fn create_key(rotate: bool) -> Result<()> {
    keychain::store_new(&keychain::Login, KEY_ACCOUNT, &new_key()?, rotate)?;
    println!("agent key stored in the login Keychain. Next: scripts/install-agent.sh for each Mac that runs rexdesk-agent.");
    Ok(())
}

fn send(s: &mut UnixStream, kind: u8, payload: &[u8]) -> Result<()> {
    let mut msg = Vec::with_capacity(5 + payload.len());
    msg.push(kind);
    msg.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    msg.extend_from_slice(payload);
    s.write_all(&msg)?;
    Ok(())
}

fn read_msg(s: &mut UnixStream) -> Option<(u8, Vec<u8>)> {
    let mut head = [0u8; 5];
    s.read_exact(&mut head).ok()?;
    let len = u32::from_be_bytes([head[1], head[2], head[3], head[4]]) as usize;
    if len > 64 << 20 {
        return None;
    }
    let mut body = vec![0u8; len];
    s.read_exact(&mut body).ok()?;
    Some((head[0], body))
}

#[derive(Default)]
struct Shared {
    newest: Option<(Frame, Stamp)>,
    stream_size: Option<(usize, usize)>,
    codec: String,
    /// The agent's messages not yet shown, in order (it can send several at once).
    messages: Vec<String>,
    /// Why the session cannot go on, when the agent says so.
    fatal: Option<String>,
    /// The decoder lost its place: ask the agent for a keyframe.
    want_keyframe: bool,
    offset: Offset,
    closed: bool,
    /// Wakes the main loop when any of the above changed.
    wake: Option<Sender<Wake>>,
}

fn be_u64(b: &[u8]) -> u64 {
    u64::from_be_bytes(b[..8].try_into().expect("8 bytes"))
}

/// How often a decoder without a picture to build on asks for a keyframe.
const KEYFRAME_ASK: Duration = Duration::from_millis(500);

/// What one decode gave.
pub(crate) enum Decoded {
    Picture,
    Nothing,
    Failed,
}

/// Which frames to decode and when to ask for a keyframe. A decoder with no
/// reference picture (a new stream, or after a failed decode) skips P-frames
/// until a keyframe: each would fail again, and rebuilding the hardware
/// session for each stalls this thread. It asks at most every KEYFRAME_ASK,
/// since every request makes the agent send one more keyframe.
#[derive(Default)]
pub(crate) struct KeyframeGate {
    decodable: bool,
    asked: Option<Instant>,
}

impl KeyframeGate {
    /// (decode it, ask for a keyframe) for a frame that came at `now`.
    pub(crate) fn frame(&mut self, key: bool, now: Instant) -> (bool, bool) {
        if self.decodable || key {
            return (true, false);
        }
        (false, self.ask(now))
    }

    /// After decoding a frame: whether to ask for a keyframe.
    pub(crate) fn result(&mut self, got: Decoded, now: Instant) -> bool {
        match got {
            Decoded::Picture => {
                self.decodable = true;
                self.asked = None;
                false
            }
            Decoded::Nothing if self.decodable => false,
            Decoded::Nothing => self.ask(now),
            Decoded::Failed => {
                self.decodable = false;
                self.ask(now)
            }
        }
    }

    fn ask(&mut self, now: Instant) -> bool {
        if self.asked.is_some_and(|at| now.saturating_duration_since(at) < KEYFRAME_ASK) {
            return false;
        }
        self.asked = Some(now);
        true
    }
}

/// INFO: the codec and the stream size, or why the session cannot go on.
fn parse_info(body: &[u8]) -> std::result::Result<(Codec, &'static str, usize, usize), &'static str> {
    let v: serde_json::Value = serde_json::from_slice(body).unwrap_or_default();
    if v["proto"].as_u64() != Some(PROTO) {
        return Err("rexdesk-agent there is a different version: run scripts/install-agent.sh");
    }
    let codec = match v["codec"].as_str() {
        Some("hevc") => (Codec::Hevc, "hevc"),
        Some("h264") => (Codec::H264, "h264"),
        _ => return Err("rexdesk-agent sent an unknown codec"),
    };
    // A size below 2 would break the mouse mapping; the agent sends even sizes of 2 or more.
    let side = |k: &str| v[k].as_u64().filter(|n| (2..=16384).contains(n)).map(|n| n as usize);
    match (side("width"), side("height")) {
        (Some(w), Some(h)) => Ok((codec.0, codec.1, w, h)),
        _ => Err("rexdesk-agent sent a bad stream size"),
    }
}

/// Reads the agent: stream info, frames (decoded here), clock pings, errors.
fn reader(mut s: UnixStream, shared: Arc<Mutex<Shared>>, clock: Clock) {
    let mut dec: Option<Decoder> = None;
    let mut gate = KeyframeGate::default();
    let wake = shared.lock().unwrap().wake.clone();
    let notify = || {
        if let Some(w) = &wake {
            let _ = w.send(Wake::Frame);
        }
    };
    while let Some((kind, body)) = read_msg(&mut s) {
        let arrived = clock.now();
        match kind {
            INFO => match parse_info(&body) {
                Ok((codec, codec_name, w, h)) => {
                    dec = Some(Decoder::new(codec));
                    gate = KeyframeGate::default();
                    let mut sh = shared.lock().unwrap();
                    sh.stream_size = Some((w, h));
                    sh.codec = codec_name.to_string();
                }
                Err(why) => {
                    shared.lock().unwrap().fatal = Some(why.into());
                    break;
                }
            },
            // [u8 keyframe][u64 captured][u64 encoded][Annex B]
            FRAME if body.len() > 17 => {
                let Some(d) = dec.as_mut() else { continue };
                // The keyframe the request brings is sent by the main loop: one
                // writer, so messages never interleave.
                let (go, mut ask) = gate.frame(body[0] != 0, Instant::now());
                if go {
                    let nals = annexb::split(&body[17..]);
                    let got = match d.decode(&nals) {
                        Ok(Some(f)) => {
                            let stamp = Stamp { captured: be_u64(&body[1..]), encoded: be_u64(&body[9..]), arrived, decoded: clock.now() };
                            shared.lock().unwrap().newest = Some((f, stamp));
                            Decoded::Picture
                        }
                        Ok(None) => Decoded::Nothing,
                        Err(_) => Decoded::Failed,
                    };
                    ask = gate.result(got, Instant::now());
                }
                if ask {
                    shared.lock().unwrap().want_keyframe = true;
                }
            }
            // [u64 our ping time][u64 agent time when it read the ping]
            PONG if body.len() == 16 => {
                shared.lock().unwrap().offset.add(be_u64(&body), be_u64(&body[8..]), arrived);
                continue;
            }
            ERROR => {
                if let Some(m) = agent_message(&body) {
                    shared.lock().unwrap().messages.push(m);
                }
            }
            _ => continue,
        }
        notify();
    }
    shared.lock().unwrap().closed = true;
    notify();
}

#[derive(Default)]
struct Held {
    keys: BTreeSet<u16>,
    buttons: BTreeSet<u8>,
    with_cmd: BTreeSet<u16>,
    /// Modifiers we pressed for a key whose event carried them while the
    /// modifier key itself never came (a Cmd shortcut Rex hands over from its
    /// keymap); let go with that key.
    synthetic: Vec<u16>,
    /// This Mac's clipboard as last seen (its change count), so Cmd+V sends it
    /// over only when something was copied here since, even the same text again.
    clipboard: Option<isize>,
    /// Option+Tab or Option+Space turned Option into Cmd there (until Option comes up).
    switcher: bool,
    /// Something to say on the status line.
    note: Option<String>,
}

impl Held {
    fn release_all(&mut self, s: &mut UnixStream) {
        for k in std::mem::take(&mut self.keys) {
            let _ = send(s, KEY, &[(k >> 8) as u8, k as u8, 0]);
        }
        for b in std::mem::take(&mut self.buttons) {
            let _ = send(s, BUTTON, &[b, 0]);
        }
        self.with_cmd.clear();
        self.synthetic.clear();
        self.switcher = false;
    }
}

/// Before Cmd+V there: what was copied here since the last time goes over
/// first, so Cmd+V pastes it; otherwise the host's own clipboard stays (copy and
/// paste within the host). One way only: nothing from the host's clipboard
/// comes back to this Mac. A concealed copy (a password) stays here: it would
/// outlive this Mac's clearing of it on the host's clipboard.
fn sync_clipboard(s: &mut UnixStream, held: &mut Held, read: &dyn Fn() -> Option<clipboard::Clip>) {
    let Some(clip) = read() else { return };
    if held.clipboard == Some(clip.count) {
        return;
    }
    held.clipboard = Some(clip.count);
    if clip.concealed {
        held.note = Some("concealed clipboard not sent (Edit > Paste types it)".into());
        return;
    }
    let Some(text) = clip.text else { return };
    if text.len() > MAX_TEXT {
        held.note = Some(format!("clipboard not sent: over {} KiB", MAX_TEXT >> 10));
        return;
    }
    let _ = send(s, CLIPBOARD, &text);
}

enum Flow {
    Go,
    Quit,
}

fn key(s: &mut UnixStream, held: &mut Held, code: u16, down: bool) {
    if down {
        held.keys.insert(code);
    } else {
        held.keys.remove(&code);
        held.with_cmd.remove(&code);
    }
    let _ = send(s, KEY, &[(code >> 8) as u8, code as u8, down as u8]);
}

/// One key event to the agent. `on_paste` runs before Cmd+V goes over.
fn key_event(
    name: &str,
    mods: &[&str],
    kind: KeyKind,
    s: &mut UnixStream,
    held: &mut Held,
    on_paste: fn(&mut UnixStream, &mut Held),
) -> Flow {
    let chord = mods.contains(&"ctrl") && mods.contains(&"alt") && mods.contains(&"shift");
    if chord && kind == KeyKind::Press && name == "q" {
        return Flow::Quit;
    }
    let Some(code) = keys::mac_vk(name) else { return Flow::Go };
    let modifier = MODIFIERS.iter().any(|(_, l, r)| name == *l || name == *r);
    if kind == KeyKind::Repeat {
        // macOS repeats only keys it reads from hardware, never posted ones:
        // this Mac's repeats are the host's.
        if !modifier && held.keys.contains(&code) {
            let _ = send(s, KEY, &[(code >> 8) as u8, code as u8, KEY_REPEAT]);
        }
        return Flow::Go;
    }
    let down = kind == KeyKind::Press;
    let cmd = keys::mac_vk("left_super").expect("cmd");
    let alts = [keys::mac_vk("left_alt").expect("alt"), keys::mac_vk("right_alt").expect("alt")];
    // Option+Tab and Option+Space here are Cmd+Tab (the app switcher) and
    // Cmd+Space (Spotlight) there, keys macOS keeps on this Mac: at the first Tab
    // or Space, Option there turns into Cmd, held until Option comes up here,
    // which picks the app as letting go of Cmd does.
    if matches!(name, "tab" | "space") && down && mods.contains(&"alt") && !mods.contains(&"super") {
        if !held.switcher {
            for a in alts {
                if held.keys.contains(&a) {
                    key(s, held, a, false);
                }
            }
            key(s, held, cmd, true);
            held.switcher = true;
        }
        key(s, held, code, true);
        return Flow::Go;
    }
    if held.switcher && !down && alts.contains(&code) {
        held.switcher = false;
        key(s, held, cmd, false);
        return Flow::Go;
    }
    if down && !modifier {
        if name == "v" && mods.contains(&"super") {
            on_paste(s, held);
        }
        for (m, l, r) in MODIFIERS {
            let (lc, rc) = (keys::mac_vk(l).expect("modifier"), keys::mac_vk(r).expect("modifier"));
            // While it stands in, Option is the Cmd already held there.
            let stands_in = held.switcher && m == "alt";
            if mods.contains(&m) && !stands_in && !held.keys.contains(&lc) && !held.keys.contains(&rc) {
                key(s, held, lc, true);
                held.synthetic.push(lc);
            }
        }
        if mods.contains(&"super") {
            held.with_cmd.insert(code);
        }
    }
    key(s, held, code, down);
    if !down && !modifier {
        for k in std::mem::take(&mut held.synthetic).into_iter().rev() {
            key(s, held, k, false);
        }
    }
    if !down && matches!(name, "left_super" | "right_super") {
        // A key pressed with Cmd may never report its release.
        for k in std::mem::take(&mut held.with_cmd) {
            if held.keys.contains(&k) {
                key(s, held, k, false);
            }
        }
    }
    Flow::Go
}

fn send_input(tok: &Token, screen: &Screen, stream: Option<(usize, usize)>, s: &mut UnixStream, held: &mut Held) -> Flow {
    if let Token::Paste(bytes) = tok {
        // Edit > Paste (bracketed paste) brings this Mac's clipboard: type it there, with no key held.
        held.release_all(s);
        let text = String::from_utf8_lossy(bytes).replace("\r\n", "\n");
        if text.len() > MAX_TEXT {
            held.note = Some(format!("paste not typed: over {} KiB", MAX_TEXT >> 10));
            return Flow::Go;
        }
        let _ = send(s, TEXT, text.as_bytes());
        return Flow::Go;
    }
    match events::decode(tok) {
        Event::Key { name, mods, kind, .. } => {
            return key_event(&name, &mods, kind, s, held, |s, held| sync_clipboard(s, held, &clipboard::read));
        }
        Event::Mouse { button, action, x, y, .. } => {
            let Some((sw, sh)) = stream else { return Flow::Go };
            if let Some((px, py)) = screen.to_stream(x, y, sw, sh) {
                let mut m = px.to_be_bytes().to_vec();
                m.extend_from_slice(&py.to_be_bytes());
                let _ = send(s, MOVE, &m);
            }
            let b = match button.as_str() {
                "left" => 0,
                "right" => 1,
                "middle" => 2,
                "wheel_up" | "wheel_down" | "wheel_left" | "wheel_right" if action == "press" => {
                    // Pixel scrolling: about three lines a notch.
                    let (mut dy, mut dx): (i32, i32) = match button.as_str() {
                        "wheel_up" => (40, 0),
                        "wheel_down" => (-40, 0),
                        "wheel_left" => (0, 40),
                        _ => (0, -40),
                    };
                    // Scrolls posted there come out reversed against this Mac's natural
                    // scrolling: right for a wheel, wrong for a trackpad, whose are turned
                    // back. Rex reports both alike; scroll_source tells them apart.
                    if scroll_source::device() == Some(Device::Trackpad) {
                        (dy, dx) = (-dy, -dx);
                    }
                    let mut m = dy.to_be_bytes().to_vec();
                    m.extend_from_slice(&dx.to_be_bytes());
                    let _ = send(s, SCROLL, &m);
                    return Flow::Go;
                }
                _ => return Flow::Go,
            };
            match action {
                "press" => {
                    held.buttons.insert(b);
                    let _ = send(s, BUTTON, &[b, 1]);
                }
                "release" => {
                    held.buttons.remove(&b);
                    let _ = send(s, BUTTON, &[b, 0]);
                }
                _ => {}
            }
        }
        Event::Focus(false) => held.release_all(s),
        _ => {}
    }
    Flow::Go
}

/// How long an agent message counts as the reason for the close that follows:
/// when it says why it stops, it closes at once.
const CLOSE_REASON_WINDOW: Duration = Duration::from_secs(3);

/// Why the session ended: the agent's last message when it came just before
/// the close, not an old warning from the start of a long session.
fn close_reason(last: Option<(String, Instant)>, now: Instant) -> String {
    match last {
        Some((m, at)) if now.saturating_duration_since(at) < CLOSE_REASON_WINDOW => m,
        _ => "the agent closed the connection".into(),
    }
}

/// The status line: stream, fps, latency, then a fresh note (for 5 s) or the way out.
fn status_line(
    name: &str,
    stream: Option<(usize, usize)>,
    codec: &str,
    shown: usize,
    lat_ms: Option<f64>,
    note: &Option<(String, Instant)>,
) -> String {
    let tail = match note {
        Some((n, at)) if at.elapsed() < Duration::from_secs(5) => n.clone(),
        _ => "ctrl+opt+shift+q disconnects".to_string(),
    };
    let Some((sw, sh)) = stream else { return format!(" {name}   {tail}") };
    let lat = lat_ms.map(|l| format!("  {l:.0} ms")).unwrap_or_default();
    format!(" {name}  {sw}x{sh} {}  {shown} fps{lat}   {tail}", codec.to_uppercase())
}

fn hello(w: usize, h: usize, fps: u32, bitrate: u32) -> Vec<u8> {
    serde_json::json!({ "width": w, "height": h, "fps": fps, "bitrate_kbps": bitrate }).to_string().into_bytes()
}

/// `rexdesk connect <agent host>`. `REXDESK_AGENT_SOCKET` skips the tunnel and
/// connects to a local agent (testing on this Mac).
pub fn run(name: &str, hc: &HostConfig, mode: Option<(usize, usize)>, fps: Option<u32>) -> Result<()> {
    catch_signals();
    open_log();
    let local = std::env::var_os("REXDESK_AGENT_SOCKET").map(PathBuf::from);
    let key = load_key()?;
    if key.is_none() && local.is_none() {
        return Err(format!("{name} needs the agent key: `rexdesk agent-key new` makes one, or set {KEY_ENV}").into());
    }
    let tunnel = match &local {
        Some(_) => None,
        None => {
            let server = hc.rex_server.as_deref().ok_or_else(|| format!("{name} has no rex_server in the config"))?;
            Some(Tunnel::open(server, &hc.socket)?)
        }
    };
    let path: &Path = local.as_deref().unwrap_or_else(|| tunnel.as_ref().map(|t| t.local.as_path()).expect("tunnel"));
    let mut sock =
        UnixStream::connect(path).map_err(|e| format!("{name}: no agent answers ({e}); install it with scripts/install-agent.sh"))?;
    authenticate(&mut sock, key.as_ref()).map_err(|e| format!("{name}: {e}"))?;
    log(&format!("{name}: connected to the agent"));
    let mut screen = Screen::open(MODES_ON, MODES_OFF)?;
    let res = session(name, hc, mode, fps, &mut screen, &mut sock);
    screen.close();
    drop(tunnel);
    res
}

fn session(
    name: &str,
    hc: &HostConfig,
    mode: Option<(usize, usize)>,
    fps: Option<u32>,
    screen: &mut Screen,
    sock: &mut UnixStream,
) -> Result<()> {
    let fps = fps.unwrap_or(hc.fps);
    let (pw, ph) = screen.pane_pixels();
    let mut asked = mode.unwrap_or_else(|| stream_mode(pw, ph));
    send(sock, HELLO, &hello(asked.0, asked.1, fps, hc.bitrate_kbps))?;
    screen.show_message(&format!("connecting to {name}..."));
    let clock = Clock::start();
    let shared = Arc::new(Mutex::new(Shared { wake: Some(screen.waker()), ..Shared::default() }));
    let rd = {
        let s = sock.try_clone()?;
        let sh = shared.clone();
        std::thread::spawn(move || reader(s, sh, clock))
    };
    scroll_source::start();
    let mut held = Held { clipboard: clipboard::change_count(), ..Held::default() };
    let mut last_status = Instant::now() - Duration::from_secs(1);
    let mut last_resize_check = Instant::now();
    let mut last_ping = Instant::now() - Duration::from_secs(1);
    // The status line shows the last second's median, the log every 10 s.
    let (mut recent, mut logged) = (Window::default(), Window::default());
    let (mut recent_since, mut logged_since) = (Instant::now(), Instant::now());
    let mut lat_ms: Option<f64> = None;
    let mut note: Option<(String, Instant)> = None;
    let mut last_message: Option<(String, Instant)> = None;
    let mut result = Ok(());
    'main: loop {
        let stream = shared.lock().unwrap().stream_size;
        // The reader wakes this as soon as a frame is decoded; the wait only
        // paces the pings and checks below.
        for tok in screen.poll(Duration::from_millis(20)) {
            if let Flow::Quit = send_input(&tok, screen, stream, sock, &mut held) {
                break 'main;
            }
        }
        if SIGNALLED.load(Ordering::SeqCst) || screen.input_closed {
            break;
        }
        let (closed, messages, fatal) = {
            let mut sh = shared.lock().unwrap();
            (sh.closed, std::mem::take(&mut sh.messages), sh.fatal.take())
        };
        let mut news = !messages.is_empty();
        for m in messages {
            log(&format!("{name}: {m}"));
            if stream.is_none() {
                screen.show_message(&m);
            }
            note = Some((m.clone(), Instant::now()));
            last_message = Some((m, Instant::now()));
        }
        if let Some(f) = fatal {
            result = Err(format!("{name}: {f}").into());
            break;
        }
        if closed {
            result = Err(format!("{name}: {}", close_reason(last_message.take(), Instant::now())).into());
            break;
        }
        if std::mem::take(&mut shared.lock().unwrap().want_keyframe) {
            let _ = send(sock, KEYFRAME, &[]);
        }
        if let Some(n) = held.note.take() {
            log(&format!("{name}: {n}"));
            note = Some((n, Instant::now()));
            news = true;
        }
        if news {
            // Now, not with the next frame: none may come (a stopped capture,
            // a still screen), and the next status rebuild keeps it for 5 s.
            let (codec, shown) = (shared.lock().unwrap().codec.clone(), screen.fps());
            screen.set_status(status_line(name, stream, &codec, shown, lat_ms, &note));
            screen.draw_status();
        }
        if last_ping.elapsed() >= Duration::from_millis(500) {
            last_ping = Instant::now();
            let _ = send(sock, PING, &clock.now().to_be_bytes());
        }
        // A pane resize (when the size was not given): ask for the new size.
        if mode.is_none() && last_resize_check.elapsed() > Duration::from_secs(1) {
            last_resize_check = Instant::now();
            let (pw, ph) = screen.pane_pixels();
            let want = stream_mode(pw, ph);
            if want != asked {
                asked = want;
                let _ = send(sock, RESIZE, &hello(want.0, want.1, fps, hc.bitrate_kbps));
            }
        }
        if !screen.ready() {
            continue;
        }
        let Some((frame, stamp)) = shared.lock().unwrap().newest.take() else { continue };
        if last_status.elapsed() > Duration::from_millis(250) {
            let (codec, shown) = (shared.lock().unwrap().codec.clone(), screen.fps());
            screen.set_status(status_line(name, stream, &codec, shown, lat_ms, &note));
            last_status = Instant::now();
        }
        match screen.present(&frame) {
            Ok(true) => {
                let shown = clock.now();
                let best = shared.lock().unwrap().offset.best();
                if let Some(s) = best.and_then(|(off, _)| stamp.sample(shown, off, screen.ack_ms())) {
                    recent.push(s);
                    logged.push(s);
                }
            }
            Ok(false) => {}
            Err(e) => {
                result = Err(e);
                break;
            }
        }
        if recent_since.elapsed() >= Duration::from_secs(1) {
            lat_ms = recent.median_total().or(lat_ms);
            recent.clear();
            recent_since = Instant::now();
        }
        if logged_since.elapsed() >= Duration::from_secs(10) {
            if let Some(r) = logged.report() {
                let rtt = shared.lock().unwrap().offset.best().map(|b| b.1 as f64 / 1e6).unwrap_or(f64::NAN);
                log(&format!("{name}: {r} (clock offset good to +-{:.1} ms, ping {rtt:.1} ms)", rtt / 2.0));
            }
            logged.clear();
            logged_since = Instant::now();
        }
    }
    held.release_all(sock);
    let _ = sock.shutdown(std::net::Shutdown::Both);
    let _ = rd.join();
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A stand-in forward: its command line names `dir`, as rex forward's does.
    fn fake_forward(dir: &Path) -> Child {
        std::fs::create_dir_all(dir).unwrap();
        let c = Command::new("/usr/bin/perl").args(["-e", "sleep 30"]).arg(dir).spawn().unwrap();
        std::fs::write(dir.join("forward.pid"), c.id().to_string()).unwrap();
        c
    }

    #[test]
    fn stops_only_forwards_of_dead_rexdesks() {
        let base = std::env::temp_dir().join(format!("rexdesk-sweep-test-{}", std::process::id()));
        let mut gone = Command::new("/usr/bin/true").spawn().unwrap();
        let dead = gone.id();
        gone.wait().unwrap();
        let dead_dir = base.join(format!("rexdesk-{dead}"));
        let live_dir = base.join(format!("rexdesk-{}", std::process::id()));
        let mut orphan = fake_forward(&dead_dir);
        let mut ours = fake_forward(&live_dir);
        stop_dead_forwards(&base);
        let until = Instant::now() + Duration::from_secs(3);
        while matches!(orphan.try_wait(), Ok(None)) && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(20));
        }
        let orphan_stopped = orphan.try_wait().unwrap().is_some();
        let ours_running = ours.try_wait().unwrap().is_none();
        let _ = orphan.kill();
        let _ = ours.kill();
        let _ = (orphan.wait(), ours.wait());
        let dirs = (dead_dir.exists(), live_dir.exists());
        let _ = std::fs::remove_dir_all(&base);
        assert!(orphan_stopped && ours_running);
        assert_eq!(dirs, (false, true));
    }

    #[test]
    fn frames_messages() {
        let (mut a, mut b) = UnixStream::pair().unwrap();
        send(&mut a, KEY, &[0, 0x37, 1]).unwrap();
        send(&mut a, TEXT, "ą".as_bytes()).unwrap();
        assert_eq!(read_msg(&mut b), Some((KEY, vec![0, 0x37, 1])));
        assert_eq!(read_msg(&mut b), Some((TEXT, "ą".as_bytes().to_vec())));
        drop(a);
        assert_eq!(read_msg(&mut b), None);
    }

    /// Every message sent so far, (kind, body).
    fn sent(b: &mut UnixStream) -> Vec<(u8, Vec<u8>)> {
        b.set_nonblocking(true).unwrap();
        let mut out = Vec::new();
        while let Some(m) = read_msg(b) {
            out.push(m);
        }
        out
    }

    fn keys_sent(b: &mut UnixStream) -> Vec<(u16, u8)> {
        sent(b)
            .into_iter()
            .map(|(kind, body)| {
                assert_eq!(kind, KEY);
                (u16::from_be_bytes([body[0], body[1]]), body[2])
            })
            .collect()
    }

    /// Feeds raw terminal input through the parser into key_event.
    fn feed(bytes: &[u8], a: &mut UnixStream, held: &mut Held) {
        feed_with(bytes, a, held, |_, _| {});
    }

    fn feed_with(bytes: &[u8], a: &mut UnixStream, held: &mut Held, on_paste: fn(&mut UnixStream, &mut Held)) {
        for tok in crate::term::input::Parser::default().feed(bytes) {
            if let Event::Key { name, mods, kind, .. } = events::decode(&tok) {
                key_event(&name, &mods, kind, a, held, on_paste);
            }
        }
    }

    #[test]
    fn cmd_v_sends_clipboard_first() {
        // The agent sets its clipboard before it posts the Cmd+V that follows.
        let (mut a, mut b) = UnixStream::pair().unwrap();
        let mut held = Held::default();
        feed_with(b"\x1b[118;9u\x1b[118;9:3u", &mut a, &mut held, |s, _| {
            send(s, CLIPBOARD, b"x").unwrap();
        });
        let key = |code: u8, down: u8| (KEY, vec![0, code, down]);
        assert_eq!(sent(&mut b), vec![(CLIPBOARD, b"x".to_vec()), key(0x37, 1), key(0x09, 1), key(0x09, 0), key(0x37, 0)]);
    }

    fn clip(count: isize, concealed: bool, text: &[u8]) -> Option<clipboard::Clip> {
        Some(clipboard::Clip { count, concealed, text: (!text.is_empty()).then(|| text.to_vec()) })
    }

    #[test]
    fn clipboard_goes_over_once_per_copy() {
        let (mut a, mut b) = UnixStream::pair().unwrap();
        let mut held = Held { clipboard: Some(4), ..Held::default() };
        // Nothing copied here since the session began: the host's own clipboard stays.
        sync_clipboard(&mut a, &mut held, &|| clip(4, false, b"foo"));
        assert!(sent(&mut b).is_empty());
        sync_clipboard(&mut a, &mut held, &|| clip(5, false, b"foo"));
        assert_eq!(sent(&mut b), vec![(CLIPBOARD, b"foo".to_vec())]);
        sync_clipboard(&mut a, &mut held, &|| clip(5, false, b"foo"));
        assert!(sent(&mut b).is_empty());
        // The same text copied again here goes again (the host may have copied something else since).
        sync_clipboard(&mut a, &mut held, &|| clip(6, false, b"foo"));
        assert_eq!(sent(&mut b), vec![(CLIPBOARD, b"foo".to_vec())]);
        assert!(held.note.is_none());
    }

    #[test]
    fn concealed_clipboard_stays_here() {
        let (mut a, mut b) = UnixStream::pair().unwrap();
        let mut held = Held { clipboard: Some(1), ..Held::default() };
        sync_clipboard(&mut a, &mut held, &|| clip(2, true, b""));
        assert!(sent(&mut b).is_empty());
        assert!(held.note.take().is_some_and(|n| n.contains("concealed")));
        // Asked again with nothing new: no second note.
        sync_clipboard(&mut a, &mut held, &|| clip(2, true, b""));
        assert!(held.note.is_none());
    }

    #[test]
    fn oversize_clipboard_is_not_sent() {
        let (mut a, mut b) = UnixStream::pair().unwrap();
        let mut held = Held::default();
        let big = vec![b'a'; MAX_TEXT + 1];
        sync_clipboard(&mut a, &mut held, &|| clip(1, false, &big));
        assert!(sent(&mut b).is_empty());
        assert!(held.note.is_some_and(|n| n.contains("KiB")));
    }

    /// Runs reader() over what `msgs` sends, to the end of the stream.
    fn read_all(msgs: &[(u8, &[u8])]) -> Shared {
        let (a, mut b) = UnixStream::pair().unwrap();
        for (kind, body) in msgs {
            send(&mut b, *kind, body).unwrap();
        }
        drop(b);
        let shared = Arc::new(Mutex::new(Shared::default()));
        reader(a, shared.clone(), Clock::start());
        Arc::try_unwrap(shared).ok().unwrap().into_inner().unwrap()
    }

    #[test]
    fn reader_keeps_every_error() {
        let sh = read_all(&[
            (ERROR, br#"{"message":"no Screen Recording permission"}"#),
            (ERROR, br#"{"message":"cannot post mouse and keyboard events"}"#),
        ]);
        assert_eq!(sh.messages, vec!["no Screen Recording permission", "cannot post mouse and keyboard events"]);
        assert!(sh.closed);
    }

    #[test]
    fn agent_text_reaches_the_pane_without_escapes() {
        let sh = read_all(&[(ERROR, br#"{"message":"a\u001b]52;c;eA==\u0007b"}"#)]);
        assert_eq!(sh.messages, vec!["a]52;c;eA==b"]);
        assert!(!sh.messages[0].chars().any(char::is_control));
    }

    #[test]
    fn bad_info_ends_the_session() {
        for info in [
            &br#"{"proto":3,"codec":"evil","width":100,"height":100}"#[..],
            br#"{"proto":3,"codec":"hevc"}"#,
            br#"{"proto":3,"codec":"hevc","width":0,"height":100}"#,
            br#"{"proto":2,"codec":"hevc","width":100,"height":100}"#,
        ] {
            let sh = read_all(&[(INFO, info)]);
            assert!(sh.fatal.is_some() && sh.stream_size.is_none(), "{}", String::from_utf8_lossy(info));
        }
        let sh = read_all(&[(INFO, br#"{"proto":3,"codec":"h264","width":1210,"height":1732}"#)]);
        assert_eq!((sh.fatal, sh.stream_size, sh.codec.as_str()), (None, Some((1210, 1732)), "h264"));
    }

    #[test]
    fn keyframe_gate_waits_for_a_keyframe() {
        let t = Instant::now();
        let ms = |n: u64| t + Duration::from_millis(n);
        let mut g = KeyframeGate::default();
        // P-frames before the first keyframe: not decoded, one request per 500 ms.
        assert_eq!(g.frame(false, ms(0)), (false, true));
        assert_eq!(g.frame(false, ms(16)), (false, false));
        assert_eq!(g.frame(false, ms(499)), (false, false));
        assert_eq!(g.frame(false, ms(500)), (false, true));
        assert_eq!(g.frame(true, ms(520)), (true, false));
        assert!(!g.result(Decoded::Picture, ms(530)));
        assert_eq!(g.frame(false, ms(540)), (true, false));
        assert!(!g.result(Decoded::Picture, ms(541)));
        // A failed decode asks once, and the frames after it wait for the keyframe.
        assert!(g.result(Decoded::Failed, ms(560)));
        assert_eq!(g.frame(false, ms(576)), (false, false));
        assert_eq!(g.frame(false, ms(592)), (false, false));
        assert_eq!(g.frame(true, ms(700)), (true, false));
        assert!(!g.result(Decoded::Picture, ms(701)));
        assert_eq!(g.frame(false, ms(716)), (true, false));
        // A keyframe that gives nothing yet asks again, within the same limit.
        let mut g = KeyframeGate::default();
        assert_eq!(g.frame(true, ms(0)), (true, false));
        assert!(g.result(Decoded::Nothing, ms(1)));
        assert!(!g.result(Decoded::Nothing, ms(2)));
    }

    #[test]
    fn close_reason_is_a_fresh_message_only() {
        let now = Instant::now() + Duration::from_secs(60);
        let msg = |age: u64| Some(("capture stopped".to_string(), now - Duration::from_secs(age)));
        assert_eq!(close_reason(msg(0), now), "capture stopped");
        assert_eq!(close_reason(msg(10), now), "the agent closed the connection");
        assert_eq!(close_reason(None, now), "the agent closed the connection");
    }

    #[test]
    fn rex_handed_cmd_shortcut_holds_cmd_for_it() {
        // What rex/rexdesk.lua's rexdesk_key writes for cmd+w: press and release, no Cmd key events.
        let (mut a, mut b) = UnixStream::pair().unwrap();
        let mut held = Held::default();
        feed(b"\x1b[119;9u\x1b[119;9:3u", &mut a, &mut held);
        assert_eq!(keys_sent(&mut b), vec![(0x37, 1), (0x0D, 1), (0x0D, 0), (0x37, 0)]);
        assert!(held.keys.is_empty());
    }

    #[test]
    fn real_cmd_is_not_doubled() {
        let (mut a, mut b) = UnixStream::pair().unwrap();
        let mut held = Held::default();
        // left_super down, w down, w up, left_super up
        feed(b"\x1b[57444;9u\x1b[119;9u\x1b[119;9:3u\x1b[57444;1:3u", &mut a, &mut held);
        assert_eq!(keys_sent(&mut b), vec![(0x37, 1), (0x0D, 1), (0x0D, 0), (0x37, 0)]);
    }

    #[test]
    fn shifted_arrow_from_rex() {
        let (mut a, mut b) = UnixStream::pair().unwrap();
        let mut held = Held::default();
        feed(b"\x1b[1;10D\x1b[1;10:3D", &mut a, &mut held);
        assert_eq!(keys_sent(&mut b), vec![(0x37, 1), (0x38, 1), (0x7B, 1), (0x7B, 0), (0x38, 0), (0x37, 0)]);
    }

    #[test]
    fn held_key_repeats_there() {
        let (mut a, mut b) = UnixStream::pair().unwrap();
        let mut held = Held::default();
        // backspace down, two repeats, up; a repeat of a key not held goes nowhere
        feed(b"\x1b[127u\x1b[127;1:2u\x1b[127;1:2u\x1b[127;1:3u\x1b[127;1:2u", &mut a, &mut held);
        assert_eq!(keys_sent(&mut b), vec![(0x33, 1), (0x33, 2), (0x33, 2), (0x33, 0)]);
    }

    #[test]
    fn option_tab_is_the_app_switcher_there() {
        let (mut a, mut b) = UnixStream::pair().unwrap();
        let mut held = Held::default();
        // Option down, Tab, Tab, Shift+Tab back, Option up
        feed(
            b"\x1b[57443;3u\x1b[9;3u\x1b[9;3:3u\x1b[9;3u\x1b[9;3:3u\x1b[57441;4u\x1b[9;4u\x1b[9;4:3u\x1b[57441;3:3u\x1b[57443;1:3u",
            &mut a,
            &mut held,
        );
        let (opt, cmd, tab, shift) = (0x3A, 0x37, 0x30, 0x38);
        assert_eq!(
            keys_sent(&mut b),
            vec![
                (opt, 1),
                (opt, 0),
                (cmd, 1),
                (tab, 1),
                (tab, 0),
                (tab, 1),
                (tab, 0),
                (shift, 1),
                (tab, 1),
                (tab, 0),
                (shift, 0),
                (cmd, 0)
            ]
        );
        assert!(held.keys.is_empty() && !held.switcher);
    }

    #[test]
    fn option_space_is_spotlight_there() {
        let (mut a, mut b) = UnixStream::pair().unwrap();
        let mut held = Held::default();
        feed(b"\x1b[57443;3u\x1b[32;3u\x1b[32;3:3u\x1b[57443;1:3u", &mut a, &mut held);
        assert_eq!(keys_sent(&mut b), vec![(0x3A, 1), (0x3A, 0), (0x37, 1), (0x31, 1), (0x31, 0), (0x37, 0)]);
    }

    #[test]
    fn auth_answers_the_challenge() {
        // Vector from `openssl dgst -sha256 -mac HMAC` over the same context and challenge,
        // with the dummy key 01 * 32 (not a secret).
        let want = "6efca5dc840c6937b3b092cbd37be4d8".to_string() + "8236121d54d6104266780db6d61d9621";
        let (mut a, mut b) = UnixStream::pair().unwrap();
        send(&mut b, CHALLENGE, &[2u8; 32]).unwrap();
        authenticate(&mut a, Some(&[1u8; 32])).unwrap();
        let (kind, mac) = read_msg(&mut b).unwrap();
        let hex: String = mac.iter().map(|x| format!("{x:02x}")).collect();
        assert_eq!((kind, hex), (AUTH, want));
    }

    #[test]
    fn auth_reports_agent_error() {
        let (mut a, mut b) = UnixStream::pair().unwrap();
        send(&mut b, ERROR, br#"{"message":"rexdesk-agent accepts only connections through Rex"}"#).unwrap();
        let e = authenticate(&mut a, Some(&[1u8; 32])).unwrap_err().to_string();
        assert!(e.contains("only connections through Rex") && !e.contains("different version"), "{e}");
    }

    #[test]
    fn old_agent_is_named() {
        let (mut a, mut b) = UnixStream::pair().unwrap();
        send(&mut b, INFO, b"{}").unwrap();
        let e = authenticate(&mut a, Some(&[1u8; 32])).unwrap_err().to_string();
        assert!(e.contains("different version"), "{e}");
    }

    #[test]
    fn keys_parse() {
        assert_eq!(parse_key(&"0a".repeat(32)), Some([10u8; 32]));
        assert_eq!(parse_key("0a"), None);
        assert_eq!(parse_key(&"zz".repeat(32)), None);
        let new = new_key().unwrap();
        assert_eq!(hex(&parse_key(&new).unwrap()), new);
    }

    #[test]
    fn the_key_comes_from_the_environment_then_the_store() {
        let m = crate::keychain::tests::Memory::default();
        assert_eq!(load_key_from(None, &m).unwrap(), None);
        m.set(KEY_ACCOUNT, &"0b".repeat(32)).unwrap();
        assert_eq!(load_key_from(None, &m).unwrap(), Some([11u8; 32]));
        assert_eq!(load_key_from(Some("0a".repeat(32)), &m).unwrap(), Some([10u8; 32]));
        // A bad value is an error, not a fall back to the store.
        assert!(load_key_from(Some("0a".into()), &m).is_err());
    }

    #[test]
    fn the_key_hash_is_of_the_hex_form() {
        // printf '0a%.0s' {1..32} | shasum -a 256 (a dummy key)
        assert_eq!(key_sha(&[10u8; 32]).unwrap(), "2db6b2a7b2fbb5fbf2ea7fcbacb5e1645fb6bf3c0d606ce5b88a23533b32d4b8");
    }

    #[test]
    fn hello_is_json() {
        let v: serde_json::Value = serde_json::from_slice(&hello(1210, 1732, 60, 20000)).unwrap();
        assert_eq!((v["width"].as_u64(), v["height"].as_u64(), v["fps"].as_u64()), (Some(1210), Some(1732), Some(60)));
    }
}
