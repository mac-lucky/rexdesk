use super::tty::Terminal;
use crate::Result;
use std::collections::VecDeque;
use std::ffi::CString;
use std::sync::Mutex;

/// A POSIX shared memory object (t=s) mapped for writing. The terminal unlinks
/// it after reading, so a frame costs one copy into the mapping and no file.
pub struct Shm {
    name: String,
    ptr: *mut u8,
    len: usize,
    fd: libc::c_int,
}

/// Names not yet known to be read, unlinked on exit when the terminal never got
/// to them. Bounded: a terminal that keeps up has unlinked older ones itself.
static RECENT: Mutex<VecDeque<String>> = Mutex::new(VecDeque::new());

impl Shm {
    /// The name must fit macOS's 31 bytes.
    pub fn create(len: usize) -> Result<Shm> {
        let name = format!("/rexdesk-{}", random_hex(6));
        let c = CString::new(name.clone())?;
        unsafe {
            let fd = libc::shm_open(c.as_ptr(), libc::O_CREAT | libc::O_EXCL | libc::O_RDWR, 0o600);
            if fd < 0 {
                return Err(std::io::Error::last_os_error().into());
            }
            let fail = |fd| -> Result<Shm> {
                let e = std::io::Error::last_os_error();
                libc::close(fd);
                libc::shm_unlink(c.as_ptr());
                Err(e.into())
            };
            if libc::ftruncate(fd, len as libc::off_t) != 0 {
                return fail(fd);
            }
            let p = libc::mmap(std::ptr::null_mut(), len.max(1), libc::PROT_READ | libc::PROT_WRITE, libc::MAP_SHARED, fd, 0);
            if p == libc::MAP_FAILED {
                return fail(fd);
            }
            let mut r = RECENT.lock().unwrap();
            r.push_back(name.clone());
            while r.len() > 256 {
                r.pop_front();
            }
            Ok(Shm { name, ptr: p.cast(), len, fd })
        }
    }

    pub fn bytes(&mut self) -> &mut [u8] {
        unsafe { std::slice::from_raw_parts_mut(self.ptr, self.len) }
    }

    /// Unmaps it; the object stays until the terminal reads and unlinks it.
    pub fn finish(self) -> String {
        let name = self.name.clone();
        drop(self);
        name
    }
}

impl Drop for Shm {
    fn drop(&mut self) {
        unsafe {
            libc::munmap(self.ptr.cast(), self.len.max(1));
            libc::close(self.fd);
        }
    }
}

/// Removes objects the terminal hasn't read, as when rexdesk quits first.
pub fn remove_unread() {
    for name in RECENT.lock().unwrap().drain(..) {
        if let Ok(c) = CString::new(name) {
            unsafe { libc::shm_unlink(c.as_ptr()) };
        }
    }
}

pub fn random_hex(n: usize) -> String {
    use std::io::Read;
    let mut b = vec![0u8; n];
    if let Ok(mut f) = std::fs::File::open("/dev/urandom") {
        let _ = f.read_exact(&mut b);
    }
    b.iter().map(|x| format!("{x:02x}")).collect()
}

pub fn base64(data: &[u8]) -> String {
    const A: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for c in data.chunks(3) {
        let n = (c[0] as u32) << 16 | (*c.get(1).unwrap_or(&0) as u32) << 8 | *c.get(2).unwrap_or(&0) as u32;
        out.push(A[(n >> 18) as usize & 63] as char);
        out.push(A[(n >> 12) as usize & 63] as char);
        out.push(if c.len() > 1 { A[(n >> 6) as usize & 63] as char } else { '=' });
        out.push(if c.len() > 2 { A[n as usize & 63] as char } else { '=' });
    }
    out
}

/// Where and how big an image sits, in cells; the terminal scales the pixels
/// into that box.
#[derive(Clone, Copy, Debug)]
pub struct Cells {
    pub col: usize,
    pub row: usize,
    pub cols: usize,
    pub rows: usize,
}

/// Places each frame under a new image id and deletes the previous image only
/// after the new one is placed, so the pane never goes blank. `q=0` asks for an
/// OK per image, which tells when the terminal has read the frame.
#[derive(Default)]
pub struct Placer {
    shown: u32,
}

impl Placer {
    pub fn place(&mut self, t: &mut Terminal, shm_name: &str, id: u32, width: usize, height: usize, at: Cells) {
        let name = base64(shm_name.as_bytes());
        t.write(&format!(
            "\x1b[{};{}H\x1b_Ga=T,q=0,f=32,t=s,s={width},v={height},i={id},p=1,c={},r={},C=1;{name}\x1b\\",
            at.row + 1,
            at.col + 1,
            at.cols,
            at.rows,
        ));
        if self.shown != 0 {
            t.write(&format!("\x1b_Ga=d,d=I,q=2,i={}\x1b\\", self.shown));
        }
        self.shown = id;
    }

    pub fn delete(&mut self, t: &mut Terminal) {
        if self.shown != 0 {
            t.write(&format!("\x1b_Ga=d,d=I,q=2,i={}\x1b\\", self.shown));
            self.shown = 0;
        }
    }
}

/// Fits a `w` x `h` image into `avail_cols` x `avail_rows` cells keeping its
/// aspect ratio, centred horizontally.
pub fn fit(w: usize, h: usize, cell_w: f64, cell_h: f64, avail_cols: usize, avail_rows: usize) -> Cells {
    let box_w = avail_cols as f64 * cell_w;
    let box_h = avail_rows as f64 * cell_h;
    let scale = (box_w / w as f64).min(box_h / h as f64);
    let cols = ((w as f64 * scale / cell_w).round() as usize).clamp(1, avail_cols.max(1));
    let rows = ((h as f64 * scale / cell_h).round() as usize).clamp(1, avail_rows.max(1));
    Cells { col: (avail_cols - cols) / 2, row: 0, cols, rows }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_pads() {
        assert_eq!(base64(b"f"), "Zg==");
        assert_eq!(base64(b"fo"), "Zm8=");
        assert_eq!(base64(b"foo"), "Zm9v");
        assert_eq!(base64(b"/rexdesk-a1b2c3"), "L3JleGRlc2stYTFiMmMz");
    }

    #[test]
    fn fit_keeps_aspect() {
        // 100x50 cells of 10x20 px = 1000x1000 px; a 16:9 image is width-bound.
        let c = fit(1920, 1080, 10.0, 20.0, 100, 50);
        assert_eq!(c.cols, 100);
        assert_eq!(c.rows, 28);
        assert_eq!(c.col, 0);
        // Height-bound: 200x20 cells = 2000x400 px.
        let c = fit(1920, 1080, 10.0, 20.0, 200, 20);
        assert_eq!(c.rows, 20);
        assert_eq!(c.cols, 71);
        assert_eq!(c.col, 64);
    }

    #[test]
    fn shm_round_trip() {
        let mut s = Shm::create(16).unwrap();
        s.bytes().copy_from_slice(&[7u8; 16]);
        let name = s.finish();
        assert!(name.starts_with("/rexdesk-") && name.len() <= 31);
        remove_unread();
    }
}
