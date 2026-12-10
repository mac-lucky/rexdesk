//! Reads stdin on a thread and splits it into terminal input tokens: CSI and APC
//! sequences, bracketed paste, Alt-prefixed keys and plain bytes.

use std::sync::mpsc::{self, Receiver};
use std::time::Instant;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Token {
    /// `ESC [` params, intermediates and final byte; `raw` is the whole sequence.
    Csi {
        params: String,
        final_byte: u8,
        raw: Vec<u8>,
    },
    /// `ESC _` payload `ESC \`, e.g. a Kitty graphics reply `Gi=5;OK`.
    Apc(String),
    Paste(Vec<u8>),
    /// ESC followed by one byte (legacy Alt+key).
    Alt(u8),
    Byte(u8),
}

/// Bytes from stdin with the time they arrived.
pub fn spawn_reader() -> Receiver<(Instant, Vec<u8>)> {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut buf = [0u8; 4096];
        loop {
            let n = unsafe { libc::read(0, buf.as_mut_ptr().cast(), buf.len()) };
            if n <= 0 {
                if n < 0 && std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                return;
            }
            if tx.send((Instant::now(), buf[..n as usize].to_vec())).is_err() {
                return;
            }
        }
    });
    rx
}

/// Incremental tokenizer: feed it chunks, take complete tokens; an unfinished
/// sequence waits for the next chunk.
#[derive(Default)]
pub struct Parser {
    pending: Vec<u8>,
}

const PASTE_END: &[u8] = b"\x1b[201~";

impl Parser {
    pub fn feed(&mut self, chunk: &[u8]) -> Vec<Token> {
        self.pending.extend_from_slice(chunk);
        let mut out = Vec::new();
        let mut i = 0;
        let b = std::mem::take(&mut self.pending);
        while i < b.len() {
            match parse_one(&b[i..]) {
                Some((tok, used)) => {
                    out.push(tok);
                    i += used;
                }
                None => break,
            }
        }
        self.pending = b[i..].to_vec();
        out
    }

    /// A lone ESC left pending is a real Escape key press (legacy encoding).
    pub fn flush_escape(&mut self) -> Option<Token> {
        if self.pending == [0x1b] {
            self.pending.clear();
            return Some(Token::Byte(0x1b));
        }
        None
    }
}

fn parse_one(b: &[u8]) -> Option<(Token, usize)> {
    if b[0] != 0x1b {
        return Some((Token::Byte(b[0]), 1));
    }
    let next = *b.get(1)?;
    match next {
        b'[' => {
            let mut j = 2;
            while j < b.len() && (0x30..=0x3f).contains(&b[j]) {
                j += 1;
            }
            let params_end = j;
            while j < b.len() && (0x20..=0x2f).contains(&b[j]) {
                j += 1;
            }
            let final_byte = *b.get(j)?;
            let params = String::from_utf8_lossy(&b[2..params_end]).into_owned();
            if params == "200" && final_byte == b'~' {
                let body = &b[j + 1..];
                let end = body.windows(PASTE_END.len()).position(|w| w == PASTE_END)?;
                return Some((Token::Paste(body[..end].to_vec()), j + 1 + end + PASTE_END.len()));
            }
            Some((Token::Csi { params, final_byte, raw: b[..=j].to_vec() }, j + 1))
        }
        b'_' => {
            let end = b[2..].windows(2).position(|w| w == b"\x1b\\")?;
            Some((Token::Apc(String::from_utf8_lossy(&b[2..2 + end]).into_owned()), 2 + end + 2))
        }
        _ => Some((Token::Alt(next), 2)),
    }
}

/// A Kitty graphics reply: image id and message (`OK` or an error such as
/// `ENOENT:...`).
pub fn graphics_reply(apc: &str) -> Option<(u32, &str)> {
    let rest = apc.strip_prefix('G')?;
    let (keys, msg) = rest.split_once(';')?;
    let id = keys.split(',').find_map(|kv| kv.strip_prefix("i="))?.parse().ok()?;
    Some((id, msg))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_sequences_across_chunks() {
        let mut p = Parser::default();
        let mut toks = p.feed(b"a\x1b[<0;10;2");
        assert_eq!(toks, vec![Token::Byte(b'a')]);
        toks = p.feed(b"0M\x1b_Gi=7;OK\x1b\\\x1bx");
        assert_eq!(toks.len(), 3);
        assert!(matches!(&toks[0], Token::Csi { params, final_byte: b'M', .. } if params == "<0;10;20"));
        assert_eq!(toks[1], Token::Apc("Gi=7;OK".into()));
        assert_eq!(toks[2], Token::Alt(b'x'));
    }

    #[test]
    fn paste_and_lone_escape() {
        let mut p = Parser::default();
        assert_eq!(p.feed(b"\x1b[200~hi\x1b[201~"), vec![Token::Paste(b"hi".to_vec())]);
        assert!(p.feed(b"\x1b").is_empty());
        assert_eq!(p.flush_escape(), Some(Token::Byte(0x1b)));
    }

    #[test]
    fn reads_graphics_replies() {
        assert_eq!(graphics_reply("Gi=1007;OK"), Some((1007, "OK")));
        assert_eq!(graphics_reply("Gi=31,p=1;ENOENT:no such file"), Some((31, "ENOENT:no such file")));
        assert_eq!(graphics_reply("Xi=1;OK"), None);
    }
}
