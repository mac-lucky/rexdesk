//! The media WebSocket's wire, rcdp v2 (subprotocol `rcdp.v2`; cua's
//! libs/cua/proto/MEDIA.md, read here from the viewer page cua-spacesd serves).
//! Binary messages: `u32be header length, u32be payload length, JSON header,
//! payload`, the header `{direction: "video", message: {...}}` and the payload
//! one Annex B access unit (H.264) or a raw frame (BGRA); audio packets start
//! with "R" and are skipped. Text messages are control JSON `{type, payload}`
//! both ways; input goes as `interactive_input` batches of events.

use serde::Deserialize;
use serde_json::{Value, json};

pub const SUBPROTOCOL: &str = "rcdp.v2";
/// The frame sides taken from a video header.
const SIDE: std::ops::RangeInclusive<usize> = 2..=16384;

#[derive(Debug, Default, Deserialize, PartialEq)]
pub struct VideoHeader {
    #[serde(default)]
    pub session_id: String,
    #[serde(default)]
    pub sequence: u64,
    #[serde(default)]
    pub keyframe: bool,
    #[serde(default)]
    pub codec: String,
    #[serde(default)]
    pub codec_epoch: u64,
    #[serde(default)]
    pub width_px: usize,
    #[serde(default)]
    pub height_px: usize,
}

#[derive(Debug, PartialEq)]
pub enum Packet<'a> {
    Video(VideoHeader, &'a [u8]),
    /// Audio, or a direction this client does not take.
    Skip,
    Invalid(&'static str),
}

pub fn parse_packet(b: &[u8]) -> Packet<'_> {
    if b.first() == Some(&b'R') {
        return Packet::Skip;
    }
    if b.len() < 8 {
        return Packet::Invalid("short packet");
    }
    let hl = u32::from_be_bytes(b[0..4].try_into().expect("4 bytes")) as usize;
    let pl = u32::from_be_bytes(b[4..8].try_into().expect("4 bytes")) as usize;
    if hl > 1 << 20 {
        return Packet::Invalid("header too large");
    }
    if 8 + hl + pl != b.len() {
        return Packet::Invalid("length mismatch");
    }
    let Ok(h) = serde_json::from_slice::<Value>(&b[8..8 + hl]) else { return Packet::Invalid("header json") };
    if h["direction"] != "video" {
        return Packet::Skip;
    }
    match serde_json::from_value::<VideoHeader>(h["message"].clone()) {
        // The sizes come from the guest: keep them sane before they size buffers.
        Ok(v) if !SIDE.contains(&v.width_px) || !SIDE.contains(&v.height_px) => Packet::Invalid("frame size"),
        Ok(v) => Packet::Video(v, &b[8 + hl..]),
        Err(_) => Packet::Invalid("video header"),
    }
}

#[derive(Debug, PartialEq)]
pub enum Control {
    Opened {
        session_id: String,
        view_only: bool,
        size: Option<(usize, usize)>,
    },
    /// The target went away (the window closed, the Space stops).
    Closed,
    /// Something to show on the status line (suspended, resumed, an error).
    Note(String),
    /// The server expects input from this sequence number on.
    Resync(u64),
    Other,
}

fn text(v: &Value) -> String {
    crate::cua::rpc::printable(v.as_str().unwrap_or_default())
}

pub fn parse_control(t: &str) -> Control {
    let Ok(mut v) = serde_json::from_str::<Value>(t) else { return Control::Other };
    // Some servers wrap it: {direction: "server", message: {type, payload}}.
    if v.get("direction").is_some() {
        if v["direction"] != "server" {
            return Control::Other;
        }
        v = v["message"].take();
    }
    let p = &v["payload"];
    match v["type"].as_str().unwrap_or_default() {
        "session_opened" => {
            let g = &p["geometry"];
            let size = g["width_px"].as_u64().zip(g["height_px"].as_u64()).map(|(w, h)| (w as usize, h as usize));
            Control::Opened { session_id: text(&p["session_id"]), view_only: p["policy"] == "view_only", size }
        }
        "lifecycle" => {
            let e = &p["event"];
            match e["kind"].as_str().unwrap_or_default() {
                "closed" => Control::Closed,
                "suspended" => Control::Note(format!("suspended: {}", text(&e["reason"]))),
                "resumed" => Control::Note("resumed".into()),
                _ => Control::Other,
            }
        }
        "error" if p["code"] == "input_sequence_gap" => p["expected_sequence"].as_u64().map(Control::Resync).unwrap_or(Control::Other),
        "error" => {
            let m = text(&p["message"]);
            Control::Note(if m.is_empty() { text(&p["code"]) } else { m })
        }
        _ => Control::Other,
    }
}

fn msg(kind: &str, payload: Value) -> String {
    json!({ "type": kind, "payload": payload }).to_string()
}

pub fn frame_ack(session_id: &str, sequence: u64) -> String {
    msg("frame_ack", json!({ "session_id": session_id, "sequence": sequence, "decode_queue": 0 }))
}

pub fn request_keyframe(session_id: &str) -> String {
    msg("request_keyframe", json!({ "session_id": session_id }))
}

/// The most events one `interactive_input` carries (the viewer's batch size).
pub const BATCH: usize = 256;

pub fn interactive_input(session_id: &str, first_sequence: u64, events: &[Value]) -> String {
    msg("interactive_input", json!({ "session_id": session_id, "first_sequence": first_sequence, "events": events }))
}

/// What to do after the socket closed with `code`.
#[derive(Debug, PartialEq)]
pub enum After {
    /// A normal close: the session is over.
    Stop,
    /// Gone for good: the target or the session no longer exists.
    Gone(&'static str),
    /// A new media session (a new ticket).
    Reopen,
    /// The same socket URL again (the ticket still holds).
    Reattach,
}

pub fn after_close(code: u16, ticket_expired: bool) -> After {
    match code {
        1000 => After::Stop,
        4404 => After::Gone("the stream session was closed"),
        4410 => After::Gone("the window is gone"),
        4429 => After::Gone("too many viewers on this stream"),
        4401 | 4400 | 4500 => After::Reopen,
        _ if ticket_expired => After::Reopen,
        _ => After::Reattach,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn packet(header: &str, payload: &[u8]) -> Vec<u8> {
        let mut b = (header.len() as u32).to_be_bytes().to_vec();
        b.extend_from_slice(&(payload.len() as u32).to_be_bytes());
        b.extend_from_slice(header.as_bytes());
        b.extend_from_slice(payload);
        b
    }

    #[test]
    fn parses_video_packets() {
        let h = r#"{"direction":"video","message":{"session_id":"media-1","sequence":971942147113,"codec_epoch":1,"width_px":1600,"height_px":1200,"capture_timestamp_us":7448317166,"codec":"h264","keyframe":true}}"#;
        let b = packet(h, &[0, 0, 0, 1, 0x27]);
        let Packet::Video(v, p) = parse_packet(&b) else { panic!("not video") };
        assert_eq!((v.session_id.as_str(), v.sequence, v.keyframe, v.codec.as_str()), ("media-1", 971942147113, true, "h264"));
        assert_eq!((v.width_px, v.height_px, v.codec_epoch, p), (1600, 1200, 1, &[0, 0, 0, 1, 0x27][..]));
    }

    #[test]
    fn rejects_or_skips_the_rest() {
        assert_eq!(parse_packet(b"RCD2\x02rest"), Packet::Skip);
        assert_eq!(parse_packet(&packet(r#"{"direction":"stats","message":{}}"#, b"")), Packet::Skip);
        assert_eq!(parse_packet(b"\0\0"), Packet::Invalid("short packet"));
        let mut b = packet(r#"{"direction":"video","message":{}}"#, b"xy");
        b.push(0);
        assert_eq!(parse_packet(&b), Packet::Invalid("length mismatch"));
        assert_eq!(parse_packet(&packet("{nope", b"")), Packet::Invalid("header json"));
        assert_eq!(parse_packet(&[0x10, 0, 0, 0, 0, 0, 0, 0]), Packet::Invalid("header too large"));
        let huge = r#"{"direction":"video","message":{"width_px":18446744073709551615,"height_px":2}}"#;
        assert_eq!(parse_packet(&packet(huge, b"")), Packet::Invalid("frame size"));
        let big = r#"{"direction":"video","message":{"width_px":100000,"height_px":2}}"#;
        assert_eq!(parse_packet(&packet(big, b"")), Packet::Invalid("frame size"));
        assert_eq!(parse_packet(&packet(r#"{"direction":"video","message":{}}"#, b"")), Packet::Invalid("frame size"));
    }

    #[test]
    fn parses_control_messages() {
        let opened = r#"{"type":"session_opened","payload":{"session_id":"media-1","geometry":{"width_px":1600,"height_px":1200},"codec":"h264","policy":"allow_activation"}}"#;
        assert_eq!(parse_control(opened), Control::Opened { session_id: "media-1".into(), view_only: false, size: Some((1600, 1200)) });
        let view = r#"{"direction":"server","message":{"type":"session_opened","payload":{"session_id":"s","policy":"view_only"}}}"#;
        assert_eq!(parse_control(view), Control::Opened { session_id: "s".into(), view_only: true, size: None });
        assert_eq!(parse_control(r#"{"type":"lifecycle","payload":{"event":{"kind":"closed"}}}"#), Control::Closed);
        assert_eq!(
            parse_control(r#"{"type":"error","payload":{"code":"input_sequence_gap","expected_sequence":42}}"#),
            Control::Resync(42)
        );
        assert_eq!(
            parse_control(r#"{"type":"error","payload":{"code":"x","message":"no\u001b[2Jcontrol"}}"#),
            Control::Note("no[2Jcontrol".into())
        );
        assert_eq!(parse_control(r#"{"type":"hello","payload":{}}"#), Control::Other);
        assert_eq!(parse_control("not json"), Control::Other);
    }

    #[test]
    fn close_codes() {
        assert_eq!(after_close(1000, false), After::Stop);
        assert_eq!(after_close(4410, false), After::Gone("the window is gone"));
        assert_eq!(after_close(4401, false), After::Reopen);
        assert_eq!(after_close(1006, false), After::Reattach);
        assert_eq!(after_close(1006, true), After::Reopen);
    }

    #[test]
    fn outgoing_messages() {
        let v: Value = serde_json::from_str(&interactive_input("s", 7, &[json!({"kind": "text_commit", "text": "a"})])).unwrap();
        assert_eq!(
            v,
            json!({"type": "interactive_input", "payload": {"session_id": "s", "first_sequence": 7, "events": [{"kind": "text_commit", "text": "a"}]}})
        );
        let v: Value = serde_json::from_str(&frame_ack("s", 9)).unwrap();
        assert_eq!(v["payload"]["sequence"], 9);
        assert_eq!(serde_json::from_str::<Value>(&request_keyframe("s")).unwrap()["type"], "request_keyframe");
    }
}
