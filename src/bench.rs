//! `rexdesk bench`: how many full frames per second this pane takes over Kitty
//! graphics shared memory, at the sizes a remote desktop stream would use.
//!
//! Each frame goes into a new shm object and is placed with `q=0`, so the
//! terminal answers OK once it has read it. Like a real stream, a frame is
//! dropped instead of queued while `MAX_IN_FLIGHT` frames wait for that OK, so a
//! slow terminal shows up as dropped frames, not as gigabytes of queued shm.

use crate::Result;
use crate::cpu::{self, Meter, Usage};
use crate::record;
use crate::term::input::{self, Parser, Token};
use crate::term::kitty::{self, Cells, Placer, Shm};
use crate::term::tty::{Size, Terminal};
use std::collections::HashMap;
use std::sync::mpsc::Receiver;
use std::time::{Duration, Instant};

const MAX_IN_FLIGHT: usize = 3;
const ACK_WAIT: Duration = Duration::from_secs(3);

pub struct Options {
    pub fps: u32,
    pub seconds: u32,
    pub sizes: Vec<(usize, usize)>,
    /// Also count the frames that reached the screen (see `record`).
    pub record: bool,
}

impl Options {
    pub fn parse(args: &[String]) -> Result<Options> {
        let mut o = Options { fps: 60, seconds: 5, sizes: vec![(1520, 855), (1920, 1080), (2560, 1440)], record: false };
        let mut it = args.iter();
        while let Some(a) = it.next() {
            let mut val = || it.next().ok_or_else(|| format!("{a} needs a value"));
            match a.as_str() {
                "--fps" => o.fps = val()?.parse()?,
                "--seconds" => o.seconds = val()?.parse()?,
                "--sizes" => o.sizes = parse_sizes(val()?)?,
                "--record" => o.record = true,
                _ => return Err(format!("unknown option {a}").into()),
            }
        }
        if o.fps == 0 || o.seconds == 0 || o.sizes.is_empty() {
            return Err("--fps, --seconds and --sizes must not be zero or empty".into());
        }
        Ok(o)
    }
}

fn parse_sizes(s: &str) -> Result<Vec<(usize, usize)>> {
    s.split(',')
        .map(|p| {
            let (w, h) = p.trim().split_once('x').ok_or_else(|| format!("size {p:?} is not WxH"))?;
            let (w, h): (usize, usize) = (w.parse()?, h.parse()?);
            if w < 64 || h < 64 {
                return Err(format!("size {p:?} is too small").into());
            }
            Ok((w, h))
        })
        .collect()
}

#[derive(serde::Serialize)]
struct Report {
    pane: Size,
    graphics_query: Option<String>,
    shm_query: Option<String>,
    runs: Vec<Run>,
    aborted: bool,
}

#[derive(Default, serde::Serialize)]
struct Stats {
    p50: f64,
    p95: f64,
    max: f64,
}

fn stats(mut v: Vec<f64>) -> Stats {
    if v.is_empty() {
        return Stats::default();
    }
    v.sort_by(f64::total_cmp);
    let at = |q: f64| (v[((v.len() - 1) as f64 * q).round() as usize] * 100.0).round() / 100.0;
    Stats { p50: at(0.5), p95: at(0.95), max: at(1.0) }
}

#[derive(serde::Serialize)]
struct Run {
    width: usize,
    height: usize,
    megapixels: f64,
    cells: (usize, usize),
    target_fps: u32,
    frames_due: u64,
    frames_sent: u64,
    frames_dropped: u64,
    frames_acked: u64,
    acked_fps: f64,
    megabytes_per_second: f64,
    ack_latency_ms: Stats,
    render_ms: Stats,
    write_ms: Stats,
    errors: Vec<String>,
    cpu: Vec<Usage>,
    pane: Size,
    screen_region: Option<record::Region>,
    displayed: Option<record::Displayed>,
}

/// Frames waiting for their OK, and what the OKs said.
#[derive(Default)]
struct Tally {
    sent_at: HashMap<u32, Instant>,
    acked: u64,
    latency_ms: Vec<f64>,
    first: Option<Instant>,
    last: Option<Instant>,
    errors: Vec<String>,
}

impl Tally {
    fn take(&mut self, replies: Vec<(Instant, u32, String)>) {
        for (at, id, msg) in replies {
            let Some(s) = self.sent_at.remove(&id) else { continue };
            if msg == "OK" {
                self.acked += 1;
                self.latency_ms.push(at.saturating_duration_since(s).as_secs_f64() * 1000.0);
                self.first.get_or_insert(at);
                self.last = Some(at);
            } else if self.errors.len() < 5 {
                self.errors.push(msg);
            }
        }
    }
}

struct Io {
    rx: Receiver<(Instant, Vec<u8>)>,
    parser: Parser,
    aborted: bool,
}

impl Io {
    /// Graphics replies received so far, with their arrival time; sets
    /// `aborted` on q, Escape or Ctrl+C.
    fn poll(&mut self, wait: Duration) -> Vec<(Instant, u32, String)> {
        let mut out = Vec::new();
        let mut first = true;
        loop {
            let msg = if first && !wait.is_zero() { self.rx.recv_timeout(wait).ok() } else { self.rx.try_recv().ok() };
            first = false;
            let Some((at, bytes)) = msg else { break };
            for tok in self.parser.feed(&bytes) {
                match tok {
                    Token::Apc(s) => {
                        if let Some((id, m)) = input::graphics_reply(&s) {
                            out.push((at, id, m.to_string()));
                        }
                    }
                    Token::Byte(b'q' | 3 | 0x1b) => self.aborted = true,
                    _ => {}
                }
            }
        }
        out
    }
}

pub fn run(o: Options) -> Result<()> {
    let device = if o.record { Some(record::screen_device()?) } else { None };
    let mut t = Terminal::open()?;
    let mut io = Io { rx: input::spawn_reader(), parser: Parser::default(), aborted: false };
    // A pane opened with the command already running reports 80x24 until Rex
    // has sized it, so the size is read per run, after this settles.
    std::thread::sleep(Duration::from_millis(400));
    let (graphics_query, shm_query) = query_support(&mut t, &mut io)?;
    let procs = cpu::rex_processes();
    let mut runs = Vec::new();
    let mut next_id = 1000u32;
    if shm_query.as_deref() == Some("OK") {
        for &(w, h) in &o.sizes {
            let pane = t.size()?;
            runs.push(run_one(&mut t, &mut io, pane, w, h, &o, &mut next_id, &procs, device.as_deref())?);
            if io.aborted {
                break;
            }
            std::thread::sleep(Duration::from_millis(500));
        }
    }
    let pane = t.size()?;
    t.close("");
    kitty::remove_unread();

    let report = Report { pane, graphics_query, shm_query, runs, aborted: io.aborted };
    let path = crate::cache_dir()?.join(format!("bench-{}.json", crate::unix_now()));
    std::fs::write(&path, serde_json::to_vec_pretty(&report)?)?;
    print_summary(&report);
    println!("report: {}", path.display());
    Ok(())
}

/// Asks whether the terminal takes direct and shared-memory transfers, then
/// waits for the primary device attributes reply, which every terminal sends
/// after anything it answers to before it.
fn query_support(t: &mut Terminal, io: &mut Io) -> Result<(Option<String>, Option<String>)> {
    let mut shm = Shm::create(3)?;
    shm.bytes().copy_from_slice(&[255, 0, 0]);
    let name = kitty::base64(shm.finish().as_bytes());
    t.write("\x1b_Gi=31,s=1,v=1,a=q,t=d,f=24;AAAA\x1b\\");
    t.write(&format!("\x1b_Gi=32,s=1,v=1,a=q,t=s,f=24;{name}\x1b\\"));
    t.write("\x1b[c");
    t.flush();
    let (mut direct, mut shared) = (None, None);
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        let left = deadline.saturating_duration_since(Instant::now());
        let Ok((_, bytes)) = io.rx.recv_timeout(left) else { break };
        let mut done = false;
        for tok in io.parser.feed(&bytes) {
            match tok {
                Token::Apc(s) => match input::graphics_reply(&s) {
                    Some((31, m)) => direct = Some(m.to_string()),
                    Some((32, m)) => shared = Some(m.to_string()),
                    _ => {}
                },
                Token::Csi { params, final_byte: b'c', .. } if params.starts_with('?') => done = true,
                _ => {}
            }
        }
        if done {
            break;
        }
    }
    Ok((direct, shared))
}

#[allow(clippy::too_many_arguments)]
fn run_one(
    t: &mut Terminal,
    io: &mut Io,
    pane: Size,
    w: usize,
    h: usize,
    o: &Options,
    next_id: &mut u32,
    procs: &[cpu::Proc],
    device: Option<&str>,
) -> Result<Run> {
    let status_row = pane.rows.max(2);
    let cells = kitty::fit(w, h, pane.cell_width(), pane.cell_height(), pane.cols.max(1), status_row - 1);
    let period = Duration::from_secs_f64(1.0 / o.fps as f64);
    let due = o.fps as u64 * o.seconds as u64;
    let mut placer = Placer::default();
    let mut tally = Tally::default();
    let (mut render_ms, mut write_ms) = (Vec::new(), Vec::new());
    let (mut sent, mut dropped) = (0u64, 0u64);
    let mut sent_numbers = Vec::new();
    let mut bg_row = vec![0u8; w * 4];

    t.write("\x1b[2J");
    t.flush();
    let (recorder, screen_region) = match device {
        Some(dev) => {
            let (rec, region) = start_recording(t, &mut placer, next_id, h, cells, dev, o.seconds)?;
            (Some(rec), Some(region))
        }
        None => (None, None),
    };
    let meter = Meter::start(procs);
    let start = Instant::now();

    for n in 0..due {
        let deadline = start + period * n as u32;
        let now = Instant::now();
        if deadline > now {
            tally.take(io.poll(deadline - now));
            let left = deadline.saturating_duration_since(Instant::now());
            if !left.is_zero() {
                std::thread::sleep(left);
            }
        } else {
            tally.take(io.poll(Duration::ZERO));
        }
        if io.aborted {
            break;
        }
        if tally.sent_at.len() >= MAX_IN_FLIGHT {
            dropped += 1;
            continue;
        }
        let t0 = Instant::now();
        let mut shm = Shm::create(w * h * 4)?;
        // Drawn 1-based, so a black or calibration bar (0) never counts as a frame.
        render(shm.bytes(), &mut bg_row, w, h, n + 1);
        let name = shm.finish();
        let t1 = Instant::now();
        let id = *next_id;
        *next_id += 1;
        t.write("\x1b[?2026h");
        placer.place(t, &name, id, w, h, Cells { row: 0, ..cells });
        if n % 6 == 0 {
            let elapsed = start.elapsed().as_secs_f64().max(1e-3);
            t.write(&format!(
                "\x1b[{status_row};1H\x1b[2K {w}x{h}  frame {n}/{due}  acked {acked}  dropped {dropped}  {:.1} fps acked   q quits",
                tally.acked as f64 / elapsed,
                acked = tally.acked,
            ));
        }
        t.write("\x1b[?2026l");
        t.flush();
        let t2 = Instant::now();
        tally.sent_at.insert(id, t2);
        sent += 1;
        sent_numbers.push(n as u32 + 1);
        render_ms.push((t1 - t0).as_secs_f64() * 1000.0);
        write_ms.push((t2 - t1).as_secs_f64() * 1000.0);
    }
    let wait_until = Instant::now() + ACK_WAIT;
    while !tally.sent_at.is_empty() && Instant::now() < wait_until && !io.aborted {
        tally.take(io.poll(Duration::from_millis(50)));
    }
    let cpu = meter.stop();
    let displayed = recorder.map(|r| record::analyze(&r.finish(), &sent_numbers));
    placer.delete(t);
    t.write("\x1b[2J");
    t.flush();
    let Tally { acked, latency_ms, first, last, mut errors, .. } = tally;
    if acked == 0 && errors.is_empty() {
        errors.push("the terminal sent no OK for any frame".into());
    }

    let window = match (first, last) {
        (Some(a), Some(b)) if b > a => (b - a).as_secs_f64(),
        _ => 0.0,
    };
    let acked_fps = if window > 0.0 { (acked.saturating_sub(1)) as f64 / window } else { 0.0 };
    Ok(Run {
        width: w,
        height: h,
        megapixels: ((w * h) as f64 / 1e4).round() / 100.0,
        cells: (cells.cols, cells.rows),
        target_fps: o.fps,
        frames_due: due,
        frames_sent: sent,
        frames_dropped: dropped,
        frames_acked: acked,
        acked_fps: (acked_fps * 10.0).round() / 10.0,
        megabytes_per_second: (acked_fps * (w * h * 4) as f64 / 1e5).round() / 10.0,
        ack_latency_ms: stats(latency_ms),
        render_ms: stats(render_ms),
        write_ms: stats(write_ms),
        errors,
        cpu,
        pane,
        screen_region,
        displayed,
    })
}

/// Places a magenta frame in the run's cell box, finds it on screen and starts
/// recording the counter bar inside it. Any image size fills the same box, as
/// the terminal stretches it to `c` x `r` cells.
#[allow(clippy::too_many_arguments)]
fn start_recording(
    t: &mut Terminal,
    placer: &mut Placer,
    next_id: &mut u32,
    h: usize,
    cells: Cells,
    device: &str,
    seconds: u32,
) -> Result<(record::Recorder, record::Region)> {
    let (cw, ch) = (64, 36);
    let mut shm = Shm::create(cw * ch * 4)?;
    for p in shm.bytes().chunks_mut(4) {
        p.copy_from_slice(&[255, 0, 255, 255]);
    }
    let name = shm.finish();
    placer.place(t, &name, *next_id, cw, ch, cells);
    *next_id += 1;
    t.flush();
    std::thread::sleep(Duration::from_millis(400));
    let region = record::find_magenta(device)?;
    let bar_px = (region.h * (h / 20).max(8) / h).max(4);
    let bar = record::Region { x: region.x + 2, y: region.y + bar_px / 4, w: region.w.saturating_sub(4).max(32), h: (bar_px / 2).max(2) };
    let rec = record::Recorder::start(device, bar, seconds as f64 + 3.0)?;
    if !rec.wait_ready(Duration::from_secs(5)) {
        rec.finish();
        return Err("ffmpeg recorded no frame within 5 s (Screen Recording permission?)".into());
    }
    Ok((rec, region))
}

/// Moving stripes, a frame counter as a 16-bit bar code along the top (so a
/// screen recording can tell which frames reached the display) and a white
/// square crossing the frame, which makes stutter easy to see.
pub(crate) fn render(px: &mut [u8], row: &mut [u8], w: usize, h: usize, n: u64) {
    let stride = w * 4;
    let shift = n as usize * 8;
    for x in 0..w {
        let ramp = (x * 255 / w) as u8;
        let c = if ((x + shift) / 32).is_multiple_of(2) { [ramp, 40, 255 - ramp, 255] } else { [20, ramp, 120, 255] };
        row[x * 4..x * 4 + 4].copy_from_slice(&c);
    }
    for y in 0..h {
        px[y * stride..(y + 1) * stride].copy_from_slice(row);
    }
    let bar_h = (h / 20).max(8);
    let bit_w = w / 16;
    for x in 0..w {
        let bit = (x / bit_w.max(1)).min(15);
        let on = (n >> (15 - bit)) & 1 == 1;
        let v = if on { 255 } else { 0 };
        row[x * 4..x * 4 + 4].copy_from_slice(&[v, v, v, 255]);
    }
    for y in 0..bar_h {
        px[y * stride..(y + 1) * stride].copy_from_slice(row);
    }
    let sq = h / 5;
    let x0 = (n as usize * 12) % (w - sq);
    let y0 = (h - sq) / 2;
    for y in y0..y0 + sq {
        px[y * stride + x0 * 4..y * stride + (x0 + sq) * 4].fill(255);
    }
}

fn print_summary(r: &Report) {
    println!("pane: {}x{} cells, {}x{} px", r.pane.cols, r.pane.rows, r.pane.width, r.pane.height);
    println!("graphics query: {:?}, shared memory query: {:?}", r.graphics_query, r.shm_query);
    if r.shm_query.as_deref() != Some("OK") {
        println!("shared memory transfers are not available here: nothing measured");
        return;
    }
    println!(
        "{:>10} {:>5} {:>9} {:>6} {:>6} {:>6} {:>7} {:>6} {:>14} {:>13}  cpu % (rex-server summed)",
        "size", "Mpx", "box px", "sent", "drop", "acked", "fps", "MB/s", "ack p50/p95 ms", "shown fps/miss"
    );
    for run in &r.runs {
        let mut cpu: Vec<(String, f64)> = Vec::new();
        for u in &run.cpu {
            match cpu.iter_mut().find(|(l, _)| *l == u.label) {
                Some((_, p)) => *p += u.percent,
                None => cpu.push((u.label.clone(), u.percent)),
            }
        }
        let cpu: Vec<String> = cpu.iter().map(|(l, p)| format!("{l} {p:.1}")).collect();
        let shown = run.displayed.as_ref().map(|d| format!("{}/{}", d.displayed_fps, d.missed_sent)).unwrap_or_else(|| "-".into());
        let boxed = run.screen_region.map(|g| format!("{}x{}", g.w, g.h)).unwrap_or_else(|| {
            let (cw, ch) = (run.pane.cell_width(), run.pane.cell_height());
            format!("{:.0}x{:.0}", run.cells.0 as f64 * cw, run.cells.1 as f64 * ch)
        });
        println!(
            "{:>10} {:>5} {:>9} {:>6} {:>6} {:>6} {:>7} {:>6} {:>14} {:>13}  {}",
            format!("{}x{}", run.width, run.height),
            run.megapixels,
            boxed,
            run.frames_sent,
            run.frames_dropped,
            run.frames_acked,
            run.acked_fps,
            run.megabytes_per_second,
            format!("{}/{}", run.ack_latency_ms.p50, run.ack_latency_ms.p95),
            shown,
            cpu.join(", "),
        );
        for e in &run.errors {
            println!("  error: {e}");
        }
    }
    if r.aborted {
        println!("(stopped early)");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_options() {
        let args: Vec<String> = ["--fps", "30", "--sizes", "1520x855, 640x360"].iter().map(|s| s.to_string()).collect();
        let o = Options::parse(&args).unwrap();
        assert_eq!(o.fps, 30);
        assert_eq!(o.seconds, 5);
        assert_eq!(o.sizes, vec![(1520, 855), (640, 360)]);
        assert!(Options::parse(&["--sizes".to_string(), "10x10".to_string()]).is_err());
        assert!(Options::parse(&["--bogus".to_string()]).is_err());
    }

    #[test]
    fn render_writes_the_frame_counter() {
        let (w, h) = (160, 90);
        let mut px = vec![0u8; w * h * 4];
        let mut row = vec![0u8; w * 4];
        render(&mut px, &mut row, w, h, 0b1000_0000_0000_0001);
        // First bit (leftmost block) set, second clear, last set; alpha everywhere.
        assert_eq!(&px[0..4], &[255, 255, 255, 255]);
        assert_eq!(&px[10 * 4..10 * 4 + 4], &[0, 0, 0, 255]);
        assert_eq!(&px[(w - 1) * 4..w * 4], &[255, 255, 255, 255]);
        assert!(px.chunks(4).all(|p| p[3] == 255));
    }

    #[test]
    fn stats_pick_percentiles() {
        let s = stats((1..=100).map(f64::from).collect());
        assert_eq!((s.p50, s.p95, s.max), (51.0, 95.0, 100.0));
    }
}
