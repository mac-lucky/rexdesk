//! Opening a media session on a cua Space. `cua sb view SPACE --json` gives the
//! cua daemon's viewer link: a loopback port and a viewer ticket (not the
//! Space's token; asked for 5 minutes and used at once). With the ticket, gRPC-web calls on that port reach
//! the Space's cua-spacesd, as the viewer page's own calls do:
//! SystemService.GetCapabilities (guest OS, displays) and
//! StreamService.OpenMedia (the media WebSocket's path). The daemon speaks
//! gRPC-web with binary protobuf only, so the few fields used are encoded by
//! hand; field numbers from cua/env/v1/{system,stream,common}.proto (the
//! descriptors are embedded in cua-spacesd).

use crate::Result;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// The daemon's viewer endpoint for one Space.
pub struct Viewer {
    /// `127.0.0.1:PORT`
    pub host: String,
    ticket: String,
}

/// The `cua` CLI: PATH first, then where its installer and mise put it (a Rex
/// pane may start without your shell's PATH).
pub fn cua_bin() -> String {
    find_cua().unwrap_or_else(|| "cua".into())
}

pub fn find_cua() -> Option<String> {
    let path = std::env::var_os("PATH").unwrap_or_default();
    let home = std::env::var_os("HOME").map(std::path::PathBuf::from).unwrap_or_default();
    std::env::split_paths(&path)
        .chain([home.join(".local/bin"), home.join(".local/share/mise/shims")])
        .map(|dir| dir.join("cua"))
        .find(|p| p.is_file())
        .map(|p| p.to_string_lossy().into_owned())
}

/// Runs `cmd` and returns its stdout, or its stderr as the error, or an error after `timeout`.
pub fn output_within(mut cmd: Command, timeout: Duration) -> Result<String> {
    let mut child = cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn()?;
    // Read both pipes on threads: a full pipe would stall the child.
    // A grandchild (cua starting its daemon) may keep a pipe open after cua
    // exits: the reads end by the same deadline as the child.
    let read = |mut r: Box<dyn Read + Send>| {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut s = String::new();
            let _ = r.read_to_string(&mut s);
            let _ = tx.send(s);
        });
        rx
    };
    let out_rx = read(Box::new(child.stdout.take().expect("piped")));
    let err_rx = read(Box::new(child.stderr.take().expect("piped")));
    let until = Instant::now() + timeout;
    let status = loop {
        if let Some(st) = child.try_wait()? {
            break st;
        }
        if Instant::now() > until {
            let _ = child.kill();
            let _ = child.wait();
            return Err("cua did not answer in time".into());
        }
        std::thread::sleep(Duration::from_millis(25));
    };
    let left = || until.saturating_duration_since(Instant::now()).max(Duration::from_millis(200));
    let out = out_rx.recv_timeout(left()).unwrap_or_default();
    let err = err_rx.recv_timeout(left()).unwrap_or_default();
    if status.success() { Ok(out) } else { Err(printable(err.trim()).into()) }
}

/// Text from outside, safe to show in the pane: no control characters.
pub fn printable(s: &str) -> String {
    s.chars().filter(|c| !c.is_control()).collect()
}

impl Viewer {
    /// A fresh viewer link for `space` (a sandbox ref such as `local:dev`).
    pub fn open(space: &str) -> Result<Viewer> {
        let mut c = Command::new(cua_bin());
        c.args(["sb", "view", space, "--no-open", "--json", "--ttl", "5m"]);
        let out = output_within(c, Duration::from_secs(30)).map_err(|e| format!("cua sb view {space}: {e}"))?;
        let v: serde_json::Value = serde_json::from_str(out.trim()).map_err(|_| format!("cua sb view {space}: no JSON link"))?;
        let url = v["url"].as_str().ok_or_else(|| format!("cua sb view {space}: no link"))?;
        Viewer::from_url(url).ok_or_else(|| {
            format!("{space} has no cua-spacesd viewer (a plain Lume VM without it is not streamable here; `cua sb view` opens its VNC)")
                .into()
        })
    }

    /// `http://127.0.0.1:PORT/viewer/#ticket=...&...`: loopback only, so the
    /// ticket never leaves this Mac.
    fn from_url(url: &str) -> Option<Viewer> {
        let rest = url.strip_prefix("http://")?;
        let host = rest.split(['/', '#', '?']).next()?;
        let (name, port) = host.rsplit_once(':')?;
        if !matches!(name, "127.0.0.1" | "localhost") || port.parse::<u16>().is_err() {
            return None;
        }
        // The media socket connects to a literal address.
        let host = format!("127.0.0.1:{port}");
        let frag = url.split_once('#')?.1;
        let ticket = frag.split('&').find_map(|kv| kv.strip_prefix("ticket="))?;
        let ticket = percent_decode(ticket);
        (!ticket.is_empty()).then_some(Viewer { host, ticket })
    }

    /// One unary gRPC-web call: the response message, or the call's error.
    fn call(&self, method: &str, msg: &[u8]) -> Result<Vec<u8>> {
        let mut s = TcpStream::connect(&self.host).map_err(|e| format!("the cua daemon at {} does not answer: {e}", self.host))?;
        s.set_read_timeout(Some(Duration::from_secs(15)))?;
        s.set_write_timeout(Some(Duration::from_secs(15)))?;
        let mut body = vec![0u8];
        body.extend_from_slice(&(msg.len() as u32).to_be_bytes());
        body.extend_from_slice(msg);
        let head = format!(
            "POST /cua.env.v1.{method} HTTP/1.1\r\nHost: {}\r\nContent-Type: application/grpc-web+proto\r\nX-Grpc-Web: 1\r\n\
             x-cua-env-authorization: Bearer {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            self.host,
            self.ticket,
            body.len()
        );
        s.write_all(head.as_bytes())?;
        s.write_all(&body)?;
        let mut raw = Vec::new();
        s.read_to_end(&mut raw)?;
        grpc_web_message(&raw).map_err(|e| format!("{method}: {e}").into())
    }

    pub fn capabilities(&self) -> Result<Caps> {
        Ok(parse_caps(&self.call("SystemService/GetCapabilities", &[])?)?)
    }

    pub fn open_media(&self, display_id: &str, max_dimension: u32, max_fps: u32) -> Result<Media> {
        let reply = self.call("StreamService/OpenMedia", &open_media_request(display_id, max_dimension, max_fps))?;
        let mut m = parse_open_media(&reply)?;
        m.ws_url = format!("ws://{}/{}", self.host, m.ws_url.trim_start_matches('/'));
        Ok(m)
    }
}

/// Whether `space` still runs, by `cua sb info`: Some(false) when it is
/// stopped, suspended or gone, None when cua does not answer (then the caller
/// keeps trying). A socket to a sandbox that stopped closes with no code.
pub fn running(space: &str) -> Option<bool> {
    let mut c = Command::new(cua_bin());
    c.args(["sb", "info", space, "--json"]);
    match output_within(c, Duration::from_secs(15)) {
        Ok(out) => {
            let v: serde_json::Value = serde_json::from_str(out.trim()).ok()?;
            Some(v["state"] == "running")
        }
        Err(e) if e.to_string().contains("not found") => Some(false),
        Err(_) => None,
    }
}

fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%'
            && i + 2 < b.len()
            && let Ok(v) = u8::from_str_radix(std::str::from_utf8(&b[i + 1..i + 3]).unwrap_or("x"), 16)
        {
            out.push(v);
            i += 3;
            continue;
        }
        out.push(if b[i] == b'+' { b' ' } else { b[i] });
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// The message in a gRPC-web HTTP response, or why there is none.
fn grpc_web_message(raw: &[u8]) -> std::result::Result<Vec<u8>, String> {
    let split = raw.windows(4).position(|w| w == b"\r\n\r\n").ok_or("no HTTP response")?;
    let head = String::from_utf8_lossy(&raw[..split]);
    let mut lines = head.split("\r\n");
    let status: u16 = lines.next().and_then(|l| l.split(' ').nth(1)).and_then(|c| c.parse().ok()).ok_or("bad HTTP status line")?;
    let headers: Vec<(String, String)> =
        lines.filter_map(|l| l.split_once(':')).map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_string())).collect();
    let header = |k: &str| headers.iter().find(|(n, _)| n == k).map(|(_, v)| v.as_str());
    let mut body = raw[split + 4..].to_vec();
    if header("transfer-encoding").is_some_and(|v| v.eq_ignore_ascii_case("chunked")) {
        body = dechunk(&body).ok_or("bad chunked body")?;
    }
    if let Some(code) = header("grpc-status").filter(|c| *c != "0") {
        return Err(grpc_error(code, header("grpc-message").unwrap_or("")));
    }
    if status != 200 {
        return Err(format!("HTTP {status} from the cua daemon (the viewer ticket may have expired)"));
    }
    let (mut data, mut i) = (None, 0);
    while i + 5 <= body.len() {
        let flag = body[i];
        let len = u32::from_be_bytes(body[i + 1..i + 5].try_into().expect("4 bytes")) as usize;
        let payload = body.get(i + 5..i + 5 + len).ok_or("truncated gRPC-web frame")?;
        if flag & 0x80 != 0 {
            let text = String::from_utf8_lossy(payload);
            let get = |k: &str| {
                text.split("\r\n").filter_map(|l| l.split_once(':')).find(|(n, _)| n.trim().eq_ignore_ascii_case(k)).map(|(_, v)| v.trim())
            };
            if let Some(code) = get("grpc-status").filter(|c| *c != "0") {
                return Err(grpc_error(code, get("grpc-message").unwrap_or("")));
            }
        } else if data.is_none() {
            data = Some(payload.to_vec());
        }
        i += 5 + len;
    }
    data.ok_or_else(|| "empty gRPC-web response".into())
}

fn grpc_error(code: &str, message: &str) -> String {
    let m = printable(&percent_decode(message));
    if m.is_empty() { format!("gRPC status {code}") } else { m }
}

fn dechunk(b: &[u8]) -> Option<Vec<u8>> {
    let (mut out, mut i) = (Vec::new(), 0);
    loop {
        let end = i + b.get(i..)?.windows(2).position(|w| w == b"\r\n")?;
        let size = usize::from_str_radix(std::str::from_utf8(&b[i..end]).ok()?.split(';').next()?.trim(), 16).ok()?;
        i = end + 2;
        if size == 0 {
            return Some(out);
        }
        out.extend_from_slice(b.get(i..i.checked_add(size)?)?);
        i = i.checked_add(size)?.checked_add(2)?;
    }
}

// --- protobuf, the few shapes used here ---

fn put_varint(out: &mut Vec<u8>, mut v: u64) {
    loop {
        let byte = (v & 0x7f) as u8;
        v >>= 7;
        if v == 0 {
            out.push(byte);
            return;
        }
        out.push(byte | 0x80);
    }
}

fn put_uint(out: &mut Vec<u8>, field: u32, v: u64) {
    put_varint(out, u64::from(field) << 3);
    put_varint(out, v);
}

fn put_bytes(out: &mut Vec<u8>, field: u32, b: &[u8]) {
    put_varint(out, u64::from(field) << 3 | 2);
    put_varint(out, b.len() as u64);
    out.extend_from_slice(b);
}

#[derive(Debug, PartialEq)]
enum Val<'a> {
    Int(u64),
    Bytes(&'a [u8]),
    Fixed,
}

fn get_varint(b: &[u8], i: &mut usize) -> Option<u64> {
    let mut v = 0u64;
    for shift in (0..64).step_by(7) {
        let c = *b.get(*i)?;
        *i += 1;
        v |= u64::from(c & 0x7f) << shift;
        if c < 0x80 {
            return Some(v);
        }
    }
    None
}

fn fields(b: &[u8]) -> std::result::Result<Vec<(u32, Val<'_>)>, &'static str> {
    let (mut out, mut i) = (Vec::new(), 0);
    while i < b.len() {
        let tag = get_varint(b, &mut i).ok_or("bad protobuf")?;
        let v = match tag & 7 {
            0 => Val::Int(get_varint(b, &mut i).ok_or("bad protobuf")?),
            2 => {
                let len = get_varint(b, &mut i).ok_or("bad protobuf")? as usize;
                let v = b.get(i..i.checked_add(len).ok_or("bad protobuf")?).ok_or("bad protobuf")?;
                i += len;
                Val::Bytes(v)
            }
            1 => {
                i += 8;
                Val::Fixed
            }
            5 => {
                i += 4;
                Val::Fixed
            }
            _ => return Err("bad protobuf"),
        };
        if i > b.len() {
            return Err("bad protobuf");
        }
        out.push(((tag >> 3) as u32, v));
    }
    Ok(out)
}

fn int(f: &[(u32, Val)], n: u32) -> Option<u64> {
    f.iter().rev().find_map(|(k, v)| match v {
        Val::Int(x) if *k == n => Some(*x),
        _ => None,
    })
}

fn bytes<'a>(f: &[(u32, Val<'a>)], n: u32) -> Option<&'a [u8]> {
    f.iter().rev().find_map(|(k, v)| match v {
        Val::Bytes(x) if *k == n => Some(*x),
        _ => None,
    })
}

fn string(f: &[(u32, Val)], n: u32) -> Option<String> {
    bytes(f, n).map(|b| String::from_utf8_lossy(b).into_owned())
}

/// OsFamily (system.proto).
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Os {
    Linux,
    Mac,
    Windows,
    Unknown,
}

#[derive(Debug, PartialEq)]
pub struct Caps {
    pub os: Os,
    /// The display to stream: the primary one, else the first.
    pub display_id: String,
}

/// GetCapabilitiesResponse: 4 os {1 family}, 9 displays {1 id, 3 primary}.
fn parse_caps(b: &[u8]) -> std::result::Result<Caps, &'static str> {
    let f = fields(b)?;
    let os = match bytes(&f, 4).map(fields).transpose()?.and_then(|o| int(&o, 1)) {
        Some(1) => Os::Linux,
        Some(2) => Os::Mac,
        Some(3) => Os::Windows,
        _ => Os::Unknown,
    };
    let mut displays = Vec::new();
    for (k, v) in &f {
        if let (9, Val::Bytes(d)) = (k, v) {
            let d = fields(d)?;
            displays.push((string(&d, 1).unwrap_or_default(), int(&d, 3) == Some(1)));
        }
    }
    let display_id = displays.iter().find(|d| d.1).or(displays.first()).map(|d| d.0.clone()).filter(|id| !id.is_empty());
    Ok(Caps { os, display_id: display_id.unwrap_or_else(|| "primary".into()) })
}

/// MediaCodec values we take: H264 and BGRA (PNG would need a decoder here).
pub const CODEC_H264: u64 = 1;
pub const CODEC_BGRA: u64 = 2;
/// SessionPolicy.
pub const POLICY_VIEW_ONLY: u64 = 1;
const POLICY_ALLOW_ACTIVATION: u64 = 3;
/// How long the media ticket is good for (the most the daemon gives).
pub const TICKET_TTL: Duration = Duration::from_secs(600);

/// OpenMediaRequest: 1 target {1 display_id}, 2 codecs (packed), 3 max_fps,
/// 4 max_dimension, 6 policy, 8 ticket_ttl {1 seconds}.
fn open_media_request(display_id: &str, max_dimension: u32, max_fps: u32) -> Vec<u8> {
    let mut target = Vec::new();
    put_bytes(&mut target, 1, display_id.as_bytes());
    let mut ttl = Vec::new();
    put_uint(&mut ttl, 1, TICKET_TTL.as_secs());
    let mut m = Vec::new();
    put_bytes(&mut m, 1, &target);
    put_bytes(&mut m, 2, &[CODEC_H264 as u8, CODEC_BGRA as u8]);
    put_uint(&mut m, 3, u64::from(max_fps));
    put_uint(&mut m, 4, u64::from(max_dimension));
    put_uint(&mut m, 6, POLICY_ALLOW_ACTIVATION);
    put_bytes(&mut m, 8, &ttl);
    m
}

#[derive(Debug, PartialEq)]
pub struct Media {
    /// The media WebSocket (ticket included).
    pub ws_url: String,
    pub codec: u64,
    pub policy: u64,
    pub wire_version: u64,
    pub frame_size: Option<(u32, u32)>,
}

/// OpenMediaResponse: 4 ws_path, 6 codec, 10 policy, 12 geometry {1 frame_size
/// {1 width, 2 height}}, 13 wire_version.
fn parse_open_media(b: &[u8]) -> std::result::Result<Media, &'static str> {
    let f = fields(b)?;
    let ws_path = string(&f, 4).filter(|p| !p.is_empty()).ok_or("OpenMedia gave no WebSocket path")?;
    let frame_size = match bytes(&f, 12).map(fields).transpose()?.as_deref().and_then(|g| bytes(g, 1)).map(fields).transpose()? {
        Some(s) => int(&s, 1).zip(int(&s, 2)).map(|(w, h)| (w as u32, h as u32)),
        None => None,
    };
    Ok(Media {
        ws_url: ws_path,
        codec: int(&f, 6).unwrap_or(0),
        policy: int(&f, 10).unwrap_or(0),
        wire_version: int(&f, 13).unwrap_or(0),
        frame_size,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn viewer_link_takes_loopback_only() {
        let v = Viewer::from_url("http://127.0.0.1:52720/viewer/#ticket=ab%2Bc_d&files=%2FUsers&clipboard=view").unwrap();
        assert_eq!((v.host.as_str(), v.ticket.as_str()), ("127.0.0.1:52720", "ab+c_d"));
        assert!(Viewer::from_url("http://10.0.0.2:52720/viewer/#ticket=x").is_none());
        assert_eq!(Viewer::from_url("http://localhost:52720/viewer/#ticket=x").unwrap().host, "127.0.0.1:52720");
        assert!(Viewer::from_url("https://127.0.0.1:52720/viewer/#ticket=x").is_none());
        assert!(Viewer::from_url("http://127.0.0.1:52720/viewer/#files=x").is_none());
    }

    #[test]
    fn open_media_request_encodes_the_fields() {
        let m = open_media_request("1", 1600, 60);
        let f = fields(&m).unwrap();
        assert_eq!(string(&fields(bytes(&f, 1).unwrap()).unwrap(), 1).as_deref(), Some("1"));
        assert_eq!(bytes(&f, 2), Some(&[1u8, 2][..]));
        assert_eq!((int(&f, 3), int(&f, 4), int(&f, 6)), (Some(60), Some(1600), Some(3)));
        assert_eq!(int(&fields(bytes(&f, 8).unwrap()).unwrap(), 1), Some(600));
        // target { display_id: "1" }, as cua-spacesd took it in a live session.
        assert_eq!(m[..5], [0x0a, 0x03, 0x0a, 0x01, b'1']);
    }

    #[test]
    fn parses_open_media_and_caps() {
        let mut size = Vec::new();
        put_uint(&mut size, 1, 1600);
        put_uint(&mut size, 2, 1200);
        let mut geo = Vec::new();
        put_bytes(&mut geo, 1, &size);
        let mut r = Vec::new();
        put_bytes(&mut r, 1, b"media-1");
        put_bytes(&mut r, 4, b"/media?ticket=t");
        put_uint(&mut r, 6, 1);
        put_uint(&mut r, 10, 3);
        put_bytes(&mut r, 12, &geo);
        put_uint(&mut r, 13, 2);
        let m = parse_open_media(&r).unwrap();
        assert_eq!(m, Media { ws_url: "/media?ticket=t".into(), codec: 1, policy: 3, wire_version: 2, frame_size: Some((1600, 1200)) });

        let mut os = Vec::new();
        put_uint(&mut os, 1, 2);
        let (mut d1, mut d2) = (Vec::new(), Vec::new());
        put_bytes(&mut d1, 1, b"2");
        put_bytes(&mut d2, 1, b"1");
        put_uint(&mut d2, 3, 1);
        let mut c = Vec::new();
        put_bytes(&mut c, 1, b"0.7.0");
        put_bytes(&mut c, 4, &os);
        put_bytes(&mut c, 9, &d1);
        put_bytes(&mut c, 9, &d2);
        assert_eq!(parse_caps(&c).unwrap(), Caps { os: Os::Mac, display_id: "1".into() });
        assert_eq!(parse_caps(&[]).unwrap(), Caps { os: Os::Unknown, display_id: "primary".into() });
    }

    #[test]
    fn grpc_web_responses() {
        let mut ok = b"HTTP/1.1 200 OK\r\ncontent-type: application/grpc-web+proto\r\n\r\n".to_vec();
        ok.extend_from_slice(&[0, 0, 0, 0, 2, 8, 1]);
        let trailer = b"grpc-status:0\r\n";
        ok.push(0x80);
        ok.extend_from_slice(&(trailer.len() as u32).to_be_bytes());
        ok.extend_from_slice(trailer);
        assert_eq!(grpc_web_message(&ok).unwrap(), vec![8, 1]);

        let only = b"HTTP/1.1 200 OK\r\ngrpc-status: 16\r\ngrpc-message: bad%20ticket\r\n\r\n";
        assert_eq!(grpc_web_message(only).unwrap_err(), "bad ticket");
        assert!(grpc_web_message(b"HTTP/1.1 400 Bad Request\r\ncontent-length: 0\r\n\r\n").unwrap_err().contains("400"));

        let mut chunked = b"HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\n\r\n".to_vec();
        chunked.extend_from_slice(b"7\r\n\x00\x00\x00\x00\x02\x08\x01\r\n0\r\n\r\n");
        assert_eq!(grpc_web_message(&chunked).unwrap(), vec![8, 1]);
    }

    #[test]
    fn bad_protobuf_is_an_error_not_a_panic() {
        assert!(fields(&[0x0a, 0x05, 1]).is_err());
        assert!(fields(&[0xff; 12]).is_err());
        assert!(fields(&[0x0b]).is_err());
    }
}
