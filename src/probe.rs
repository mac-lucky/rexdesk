//! `rexdesk probe-input`: shows and logs every mouse and keyboard event the pane
//! receives with pixel mouse reports (1016), any-motion tracking (1003), focus
//! events and the Kitty keyboard protocol (all flags), so we know what a remote
//! desktop can forward: key releases, which Cmd and Option combos Rex lets
//! through, and whether mouse coordinates are pixels.

use crate::Result;
use crate::term::events::{Event, KeyKind, decode};
use crate::term::input::{self, Parser, Token};
use crate::term::tty::Terminal;
use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::time::{Duration, Instant};

const MODES_ON: &str = "\x1b[?1000h\x1b[?1002h\x1b[?1003h\x1b[?1006h\x1b[?1016h\x1b[?1004h\x1b[?2004h";
const MODES_OFF: &str = "\x1b[<u\x1b[?2004l\x1b[?1004l\x1b[?1016l\x1b[?1006l\x1b[?1003l\x1b[?1002l\x1b[?1000l";
/// Disambiguate, report event types, alternate keys, all keys as escapes, text.
const KITTY_FLAGS: u32 = 31;

fn escape(raw: &[u8]) -> String {
    raw.iter().map(|&b| if (0x20..0x7f).contains(&b) { (b as char).to_string() } else { format!("\\x{b:02x}") }).collect()
}

fn raw_of(tok: &Token) -> Vec<u8> {
    match tok {
        Token::Csi { raw, .. } => raw.clone(),
        Token::Apc(s) => format!("\x1b_{s}\x1b\\").into_bytes(),
        Token::Paste(b) => b.clone(),
        Token::Alt(b) => vec![0x1b, *b],
        Token::Byte(b) => vec![*b],
    }
}

#[derive(Default, serde::Serialize)]
struct Summary {
    kitty_flags_before: Option<u32>,
    kitty_flags_after_push: Option<u32>,
    key_events: BTreeMap<String, u64>,
    modifiers_seen: BTreeSet<String>,
    super_combos: BTreeSet<String>,
    alt_combos: BTreeSet<String>,
    legacy_keys: BTreeSet<String>,
    mouse_buttons: BTreeSet<String>,
    mouse_motion_events: u64,
    mouse_max_xy: (u32, u32),
    pane_pixels: (usize, usize),
    focus_in: u64,
    focus_out: u64,
    pastes: u64,
}

pub fn run() -> Result<()> {
    let mut t = Terminal::open()?;
    let pane = t.size()?;
    let path = crate::cache_dir()?.join(format!("probe-{}.jsonl", crate::unix_now()));
    let mut log = std::fs::File::create(&path)?;
    let rx = input::spawn_reader();
    let mut parser = Parser::default();
    let mut sum = Summary { pane_pixels: (pane.width, pane.height), ..Default::default() };
    let mut queries = 0;

    t.write(MODES_ON);
    t.write(&format!("\x1b[?u\x1b[>{KITTY_FLAGS}u\x1b[?u"));
    // Before any input arrives: the first key must already come Kitty-encoded.
    t.flush();
    let header = [
        "rexdesk probe-input: Ctrl+Q ends (Ctrl+C and Esc are logged, not quit).",
        "Try: letters, hold one key ~1 s, Shift/Ctrl/Option/Cmd alone, Cmd+C/V/A/Z/F/S/T/K,",
        "Option+letters, Ctrl+letters, F1-F12, arrows, Esc, Tab; click, right-click, drag, scroll, move.",
        "Do not press Cmd+W or Cmd+Q: Rex may close the pane or quit.",
    ];
    let log_top = header.len() + 2;
    let log_rows = pane.rows.saturating_sub(log_top + 1).max(1);
    let mut lines: Vec<String> = Vec::new();
    let mut motion_line = String::new();
    let start = Instant::now();
    // The header shows before the first event, not with it.
    let mut redraw = true;

    loop {
        let toks = match rx.recv_timeout(Duration::from_millis(250)) {
            Ok((_, bytes)) => parser.feed(&bytes),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => parser.flush_escape().into_iter().collect(),
            Err(_) => break,
        };
        let mut quit = false;
        for tok in toks {
            let ev = decode(&tok);
            let desc = describe(&ev);
            let ms = start.elapsed().as_millis();
            match &ev {
                Event::KittyFlags(f) => {
                    if queries == 0 {
                        sum.kitty_flags_before = Some(*f)
                    } else {
                        sum.kitty_flags_after_push = Some(*f)
                    }
                    queries += 1;
                }
                Event::Key { name, mods, kind, .. } => {
                    *sum.key_events.entry(format!("{kind:?}").to_lowercase()).or_default() += 1;
                    sum.modifiers_seen.extend(mods.iter().map(|m| m.to_string()));
                    let combo = format!("{}+{name}", mods.join("+"));
                    if mods.contains(&"super") {
                        sum.super_combos.insert(combo.clone());
                    }
                    if mods.contains(&"alt") {
                        sum.alt_combos.insert(combo);
                    }
                    if quits(name, mods, *kind) {
                        quit = true;
                    }
                }
                Event::Mouse { button, action, x, y, .. } => {
                    sum.mouse_max_xy = (sum.mouse_max_xy.0.max(*x), sum.mouse_max_xy.1.max(*y));
                    if *action == "motion" {
                        sum.mouse_motion_events += 1;
                    }
                    if *action != "motion" || button != "none" {
                        sum.mouse_buttons.insert(format!("{button} {action}"));
                    }
                }
                Event::Focus(true) => sum.focus_in += 1,
                Event::Focus(false) => sum.focus_out += 1,
                Event::Paste(_) => sum.pastes += 1,
                Event::Legacy(k) => {
                    sum.legacy_keys.insert(k.clone());
                    if k == "ctrl+q" {
                        quit = true;
                    }
                }
                Event::Other => {}
            }
            let raw = escape(&raw_of(&tok));
            let is_hover = matches!(&ev, Event::Mouse { action: "motion", button, .. } if button == "none");
            if !is_hover {
                writeln!(log, "{}", serde_json::json!({ "ms": ms as u64, "raw": raw, "event": desc }))?;
            }
            if matches!(ev, Event::Mouse { action: "motion", .. }) {
                motion_line = format!("last motion: {desc}   ({} motion events)", sum.mouse_motion_events);
            } else {
                lines.push(format!("{ms:>7} ms  {desc:<44} {raw}"));
            }
            redraw = true;
        }
        if redraw {
            t.write("\x1b[?2026h\x1b[H\x1b[2J");
            for (i, h) in header.iter().enumerate() {
                t.write(&format!("\x1b[{};1H{h}", i + 1));
            }
            t.write(&format!(
                "\x1b[{};1Hpane {}x{} px, kitty keyboard flags: {:?} -> {:?}",
                header.len() + 1,
                pane.width,
                pane.height,
                sum.kitty_flags_before,
                sum.kitty_flags_after_push
            ));
            for (i, l) in lines.iter().rev().take(log_rows).rev().enumerate() {
                let l: String = l.chars().take(pane.cols.saturating_sub(1)).collect();
                t.write(&format!("\x1b[{};1H{l}", log_top + 1 + i));
            }
            t.write(&format!("\x1b[{};1H{motion_line}", pane.rows));
            t.write("\x1b[?2026l");
            t.flush();
            redraw = false;
        }
        if quit {
            break;
        }
    }
    t.close(MODES_OFF);
    let sum_path = path.with_extension("json");
    std::fs::write(&sum_path, serde_json::to_vec_pretty(&sum)?)?;
    println!("{}", serde_json::to_string_pretty(&sum)?);
    println!("events: {}\nsummary: {}", path.display(), sum_path.display());
    Ok(())
}

/// Ctrl+Q press. Flags 31 report lock modifiers too, so Caps Lock or Num Lock
/// being on must not keep the probe from ending.
fn quits(name: &str, mods: &[&str], kind: KeyKind) -> bool {
    name == "q" && kind == KeyKind::Press && mods.contains(&"ctrl") && mods.iter().all(|m| matches!(*m, "ctrl" | "caps_lock" | "num_lock"))
}

fn describe(ev: &Event) -> String {
    match ev {
        Event::Key { name, mods, kind, text } => {
            let m = if mods.is_empty() { String::new() } else { format!("{}+", mods.join("+")) };
            let t = text.as_ref().map(|t| format!(" text={t:?}")).unwrap_or_default();
            format!("key {m}{name} {kind:?}{t}").to_lowercase()
        }
        Event::Mouse { button, mods, action, x, y } => {
            let m = if mods.is_empty() { String::new() } else { format!("{}+", mods.join("+")) };
            format!("mouse {m}{button} {action} at {x},{y}")
        }
        Event::Focus(i) => format!("focus {}", if *i { "in" } else { "out" }),
        Event::KittyFlags(f) => format!("kitty keyboard flags {f}"),
        Event::Paste(n) => format!("paste {n} bytes"),
        Event::Legacy(k) => format!("legacy {k}"),
        Event::Other => "other".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(raw: &[u8]) -> (String, Vec<&'static str>, KeyKind) {
        let toks = Parser::default().feed(raw);
        let Event::Key { name, mods, kind, .. } = decode(&toks[0]) else { panic!("not a key") };
        (name, mods, kind)
    }

    #[test]
    fn ctrl_q_quits_with_lock_keys_on() {
        for raw in [&b"\x1b[113;5u"[..], b"\x1b[113;69u", b"\x1b[113;133u", b"\x1b[113;197u"] {
            let (name, mods, kind) = key(raw);
            assert!(quits(&name, &mods, kind), "{mods:?}");
        }
        // Release, other modifiers and other keys keep logging.
        for raw in [&b"\x1b[113;5:3u"[..], b"\x1b[113;7u", b"\x1b[113;13u", b"\x1b[113;65u", b"\x1b[99;5u"] {
            let (name, mods, kind) = key(raw);
            assert!(!quits(&name, &mods, kind), "{name} {mods:?} {kind:?}");
        }
    }
}
