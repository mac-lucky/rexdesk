use crate::Result;
use std::time::Duration;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize)]
pub struct Size {
    pub cols: usize,
    pub rows: usize,
    pub width: usize,
    pub height: usize,
}

impl Size {
    pub fn cell_width(&self) -> f64 {
        if self.width == 0 || self.cols == 0 { 8.0 } else { self.width as f64 / self.cols as f64 }
    }
    pub fn cell_height(&self) -> f64 {
        if self.height == 0 || self.rows == 0 { 16.0 } else { self.height as f64 / self.rows as f64 }
    }
}

/// Raw mode on the alternate screen. Output is buffered until `flush`, so an
/// image and the text around it reach the terminal in one ordered write.
pub struct Terminal {
    buf: String,
    saved: libc::termios,
    closed: bool,
}

impl Terminal {
    pub fn open() -> Result<Terminal> {
        let saved = unsafe {
            let mut t: libc::termios = std::mem::zeroed();
            if libc::tcgetattr(0, &mut t) != 0 {
                return Err("rexdesk needs a terminal".into());
            }
            let saved = t;
            libc::cfmakeraw(&mut t);
            // TCSAFLUSH: what was typed while rexdesk connected (cooked mode, such as a
            // Cmd shortcut Rex wrote into the pane) must not reach the host later.
            libc::tcsetattr(0, libc::TCSAFLUSH, &t);
            saved
        };
        let mut t = Terminal { buf: String::new(), saved, closed: false };
        t.write("\x1b[?1049h\x1b[?25l\x1b[2J");
        t.flush();
        Ok(t)
    }

    pub fn write(&mut self, s: &str) {
        self.buf.push_str(s);
    }

    /// Synchronous, so output stays ordered with the images it places. EAGAIN is
    /// retried after a millisecond.
    pub fn flush(&mut self) {
        let data = std::mem::take(&mut self.buf);
        let mut b = data.as_bytes();
        while !b.is_empty() {
            let n = unsafe { libc::write(1, b.as_ptr().cast(), b.len()) };
            if n >= 0 {
                b = &b[n as usize..];
            } else {
                match std::io::Error::last_os_error().kind() {
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::Interrupted => std::thread::sleep(Duration::from_millis(1)),
                    _ => return,
                }
            }
        }
    }

    pub fn size(&self) -> Result<Size> {
        let mut ws: libc::winsize = unsafe { std::mem::zeroed() };
        if unsafe { libc::ioctl(0, libc::TIOCGWINSZ, &mut ws) } != 0 {
            return Err("can't read the terminal size".into());
        }
        Ok(Size { rows: ws.ws_row as usize, cols: ws.ws_col as usize, width: ws.ws_xpixel as usize, height: ws.ws_ypixel as usize })
    }

    /// Deletes every image, leaves the alternate screen and restores the mode.
    /// `extra` is written first, to undo modes the caller turned on.
    pub fn close(&mut self, extra: &str) {
        if self.closed {
            return;
        }
        self.closed = true;
        self.write(extra);
        self.write("\x1b_Ga=d,d=A,q=2\x1b\\\x1b[?25h\x1b[?1049l");
        self.flush();
        unsafe { libc::tcsetattr(0, libc::TCSANOW, &self.saved) };
    }
}

impl Drop for Terminal {
    fn drop(&mut self) {
        self.close("");
    }
}
