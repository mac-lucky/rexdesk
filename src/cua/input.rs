//! The pane's mouse and keyboard as rcdp `interactive_input` events, shaped as
//! cua's own viewer sends them from a browser: a printable key without Ctrl,
//! Cmd or Option is `text_commit`; any other key is `{kind: "key"}` with its
//! DOM key name lowercased and the modifiers held; a key pressed with Cmd goes
//! down and up at once (as the viewer does: macOS may never report its release);
//! the pointer is normalized to the picture (0..1).

use crate::keys;
use crate::screen::Screen;
use crate::term::events::{self, Event, KeyKind};
use crate::term::input::Token;
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::time::{Duration, Instant};

/// Pointer moves at most this often (the viewer's 16 ms).
const MOVE_EVERY: Duration = Duration::from_millis(16);
/// Pixels per wheel notch (Rex reports notches, not pixels).
const SCROLL_STEP: f64 = 40.0;

pub enum Act {
    Events(Vec<Value>),
    Quit,
    /// Ctrl+S: a screenshot to the agent's pane.
    Screenshot,
}

pub struct Input {
    /// What this Mac's Cmd is there: "command" on a Mac guest, "control" elsewhere.
    cmd: &'static str,
    /// Ctrl+S takes a screenshot (an agent pane to send it to exists).
    screenshots: bool,
    keys: BTreeSet<String>,
    buttons: BTreeSet<&'static str>,
    last_move: Option<Instant>,
    /// Where the pointer last was, for letting go of a held button there.
    last_at: (f64, f64),
}

/// The DOM key name (lowercased) for a Kitty key name, or None for keys the
/// guest has no use for (media keys, hyper).
fn dom_key(name: &str, cmd: &str) -> Option<String> {
    if name.chars().count() == 1 {
        return Some(name.to_lowercase());
    }
    let k = match name {
        "enter" | "kp_enter" => "enter",
        "esc" => "escape",
        "tab" => "tab",
        "backspace" => "backspace",
        "space" => "space",
        "insert" | "kp_insert" => "insert",
        "delete" | "kp_delete" => "delete",
        "home" | "kp_home" => "home",
        "end" | "kp_end" => "end",
        "page_up" | "kp_page_up" => "pageup",
        "page_down" | "kp_page_down" => "pagedown",
        "left" | "kp_left" => "arrowleft",
        "right" | "kp_right" => "arrowright",
        "up" | "kp_up" => "arrowup",
        "down" | "kp_down" => "arrowdown",
        "caps_lock" => "capslock",
        "num_lock" => "numlock",
        "scroll_lock" => "scrolllock",
        "print_screen" => "printscreen",
        "pause" => "pause",
        "menu" => "contextmenu",
        "left_shift" | "right_shift" => "shift",
        "left_ctrl" | "right_ctrl" => "control",
        "left_alt" | "right_alt" => "alt",
        // The viewer's metaAsControl: Cmd is Ctrl on a guest that is not a Mac.
        "left_super" | "right_super" => {
            if cmd == "command" {
                "meta"
            } else {
                "control"
            }
        }
        f if f.len() <= 3 && f.starts_with('f') && f[1..].parse::<u8>().is_ok_and(|n| (1..=24).contains(&n)) => f,
        _ => return None,
    };
    Some(k.to_string())
}

/// The character a keypad key types (with Num Lock), for `text_commit`.
fn keypad_text(name: &str) -> Option<&'static str> {
    Some(match name {
        "kp_0" => "0",
        "kp_1" => "1",
        "kp_2" => "2",
        "kp_3" => "3",
        "kp_4" => "4",
        "kp_5" => "5",
        "kp_6" => "6",
        "kp_7" => "7",
        "kp_8" => "8",
        "kp_9" => "9",
        "kp_decimal" => ".",
        "kp_divide" => "/",
        "kp_multiply" => "*",
        "kp_subtract" => "-",
        "kp_add" => "+",
        "kp_equal" => "=",
        "kp_separator" => ",",
        _ => return None,
    })
}

/// Shift, Ctrl, Option, Cmd (either side) and Caps Lock; "left" and "right" alone are arrows.
fn is_modifier(name: &str) -> bool {
    name.starts_with("left_") || name.starts_with("right_") || name == "caps_lock"
}

impl Input {
    pub fn new(cmd: &'static str, screenshots: bool) -> Input {
        Input { cmd, screenshots, keys: BTreeSet::new(), buttons: BTreeSet::new(), last_move: None, last_at: (0.5, 0.5) }
    }

    fn mods(&self, mods: &[&str]) -> Vec<&'static str> {
        let mut out = Vec::new();
        for m in mods {
            let name = match *m {
                "shift" => "shift",
                "ctrl" => "control",
                "alt" => "option",
                "super" => self.cmd,
                _ => continue,
            };
            if !out.contains(&name) {
                out.push(name);
            }
        }
        out
    }

    fn key_json(&self, key: &str, down: bool, mods: &[&'static str], repeat: bool) -> Value {
        json!({ "kind": "key", "key": key, "state": if down { "down" } else { "up" }, "modifiers": mods, "repeat": repeat })
    }

    /// Lets go of every key and button held there (focus lost, session end).
    pub fn release_all(&mut self) -> Vec<Value> {
        let mut out = Vec::new();
        // Plain keys first, then modifiers, as the viewer does.
        let keys = std::mem::take(&mut self.keys);
        let (mods, plain): (Vec<_>, Vec<_>) = keys.into_iter().partition(|k| matches!(k.as_str(), "shift" | "control" | "alt" | "meta"));
        for k in plain.into_iter().chain(mods) {
            out.push(self.key_json(&k, false, &[], false));
        }
        let (x, y) = self.last_at;
        for b in std::mem::take(&mut self.buttons) {
            out.push(json!({ "kind": "pointer", "phase": "up", "button": b, "x_normalized": x, "y_normalized": y, "modifiers": [] }));
        }
        out
    }

    pub fn handle(&mut self, tok: &Token, screen: &Screen) -> Act {
        if let Token::Paste(bytes) = tok {
            // Edit > Paste (bracketed paste) brings this Mac's clipboard: type it there.
            let text = String::from_utf8_lossy(bytes).replace("\r\n", "\n");
            if text.is_empty() || text.len() > crate::clipboard::MAX_TEXT {
                return Act::Events(Vec::new());
            }
            let mut out = self.release_all();
            out.push(json!({ "kind": "text_commit", "text": text }));
            return Act::Events(out);
        }
        match events::decode(tok) {
            Event::Key { name, mods, kind, text } => self.key(&name, &mods, kind, text.as_deref()),
            Event::Mouse { button, mods, action, x, y } => {
                let Some((nx, ny)) = screen.to_normalized(x, y) else { return Act::Events(Vec::new()) };
                Act::Events(self.mouse(&button, &mods, action, nx, ny, Instant::now()).into_iter().collect())
            }
            Event::Focus(false) => Act::Events(self.release_all()),
            _ => Act::Events(Vec::new()),
        }
    }

    fn key(&mut self, name: &str, mods: &[&'static str], kind: KeyKind, text: Option<&str>) -> Act {
        let has = |m: &str| mods.contains(&m);
        if kind == KeyKind::Press && name == "q" && has("ctrl") && has("alt") && has("shift") {
            return Act::Quit;
        }
        let only_ctrl = mods.iter().all(|m| matches!(*m, "ctrl" | "caps_lock" | "num_lock")) && has("ctrl");
        if self.screenshots && name == "s" && only_ctrl {
            return if kind == KeyKind::Press { Act::Screenshot } else { Act::Events(Vec::new()) };
        }
        let held = self.mods(mods);
        if kind == KeyKind::Release {
            // By what went down, not by the modifiers now: Kitty reports them as they
            // are at the release, so Ctrl let go before A would make A's release text.
            let Some(key) = dom_key(name, self.cmd) else { return Act::Events(Vec::new()) };
            return Act::Events(if self.keys.remove(&key) { vec![self.key_json(&key, false, &held, false)] } else { Vec::new() });
        }
        let chord = has("ctrl") || has("super") || has("alt");
        // Text: a printable key without Ctrl, Cmd or Option (Shift is in the
        // character), a keypad digit, or Option+letter text such as "ą".
        let typed = if !chord {
            match (name, text) {
                ("space", _) => Some(" ".to_string()),
                (_, Some(t)) if !t.is_empty() && t.chars().all(|c| !c.is_control()) => Some(t.to_string()),
                (n, _) if n.chars().count() == 1 => Some(if has("shift") { n.to_uppercase() } else { n.to_string() }),
                (n, _) => keypad_text(n).map(String::from),
            }
        } else {
            keys::text_instead_of_key(mods, text)
        };
        if let Some(t) = typed {
            // Typed on press and on each repeat.
            return Act::Events(vec![json!({ "kind": "text_commit", "text": t })]);
        }
        let Some(key) = dom_key(name, self.cmd) else { return Act::Events(Vec::new()) };
        let modifier = is_modifier(name);
        if has("super") && !modifier {
            // Down and up at once (never held), so its own release finds nothing to let go.
            return Act::Events(vec![self.key_json(&key, true, &held, kind == KeyKind::Repeat), self.key_json(&key, false, &held, false)]);
        }
        Act::Events(match kind {
            KeyKind::Repeat if modifier => Vec::new(),
            KeyKind::Repeat => vec![self.key_json(&key, true, &held, true)],
            _ => {
                self.keys.insert(key.clone());
                vec![self.key_json(&key, true, &held, false)]
            }
        })
    }

    fn mouse(&mut self, button: &str, mods: &[&'static str], action: &str, x: f64, y: f64, now: Instant) -> Option<Value> {
        let modifiers = self.mods(mods);
        self.last_at = (x, y);
        let wheel = |dx: f64, dy: f64| {
            json!({ "kind": "scroll", "x_normalized": x, "y_normalized": y, "delta_x": dx, "delta_y": dy,
                    "phase": "none", "momentum_phase": "none", "precise": true, "modifiers": modifiers })
        };
        // DOM deltas: positive scrolls down (or right), as a wheel turned towards you.
        match (button, action) {
            ("wheel_up", "press") => return Some(wheel(0.0, -SCROLL_STEP)),
            ("wheel_down", "press") => return Some(wheel(0.0, SCROLL_STEP)),
            ("wheel_left", "press") => return Some(wheel(-SCROLL_STEP, 0.0)),
            ("wheel_right", "press") => return Some(wheel(SCROLL_STEP, 0.0)),
            _ => {}
        }
        let pointer = |phase: &str, b: Option<&str>| json!({ "kind": "pointer", "phase": phase, "button": b, "x_normalized": x, "y_normalized": y, "modifiers": modifiers });
        let b: Option<&'static str> = match button {
            "left" => Some("left"),
            "middle" => Some("middle"),
            "right" => Some("right"),
            _ => None,
        };
        match (action, b) {
            ("motion", _) => {
                if self.last_move.is_some_and(|at| now.saturating_duration_since(at) < MOVE_EVERY) {
                    return None;
                }
                self.last_move = Some(now);
                Some(pointer("move", None))
            }
            ("press", Some(b)) => {
                self.buttons.insert(b);
                Some(pointer("down", Some(b)))
            }
            ("release", Some(b)) => {
                self.buttons.remove(b);
                Some(pointer("up", Some(b)))
            }
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn events(a: Act) -> Vec<Value> {
        match a {
            Act::Events(e) => e,
            Act::Quit => panic!("quit"),
            Act::Screenshot => panic!("screenshot"),
        }
    }

    #[test]
    fn printable_keys_are_text() {
        let mut i = Input::new("command", false);
        assert_eq!(events(i.key("a", &[], KeyKind::Press, Some("a"))), vec![json!({"kind": "text_commit", "text": "a"})]);
        assert_eq!(events(i.key("a", &["shift"], KeyKind::Press, Some("A"))), vec![json!({"kind": "text_commit", "text": "A"})]);
        assert_eq!(events(i.key("a", &["shift"], KeyKind::Press, None)), vec![json!({"kind": "text_commit", "text": "A"})]);
        assert_eq!(events(i.key("a", &[], KeyKind::Repeat, Some("a"))).len(), 1);
        assert!(events(i.key("a", &[], KeyKind::Release, None)).is_empty());
        assert_eq!(events(i.key("space", &[], KeyKind::Press, None)), vec![json!({"kind": "text_commit", "text": " "})]);
        assert_eq!(events(i.key("kp_7", &[], KeyKind::Press, None)), vec![json!({"kind": "text_commit", "text": "7"})]);
        // Option+a typing "ą" goes as the character.
        assert_eq!(events(i.key("a", &["alt"], KeyKind::Press, Some("ą"))), vec![json!({"kind": "text_commit", "text": "ą"})]);
    }

    #[test]
    fn other_keys_go_down_and_up() {
        let mut i = Input::new("command", false);
        let down = events(i.key("left", &[], KeyKind::Press, None));
        assert_eq!(down, vec![json!({"kind": "key", "key": "arrowleft", "state": "down", "modifiers": [], "repeat": false})]);
        assert_eq!(events(i.key("left", &[], KeyKind::Repeat, None))[0]["repeat"], true);
        assert_eq!(events(i.key("left", &[], KeyKind::Release, None))[0]["state"], "up");
        // Ctrl+C there is a key with its modifier, not text.
        let c = events(i.key("c", &["ctrl"], KeyKind::Press, Some("c")));
        assert_eq!(c, vec![json!({"kind": "key", "key": "c", "state": "down", "modifiers": ["control"], "repeat": false})]);
        assert_eq!(events(i.key("f5", &[], KeyKind::Press, None))[0]["key"], "f5");
        assert!(events(i.key("media_57428", &[], KeyKind::Press, None)).is_empty());
    }

    #[test]
    fn a_chord_key_comes_up_when_its_modifier_went_first() {
        let mut i = Input::new("command", false);
        events(i.key("left_ctrl", &["ctrl"], KeyKind::Press, None));
        assert_eq!(events(i.key("a", &["ctrl"], KeyKind::Press, Some("a")))[0]["state"], "down");
        assert_eq!(events(i.key("left_ctrl", &[], KeyKind::Release, None))[0]["key"], "control");
        // Ctrl is up, so the release comes without it, and still lets go of "a".
        assert_eq!(
            events(i.key("a", &[], KeyKind::Release, Some("a"))),
            vec![json!({"kind": "key", "key": "a", "state": "up", "modifiers": [], "repeat": false})]
        );
        assert!(i.release_all().is_empty());
    }

    #[test]
    fn cmd_chords_go_down_and_up_at_once() {
        let mut mac = Input::new("command", false);
        let ev = events(mac.key("w", &["super"], KeyKind::Press, None));
        assert_eq!(ev.len(), 2);
        assert_eq!((ev[0]["state"].as_str(), ev[1]["state"].as_str()), (Some("down"), Some("up")));
        assert_eq!(ev[0]["modifiers"], json!(["command"]));
        assert!(events(mac.key("w", &["super"], KeyKind::Release, None)).is_empty());
        // On a Linux guest Cmd is Ctrl, the Cmd key itself too.
        let mut linux = Input::new("control", false);
        assert_eq!(events(linux.key("c", &["super"], KeyKind::Press, None))[0]["modifiers"], json!(["control"]));
        assert_eq!(events(linux.key("left_super", &["super"], KeyKind::Press, None))[0]["key"], "control");
        assert_eq!(events(mac.key("left_super", &["super"], KeyKind::Press, None))[0]["key"], "meta");
    }

    #[test]
    fn modifiers_and_release_all() {
        let mut i = Input::new("command", false);
        events(i.key("left_shift", &["shift"], KeyKind::Press, None));
        events(i.key("down", &["shift"], KeyKind::Press, None));
        assert!(events(i.key("left_shift", &["shift"], KeyKind::Repeat, None)).is_empty());
        let up = i.release_all();
        let keys: Vec<&str> = up.iter().map(|e| e["key"].as_str().unwrap()).collect();
        assert_eq!(keys, vec!["arrowdown", "shift"]);
        assert!(i.release_all().is_empty());
    }

    #[test]
    fn quit_and_screenshot_chords() {
        let mut i = Input::new("command", true);
        assert!(matches!(i.key("q", &["shift", "alt", "ctrl"], KeyKind::Press, None), Act::Quit));
        assert!(matches!(i.key("s", &["ctrl"], KeyKind::Press, None), Act::Screenshot));
        assert!(events(i.key("s", &["ctrl"], KeyKind::Release, None)).is_empty());
        // Without an agent pane Ctrl+S goes to the guest.
        let mut j = Input::new("command", false);
        assert_eq!(events(j.key("s", &["ctrl"], KeyKind::Press, None))[0]["key"], "s");
    }

    #[test]
    fn mouse_events() {
        let mut i = Input::new("command", false);
        let t = Instant::now();
        let m = i.mouse("none", &[], "motion", 0.25, 0.5, t).unwrap();
        assert_eq!(
            m,
            json!({"kind": "pointer", "phase": "move", "button": null, "x_normalized": 0.25, "y_normalized": 0.5, "modifiers": []})
        );
        // Moves within 16 ms are dropped.
        assert!(i.mouse("none", &[], "motion", 0.3, 0.5, t + Duration::from_millis(5)).is_none());
        assert!(i.mouse("none", &[], "motion", 0.3, 0.5, t + Duration::from_millis(20)).is_some());
        assert_eq!(i.mouse("left", &["shift"], "press", 0.1, 0.2, t).unwrap()["button"], "left");
        // A held button is let go where the pointer was, not mid-screen.
        let up = i.release_all();
        assert_eq!((up.len(), up[0]["x_normalized"].as_f64(), up[0]["y_normalized"].as_f64()), (1, Some(0.1), Some(0.2)));
        let s = i.mouse("wheel_down", &[], "press", 0.5, 0.5, t).unwrap();
        assert_eq!((s["kind"].as_str(), s["delta_y"].as_f64()), (Some("scroll"), Some(SCROLL_STEP)));
        assert!(i.mouse("wheel_down", &[], "release", 0.5, 0.5, t).is_none());
    }
}
