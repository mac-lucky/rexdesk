//! The pane as a video screen: decoded frames go into shared memory and are
//! placed as Kitty images fitted to the pane, with the terminal's OK as flow
//! control (a frame is dropped, never queued, while `MAX_IN_FLIGHT` wait), a
//! status line on the last row, and mouse positions mapped back to the stream.

use crate::Result;
use crate::term::input::{self, Parser, Token};
use crate::term::kitty::{self, Cells, Placer, Shm};
use crate::term::tty::{Size, Terminal};
use crate::video::vt::Frame;
use std::collections::{HashMap, VecDeque};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::time::{Duration, Instant};

const MAX_IN_FLIGHT: usize = 3;
const SIZE_CHECK: Duration = Duration::from_millis(500);
/// A frame the terminal has not answered for this long is taken as lost, so one
/// missing OK cannot stop the stream.
const IN_FLIGHT_EXPIRY: Duration = Duration::from_secs(1);

/// What wakes `poll`: stdin bytes, news from the thread that decodes (a frame
/// to show, a message from the host), so it is handled when it is ready, not
/// at the next tick, or the end of stdin.
pub enum Wake {
    Input(Instant, Vec<u8>),
    Frame,
    Eof,
}

pub struct Screen {
    t: Terminal,
    rx: Receiver<Wake>,
    wake: Sender<Wake>,
    parser: Parser,
    placer: Placer,
    in_flight: HashMap<u32, Instant>,
    next_id: u32,
    size: Size,
    size_checked: Instant,
    /// Where the last frame sits, in pane pixels, and its pixel size.
    shown_at: Option<(f64, f64, f64, f64)>,
    acks: VecDeque<Instant>,
    /// How long the terminal takes to answer a frame, smoothed, in ms.
    ack_ms: Option<f64>,
    pub dropped: u64,
    pub shown: u64,
    /// Stdin ended (the pane closed).
    pub input_closed: bool,
    status: String,
    extra_close: String,
}

impl Screen {
    /// `modes` are written after opening (input modes the caller wants) and
    /// `modes_off` before closing.
    pub fn open(modes: &str, modes_off: &str) -> Result<Screen> {
        let mut t = Terminal::open()?;
        t.write(modes);
        t.flush();
        // A pane started with its command reports 80x24 until Rex sizes it.
        std::thread::sleep(Duration::from_millis(300));
        let size = t.size()?;
        let (wake, rx) = mpsc::channel();
        let stdin = input::spawn_reader();
        let tx = wake.clone();
        std::thread::spawn(move || {
            for (at, bytes) in stdin {
                if tx.send(Wake::Input(at, bytes)).is_err() {
                    return;
                }
            }
            let _ = tx.send(Wake::Eof);
        });
        Ok(Screen {
            t,
            rx,
            wake,
            parser: Parser::default(),
            placer: Placer::default(),
            in_flight: HashMap::new(),
            next_id: 1,
            size,
            size_checked: Instant::now(),
            shown_at: None,
            acks: VecDeque::new(),
            ack_ms: None,
            dropped: 0,
            shown: 0,
            input_closed: false,
            status: String::new(),
            extra_close: modes_off.to_string(),
        })
    }

    /// Sends `Wake::Frame` to `poll`, from the thread that decodes.
    pub fn waker(&self) -> Sender<Wake> {
        self.wake.clone()
    }

    /// Input tokens that arrived within `wait`, or sooner when a frame is
    /// waiting; graphics replies are consumed here. A lone Escape is reported
    /// once the input goes quiet.
    pub fn poll(&mut self, wait: Duration) -> Vec<Token> {
        let got = gather(&self.rx, &mut self.parser, wait);
        for (id, msg, at) in got.replies {
            // An error answer frees the slot but is no shown frame.
            if let Some(sent) = self.in_flight.remove(&id)
                && msg == "OK"
            {
                self.acks.push_back(at);
                let ms = at.saturating_duration_since(sent).as_secs_f64() * 1e3;
                self.ack_ms = Some(self.ack_ms.map_or(ms, |a| a * 0.8 + ms * 0.2));
            }
        }
        if got.eof {
            self.input_closed = true;
        }
        got.tokens
    }

    fn refresh_size(&mut self) {
        if self.size_checked.elapsed() >= SIZE_CHECK {
            self.size_checked = Instant::now();
            if let Ok(s) = self.t.size()
                && s != self.size
            {
                self.size = s;
                self.t.write("\x1b[2J");
            }
        }
    }

    fn image_box(&self, w: usize, h: usize) -> Cells {
        kitty::fit(w, h, self.size.cell_width(), self.size.cell_height(), self.size.cols.max(1), self.size.rows.saturating_sub(1).max(1))
    }

    /// The pixel size a `w` x `h` stream is shown at in this pane: what the
    /// decoder should scale to, so no more bytes than visible go through shm.
    pub fn display_size(&mut self, w: usize, h: usize) -> (usize, usize) {
        self.refresh_size();
        let b = self.image_box(w, h);
        let (bw, bh) = (b.cols as f64 * self.size.cell_width(), b.rows as f64 * self.size.cell_height());
        let scale = (bw / w as f64).min(bh / h as f64).min(1.0);
        // Even sizes: VideoToolbox rounds odd ones.
        let even = |v: f64| ((v as usize) & !1).max(2);
        (even(w as f64 * scale), even(h as f64 * scale))
    }

    /// The pane's pixel size without the status row.
    pub fn pane_pixels(&mut self) -> (usize, usize) {
        self.refresh_size();
        let h = self.size.height as f64 - self.size.cell_height();
        (self.size.width, h.max(0.0) as usize)
    }

    /// A line of text in the middle of the pane, for before the first frame.
    pub fn show_message(&mut self, msg: &str) {
        self.refresh_size();
        let row = (self.size.rows / 2).max(1);
        let text: String = msg.chars().take(self.size.cols.saturating_sub(2)).collect();
        let col = (self.size.cols.saturating_sub(text.chars().count()) / 2).max(1);
        self.t.write(&format!("\x1b[{row};1H\x1b[2K\x1b[{row};{col}H{text}"));
        self.t.flush();
    }

    pub fn ready(&mut self) -> bool {
        let now = Instant::now();
        let before = self.in_flight.len();
        self.in_flight.retain(|_, sent| now.duration_since(*sent) < IN_FLIGHT_EXPIRY);
        // A frame never answered counts as the expiry in the answer time, or a
        // stalled terminal would read as a fast one.
        for _ in self.in_flight.len()..before {
            let ms = IN_FLIGHT_EXPIRY.as_secs_f64() * 1e3;
            self.ack_ms = Some(self.ack_ms.map_or(ms, |a| a * 0.8 + ms * 0.2));
        }
        self.in_flight.len() < MAX_IN_FLIGHT
    }

    /// Frames the terminal confirmed in the last second.
    pub fn fps(&mut self) -> usize {
        let cutoff = Instant::now() - Duration::from_secs(1);
        while self.acks.front().is_some_and(|&a| a < cutoff) {
            self.acks.pop_front();
        }
        self.acks.len()
    }

    /// How long the terminal has lately taken to answer a frame (read it from
    /// shared memory), in ms.
    pub fn ack_ms(&self) -> f64 {
        self.ack_ms.unwrap_or(0.0)
    }

    pub fn set_status(&mut self, s: String) {
        self.status = s;
    }

    /// Draws the status line now, for news that must not wait for a frame
    /// (none may come: a stopped capture, a screen that stays still).
    pub fn draw_status(&mut self) {
        self.refresh_size();
        let line = self.status_line();
        self.t.write(&line);
        self.t.flush();
    }

    fn status_line(&self) -> String {
        let status_row = self.size.rows.max(1);
        let status: String = self.status.chars().take(self.size.cols.saturating_sub(1)).collect();
        format!("\x1b[{status_row};1H\x1b[2K{status}")
    }

    /// Shows `frame` unless the terminal is still busy with earlier ones.
    pub fn present(&mut self, frame: &Frame) -> Result<bool> {
        self.refresh_size();
        if !self.ready() {
            self.dropped += 1;
            return Ok(false);
        }
        let (w, h) = (frame.width(), frame.height());
        let mut shm = Shm::create(w * h * 4)?;
        frame.copy_rgba(shm.bytes())?;
        let name = shm.finish();
        let cells = self.image_box(w, h);
        let id = self.next_id;
        self.next_id = self.next_id.wrapping_add(1).max(1);
        self.t.write("\x1b[?2026h");
        self.placer.place(&mut self.t, &name, id, w, h, cells);
        let line = self.status_line();
        self.t.write(&line);
        self.t.write("\x1b[?2026l");
        self.t.flush();
        self.in_flight.insert(id, Instant::now());
        let (cw, ch) = (self.size.cell_width(), self.size.cell_height());
        self.shown_at = Some((cells.col as f64 * cw, cells.row as f64 * ch, cells.cols as f64 * cw, cells.rows as f64 * ch));
        self.shown += 1;
        Ok(true)
    }

    /// Maps a mouse position in pane pixels to a point in a `w` x `h` stream,
    /// clamped to its edges; None before the first frame or for a stream too
    /// small to map into.
    pub fn to_stream(&self, x: u32, y: u32, w: usize, h: usize) -> Option<(i32, i32)> {
        if w < 2 || h < 2 {
            return None;
        }
        let (ox, oy, bw, bh) = self.shown_at?;
        let sx = ((x as f64 - ox) / bw * w as f64).clamp(0.0, w as f64 - 1.0);
        let sy = ((y as f64 - oy) / bh * h as f64).clamp(0.0, h as f64 - 1.0);
        Some((sx as i32, sy as i32))
    }

    /// A mouse position in pane pixels as a point in the shown picture, each
    /// coordinate 0..1 (clamped to its edges); None before the first frame.
    pub fn to_normalized(&self, x: u32, y: u32) -> Option<(f64, f64)> {
        let (ox, oy, bw, bh) = self.shown_at?;
        if bw < 1.0 || bh < 1.0 {
            return None;
        }
        Some((((x as f64 - ox) / bw).clamp(0.0, 1.0), ((y as f64 - oy) / bh).clamp(0.0, 1.0)))
    }

    pub fn close(mut self) {
        // Let the terminal read the frames still in flight: unlinking them first
        // makes it answer EINVAL, and answers that arrive after exit end up as
        // text in the shell.
        let until = Instant::now() + Duration::from_millis(500);
        while !self.in_flight.is_empty() && Instant::now() < until {
            self.poll(Duration::from_millis(20));
        }
        let off = std::mem::take(&mut self.extra_close);
        self.placer.delete(&mut self.t);
        self.t.close(&off);
        kitty::remove_unread();
    }
}

/// What one `poll` gathered: input tokens, graphics replies (id, message,
/// arrival) and whether stdin ended.
#[derive(Default)]
struct Gathered {
    tokens: Vec<Token>,
    replies: Vec<(u32, String, Instant)>,
    eof: bool,
}

/// Waits up to `wait` for the first wake, then takes whatever else is queued
/// without waiting.
fn gather(rx: &Receiver<Wake>, parser: &mut Parser, wait: Duration) -> Gathered {
    let mut out = Gathered::default();
    let mut timeout = wait;
    loop {
        match rx.recv_timeout(timeout) {
            Ok(Wake::Input(at, bytes)) => {
                for tok in parser.feed(&bytes) {
                    if let Token::Apc(s) = &tok
                        && let Some((id, msg)) = input::graphics_reply(s)
                    {
                        out.replies.push((id, msg.to_string(), at));
                        continue;
                    }
                    out.tokens.push(tok);
                }
                timeout = Duration::ZERO;
            }
            Ok(Wake::Frame) => timeout = Duration::ZERO,
            Ok(Wake::Eof) => {
                out.eof = true;
                break;
            }
            Err(RecvTimeoutError::Timeout) => {
                if let Some(esc) = parser.flush_escape() {
                    out.tokens.push(esc);
                }
                break;
            }
            Err(RecvTimeoutError::Disconnected) => {
                out.eof = true;
                if wait > Duration::ZERO {
                    std::thread::sleep(wait);
                }
                break;
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_frame_wakes_poll_at_once() {
        let (tx, rx) = mpsc::channel();
        let mut p = Parser::default();
        tx.send(Wake::Frame).unwrap();
        tx.send(Wake::Frame).unwrap();
        let t = Instant::now();
        let got = gather(&rx, &mut p, Duration::from_secs(5));
        assert!(t.elapsed() < Duration::from_secs(1) && got.tokens.is_empty() && !got.eof);
        // Both wakes were taken: the next poll waits again.
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn input_and_replies_come_apart_and_eof_ends() {
        let (tx, rx) = mpsc::channel();
        let mut p = Parser::default();
        let at = Instant::now();
        tx.send(Wake::Input(at, b"a\x1b_Gi=7;OK\x1b\\".to_vec())).unwrap();
        tx.send(Wake::Frame).unwrap();
        tx.send(Wake::Eof).unwrap();
        let got = gather(&rx, &mut p, Duration::from_secs(5));
        assert_eq!(got.tokens, vec![Token::Byte(b'a')]);
        assert_eq!(got.replies, vec![(7, "OK".to_string(), at)]);
        assert!(got.eof);
    }
}
