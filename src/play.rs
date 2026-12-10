//! `rexdesk play <file>`: plays an H.264 or HEVC elementary stream (Annex B,
//! as `ffmpeg -f h264` / `-f hevc` writes) through the same decoder and screen a
//! remote session uses. Tests the decode-to-pane path without a host.

use crate::Result;
use crate::screen::Screen;
use crate::term::events::{self, Event};
use crate::term::input::Token;
use crate::video::annexb::{self, Codec, Kind};
use crate::video::vt::Decoder;
use std::time::{Duration, Instant};

pub struct Options {
    path: String,
    fps: u32,
    looped: bool,
    codec: Codec,
}

impl Options {
    pub fn parse(args: &[String]) -> Result<Options> {
        let mut path = None;
        let (mut fps, mut looped, mut codec) = (60, false, None);
        let mut it = args.iter();
        while let Some(a) = it.next() {
            match a.as_str() {
                "--fps" => fps = it.next().ok_or("--fps needs a value")?.parse()?,
                "--loop" => looped = true,
                "--codec" => {
                    codec = Some(match it.next().map(String::as_str) {
                        Some("h264") => Codec::H264,
                        Some("hevc") => Codec::Hevc,
                        _ => return Err("--codec is h264 or hevc".into()),
                    })
                }
                p if !p.starts_with("--") && path.is_none() => path = Some(p.to_string()),
                _ => return Err(format!("unknown option {a}").into()),
            }
        }
        let path: String = path.ok_or("play needs a file")?;
        let codec = match codec {
            Some(c) => c,
            None if path.ends_with(".hevc") || path.ends_with(".h265") || path.ends_with(".265") => Codec::Hevc,
            None => Codec::H264,
        };
        if fps == 0 {
            return Err("--fps must not be zero".into());
        }
        Ok(Options { path, fps, looped, codec })
    }
}

pub fn run(o: Options) -> Result<()> {
    let data = std::fs::read(&o.path)?;
    let nals = annexb::split(&data);
    let aus = annexb::access_units(o.codec, &nals);
    if aus.is_empty() {
        return Err("no pictures in the file".into());
    }
    let is_idr = |au: &Vec<&[u8]>| au.iter().any(|n| matches!(o.codec.kind(n), Kind::Slice { idr: true, .. }));
    // Pixel mouse reports, so a click shows where it lands in the stream.
    let mut screen = Screen::open("\x1b[?1000h\x1b[?1006h\x1b[?1016h", "\x1b[?1016l\x1b[?1006l\x1b[?1000l")?;
    let mut last_click = String::new();
    let mut dec = Decoder::new(o.codec);
    let period = Duration::from_secs_f64(1.0 / o.fps as f64);
    let start = Instant::now();
    let mut n: u64 = 0;
    let mut decode_ms = 0.0f64;
    let mut err = None;
    'outer: loop {
        for au in &aus {
            let deadline = start + period * n as u32;
            let wait = deadline.saturating_duration_since(Instant::now());
            for tok in screen.poll(wait) {
                if matches!(tok, Token::Byte(b'q' | 3 | 0x1b)) {
                    break 'outer;
                }
                if let Event::Mouse { action: "press", x, y, .. } = events::decode(&tok)
                    && let Some((sw, sh)) = dec.stream_size()
                    && let Some((px, py)) = screen.to_stream(x, y, sw, sh)
                {
                    last_click = format!("  click -> {px},{py}");
                }
            }
            n += 1;
            // Scale in the decoder to what the pane shows; a new size takes a new
            // session, which needs an IDR picture to start from.
            if let Some((sw, sh)) = dec.stream_size() {
                let want = screen.display_size(sw, sh);
                if is_idr(au) {
                    dec.set_output_size(if want == (sw, sh) { None } else { Some(want) });
                }
            }
            let t0 = Instant::now();
            match dec.decode(au) {
                Ok(Some(frame)) => {
                    decode_ms = decode_ms * 0.9 + t0.elapsed().as_secs_f64() * 100.0;
                    let (sw, sh) = dec.stream_size().unwrap_or((0, 0));
                    let fps = screen.fps();
                    let status = format!(
                        " play {sw}x{sh} -> {}x{}  {fps} fps shown  dropped {}  decode {decode_ms:.1} ms{last_click}   q quits",
                        frame.width(),
                        frame.height(),
                        screen.dropped
                    );
                    screen.set_status(status);
                    if let Err(e) = screen.present(&frame) {
                        err = Some(e);
                        break 'outer;
                    }
                }
                Ok(None) => {}
                Err(e) => {
                    err = Some(e);
                    break 'outer;
                }
            }
        }
        if !o.looped {
            break;
        }
    }
    let (shown, dropped) = (screen.shown, screen.dropped);
    screen.close();
    println!("{n} pictures decoded, {shown} shown, {dropped} dropped while the terminal was busy");
    match err {
        Some(e) => Err(e),
        None => Ok(()),
    }
}
