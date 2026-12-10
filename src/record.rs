//! `bench --record`: counts the frames that actually reached the screen, not
//! only the ones the Rex server read. A magenta calibration frame locates the
//! image on the main display (one ffmpeg frame through a pipe: it holds
//! whatever else is on screen, so it never reaches disk), then ffmpeg records
//! just the frame-counter bar at 60 fps and each captured frame is decoded back
//! to a frame number. Needs Screen Recording permission for the pane's process.
//!
//! Capturing at 60 fps samples a 60 fps display, so a frame shown for one
//! refresh can fall between two captures: the result is a lower bound. A run
//! at `--fps 30` is the control (it should show no missed frames).

use crate::Result;
use std::io::Read;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// A rectangle in display pixels (what ffmpeg's avfoundation screen input
/// produces).
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
pub struct Region {
    pub x: usize,
    pub y: usize,
    pub w: usize,
    pub h: usize,
}

/// The avfoundation index of "Capture screen 0" (the main display).
pub fn screen_device() -> Result<String> {
    let out = Command::new("ffmpeg").args(["-hide_banner", "-f", "avfoundation", "-list_devices", "true", "-i", ""]).output()?;
    let text = String::from_utf8_lossy(&out.stderr);
    for line in text.lines() {
        if let Some(pos) = line.find("] Capture screen 0") {
            let head = &line[..pos];
            if let Some(open) = head.rfind('[') {
                return Ok(head[open + 1..].to_string());
            }
        }
    }
    Err("ffmpeg lists no \"Capture screen 0\" device".into())
}

/// Captures one frame of the main display from `device` (the input the
/// Recorder uses, so the box is in its coordinates) and returns the bounding
/// box of the magenta calibration frame. The frame holds whatever else is on
/// screen (another machine's desktop, other sessions): it comes through a pipe and stays
/// in memory. Colour management shifts pure magenta, hence the loose test.
pub fn find_magenta(device: &str) -> Result<Region> {
    let out = Command::new("ffmpeg")
        .args(["-hide_banner", "-loglevel", "error", "-f", "avfoundation", "-capture_cursor", "0", "-pixel_format", "bgr0", "-i"])
        .arg(format!("{device}:none"))
        .args(["-frames:v", "1", "-pix_fmt", "rgb24", "-c:v", "ppm", "-f", "image2pipe", "pipe:1"])
        .stdin(Stdio::null())
        .output()?;
    if !out.status.success() || out.stdout.is_empty() {
        let why = String::from_utf8_lossy(&out.stderr);
        return Err(format!("ffmpeg captured no frame of the main display (Screen Recording permission?): {}", why.trim()).into());
    }
    let (w, h, rgb) = parse_ppm(&out.stdout)?;
    magenta_box(rgb, w, h).ok_or_else(|| {
        format!("the calibration frame is not on the main display (is the pane visible?): {}", magenta_diagnosis(rgb, w, h)).into()
    })
}

/// Width, height and pixels of a binary 8-bit PPM, as ffmpeg's `ppm` encoder
/// writes it (no comments in the header).
fn parse_ppm(b: &[u8]) -> Result<(usize, usize, &[u8])> {
    let mut rest = b.strip_prefix(b"P6").ok_or("not a binary PPM")?;
    let mut v = [0usize; 3];
    for n in &mut v {
        let gap = rest.iter().take_while(|c| c.is_ascii_whitespace()).count();
        let digits = rest[gap..].iter().take_while(|c| c.is_ascii_digit()).count();
        if gap == 0 || digits == 0 {
            return Err("bad PPM header".into());
        }
        *n = std::str::from_utf8(&rest[gap..gap + digits])?.parse()?;
        rest = &rest[gap + digits..];
    }
    let [w, h, max] = v;
    if max != 255 {
        return Err(format!("PPM with maxval {max}, not 255").into());
    }
    // Exactly one whitespace byte ends the header: the next one is a pixel.
    let body = match rest.split_first() {
        Some((c, body)) if c.is_ascii_whitespace() => body,
        _ => return Err("bad PPM header".into()),
    };
    match w.checked_mul(h).and_then(|n| n.checked_mul(3)) {
        Some(len) if body.len() >= len => Ok((w, h, &body[..len])),
        _ => Err(format!("PPM body cut short ({} bytes for {w}x{h})", body.len()).into()),
    }
}

fn is_magenta(p: &[u8]) -> bool {
    p[0] > 180 && p[1] < 100 && p[2] > 180
}

/// The box is where whole rows and columns are magenta; stray magenta pixels
/// elsewhere (text, icons) only add short runs and are ignored.
fn magenta_box(rgb: &[u8], w: usize, h: usize) -> Option<Region> {
    if rgb.len() < w * h * 3 {
        return None;
    }
    let px = |x: usize, y: usize| &rgb[(y * w + x) * 3..(y * w + x) * 3 + 3];
    let rows: Vec<usize> = (0..h).map(|y| (0..w).filter(|&x| is_magenta(px(x, y))).count()).collect();
    let widest = *rows.iter().max()?;
    if widest < 32 {
        return None;
    }
    let full_rows: Vec<usize> = (0..h).filter(|&y| rows[y] * 10 >= widest * 9).collect();
    let (y0, y1) = (*full_rows.first()?, *full_rows.last()?);
    let tall = y1 + 1 - y0;
    let full_cols: Vec<usize> = (0..w).filter(|&x| (y0..=y1).filter(|&y| is_magenta(px(x, y))).count() * 10 >= tall * 9).collect();
    let (x0, x1) = (*full_cols.first()?, *full_cols.last()?);
    let r = Region { x: x0, y: y0, w: x1 + 1 - x0, h: tall };
    // The rows found must be one contiguous block, or this is not the frame.
    (full_rows.len() * 10 >= tall * 9 && r.h >= 32).then_some(r)
}

/// Why calibration failed, without keeping the frame.
fn magenta_diagnosis(rgb: &[u8], w: usize, h: usize) -> String {
    let n = rgb.chunks(3).filter(|p| p.len() == 3 && is_magenta(p)).count();
    format!("{n} magenta pixels on a {w}x{h} capture")
}

/// Frame numbers decoded from the screen, with the time each capture arrived.
pub struct Recorder {
    child: Child,
    frames: Arc<Mutex<Vec<(Instant, u32)>>>,
    thread: Option<JoinHandle<()>>,
}

impl Recorder {
    /// Records the strip `bar` (the counter bar's middle half) for `seconds`.
    pub fn start(device: &str, bar: Region, seconds: f64) -> Result<Recorder> {
        let crop = format!("format=rgb24,crop={}:{}:{}:{}", bar.w, bar.h, bar.x, bar.y);
        let mut child = Command::new("ffmpeg")
            .args(["-hide_banner", "-loglevel", "error", "-f", "avfoundation", "-framerate", "60", "-pixel_format", "bgr0"])
            .args(["-capture_cursor", "0", "-i"])
            .arg(format!("{device}:none"))
            // passthrough: the input's time base claims 1000k fps, and constant
            // frame rate output would duplicate every capture thousands of times.
            .args([
                "-t",
                &format!("{seconds:.2}"),
                "-vf",
                &crop,
                "-fps_mode",
                "passthrough",
                "-f",
                "rawvideo",
                "-pix_fmt",
                "rgb24",
                "pipe:1",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?;
        let mut out = child.stdout.take().ok_or("ffmpeg has no stdout")?;
        let frames = Arc::new(Mutex::new(Vec::new()));
        let sink = frames.clone();
        let thread = std::thread::spawn(move || {
            let mut buf = vec![0u8; bar.w * bar.h * 3];
            while out.read_exact(&mut buf).is_ok() {
                let n = decode_bar(&buf, bar.w, bar.h);
                sink.lock().unwrap().push((Instant::now(), n));
            }
        });
        Ok(Recorder { child, frames, thread: Some(thread) })
    }

    /// Waits until ffmpeg delivers its first frame (avfoundation takes a moment
    /// to start).
    pub fn wait_ready(&self, timeout: Duration) -> bool {
        let until = Instant::now() + timeout;
        while Instant::now() < until {
            if !self.frames.lock().unwrap().is_empty() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        false
    }

    pub fn finish(mut self) -> Vec<(Instant, u32)> {
        let _ = self.child.kill();
        let _ = self.child.wait();
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
        std::mem::take(&mut *self.frames.lock().unwrap())
    }
}

/// Reads the 16 blocks across the middle row: white is 1, most significant
/// bit on the left (see `bench::render`).
pub fn decode_bar(rgb: &[u8], w: usize, h: usize) -> u32 {
    let y = h / 2;
    let mut n = 0u32;
    for k in 0..16 {
        let x = ((2 * k + 1) * w) / 32;
        let p = &rgb[(y * w + x) * 3..(y * w + x) * 3 + 3];
        let lum = (p[0] as u32 * 3 + p[1] as u32 * 6 + p[2] as u32) / 10;
        n = n << 1 | u32::from(lum > 128);
    }
    n
}

#[derive(Debug, Default, serde::Serialize)]
pub struct Displayed {
    /// Captures that decoded to a frame of this run.
    pub captured: usize,
    /// Distinct frames seen on screen.
    pub distinct: usize,
    pub displayed_fps: f64,
    /// Frames the bench sent that no capture saw, between the first and last
    /// seen.
    pub missed_sent: usize,
    pub span_s: f64,
    /// Captures that decoded to an implausible number (misreads).
    pub rejected: usize,
}

/// `sent` holds the frame numbers the bench sent (1-based, as drawn).
pub fn analyze(frames: &[(Instant, u32)], sent: &[u32]) -> Displayed {
    // A misread bar gives a random number: keep a capture only when it moves
    // forward by a plausible step from the last one kept. A long run of
    // rejections means the anchor itself was a misread, so start over.
    const MAX_STEP: u32 = 30;
    let max = sent.iter().copied().max().unwrap_or(0);
    let mut seen: Vec<(Instant, u32)> = Vec::new();
    let mut rejected = 0;
    let mut in_a_row = 0;
    for &(at, n) in frames {
        let plausible = n != 0 && n <= max && seen.last().is_none_or(|&(_, p)| n >= p && n <= p + MAX_STEP);
        if !plausible && n != 0 && n <= max && in_a_row >= 15 {
            seen.retain(|&(_, p)| p < n);
        } else if !plausible {
            if n != 0 {
                rejected += 1;
                in_a_row += 1;
            }
            continue;
        }
        in_a_row = 0;
        seen.push((at, n));
    }
    let (Some(&(t0, first)), Some(&(t1, last))) = (seen.first(), seen.last()) else { return Displayed::default() };
    let mut distinct: Vec<u32> = seen.iter().map(|&(_, n)| n).collect();
    distinct.dedup();
    let span = (t1 - t0).as_secs_f64();
    let missed = sent.iter().filter(|&&n| n >= first && n <= last && distinct.binary_search(&n).is_err()).count();
    Displayed {
        captured: seen.len(),
        distinct: distinct.len(),
        displayed_fps: if span > 0.0 { ((distinct.len() - 1) as f64 / span * 10.0).round() / 10.0 } else { 0.0 },
        missed_sent: missed,
        rejected,
        span_s: (span * 100.0).round() / 100.0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_the_bar_drawn_by_render() {
        let (w, h) = (320, 180);
        let mut px = vec![0u8; w * h * 4];
        let mut row = vec![0u8; w * 4];
        crate::bench::render(&mut px, &mut row, w, h, 0xA5C3);
        // Take row 4 (inside the bar) as a 1-row RGB strip.
        let strip: Vec<u8> = px[4 * w * 4..5 * w * 4].chunks(4).flat_map(|p| [p[0], p[1], p[2]]).collect();
        assert_eq!(decode_bar(&strip, w, 1), 0xA5C3);
    }

    #[test]
    fn finds_a_magenta_box() {
        let (w, h) = (200, 100);
        let mut rgb = vec![0u8; w * h * 3];
        for y in 20..80 {
            for x in 50..150 {
                rgb[(y * w + x) * 3..(y * w + x) * 3 + 3].copy_from_slice(&[240, 60, 230]);
            }
        }
        assert_eq!(magenta_box(&rgb, w, h), Some(Region { x: 50, y: 20, w: 100, h: 60 }));
        // Stray magenta elsewhere (text, icons) does not move the box.
        for (x, y) in [(3, 3), (199, 99), (10, 50), (160, 25)] {
            rgb[(y * w + x) * 3..(y * w + x) * 3 + 3].copy_from_slice(&[250, 10, 250]);
        }
        assert_eq!(magenta_box(&rgb, w, h), Some(Region { x: 50, y: 20, w: 100, h: 60 }));
        assert_eq!(magenta_box(&vec![0u8; w * h * 3], w, h), None);
    }

    #[test]
    fn parses_the_calibration_ppm() {
        let (w, h, body) = parse_ppm(b"P6\n2 1\n255\n\xff\x00\xff\x00\x00\x00").unwrap();
        assert_eq!((w, h, body), (2, 1, &[0xff, 0, 0xff, 0, 0, 0][..]));
        // A body byte that looks like whitespace is a pixel, not more header.
        let (_, _, body) = parse_ppm(b"P6 1 1 255 \x0a\x0d\x20").unwrap();
        assert_eq!(body, b"\x0a\x0d\x20");
        assert!(parse_ppm(b"P3\n2 1\n255\n255 0 255 0 0 0\n").is_err());
        assert!(parse_ppm(b"P6\n2 1\n255\n\xff\x00\xff").is_err());
        assert!(parse_ppm(b"P6\n2 1\n65535\n\xff\x00\xff\x00\x00\x00\xff\x00\xff\x00\x00\x00").is_err());
        assert!(parse_ppm(b"P6\n2 1\n255").is_err());
        assert!(parse_ppm(b"P62 1\n255\n\xff\x00\xff\x00\x00\x00").is_err());
    }

    #[test]
    fn analyzes_repeats_gaps_and_noise() {
        let t = Instant::now();
        let at = |ms: u64| t + Duration::from_millis(ms);
        let frames = [(at(0), 1), (at(16), 1), (at(33), 2), (at(50), 40000), (at(66), 4), (at(83), 5)];
        let d = analyze(&frames, &[1, 2, 3, 4, 5]);
        assert_eq!(d.captured, 5);
        assert_eq!(d.distinct, 4);
        assert_eq!(d.missed_sent, 1);
        assert_eq!(d.span_s, 0.08);
        assert_eq!(d.rejected, 1);
        // A misread anchor (250) is dropped once the real frames keep disagreeing.
        let mut frames = vec![(at(0), 250u32)];
        frames.extend((1..=40).map(|n| (at(n as u64 * 16), n)));
        let d = analyze(&frames, &(1..=300).collect::<Vec<u32>>());
        assert!(d.distinct >= 20, "{d:?}");
    }
}
