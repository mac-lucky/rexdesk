//! Terminal input decoded into events: Kitty keyboard protocol keys (press,
//! repeat, release, modifiers, associated text), SGR pixel mouse reports,
//! focus changes, pastes and legacy bytes.

use super::input::Token;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Event {
    Key { name: String, mods: Vec<&'static str>, kind: KeyKind, text: Option<String> },
    Mouse { button: String, mods: Vec<&'static str>, action: &'static str, x: u32, y: u32 },
    Focus(bool),
    KittyFlags(u32),
    Paste(usize),
    Legacy(String),
    Other,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, serde::Serialize)]
pub enum KeyKind {
    Press,
    Repeat,
    Release,
}

const MOD_NAMES: [&str; 8] = ["shift", "alt", "ctrl", "super", "hyper", "meta", "caps_lock", "num_lock"];

fn mods_from(value: u32) -> Vec<&'static str> {
    let bits = value.saturating_sub(1);
    MOD_NAMES.iter().enumerate().filter(|(i, _)| bits & (1 << i) != 0).map(|(_, n)| *n).collect()
}

fn kitty_key_name(code: u32) -> String {
    let named = match code {
        9 => "tab",
        13 => "enter",
        27 => "esc",
        32 => "space",
        127 => "backspace",
        57358 => "caps_lock",
        57359 => "scroll_lock",
        57360 => "num_lock",
        57361 => "print_screen",
        57362 => "pause",
        57363 => "menu",
        57441 => "left_shift",
        57442 => "left_ctrl",
        57443 => "left_alt",
        57444 => "left_super",
        57445 => "left_hyper",
        57446 => "left_meta",
        57447 => "right_shift",
        57448 => "right_ctrl",
        57449 => "right_alt",
        57450 => "right_super",
        57451 => "right_hyper",
        57452 => "right_meta",
        _ => "",
    };
    if !named.is_empty() {
        return named.into();
    }
    match code {
        57376..=57398 => format!("f{}", code - 57376 + 13),
        57399..=57408 => format!("kp_{}", code - 57399),
        57409..=57427 => [
            "kp_decimal",
            "kp_divide",
            "kp_multiply",
            "kp_subtract",
            "kp_add",
            "kp_enter",
            "kp_equal",
            "kp_separator",
            "kp_left",
            "kp_right",
            "kp_up",
            "kp_down",
            "kp_page_up",
            "kp_page_down",
            "kp_home",
            "kp_end",
            "kp_insert",
            "kp_delete",
            "kp_begin",
        ][(code - 57409) as usize]
            .to_string(),
        57428..=57440 => format!("media_{code}"),
        _ => char::from_u32(code).filter(|c| !c.is_control()).map(|c| c.to_string()).unwrap_or_else(|| format!("key_{code}")),
    }
}

fn tilde_key_name(n: u32) -> String {
    match n {
        2 => "insert".into(),
        3 => "delete".into(),
        5 => "page_up".into(),
        6 => "page_down".into(),
        7 => "home".into(),
        8 => "end".into(),
        11..=15 => format!("f{}", n - 10),
        17..=21 => format!("f{}", n - 11),
        23 | 24 => format!("f{}", n - 12),
        29 => "menu".into(),
        _ => format!("tilde_{n}"),
    }
}

/// Splits `a:b:c` into numbers, empty fields as None.
fn fields(s: &str) -> Vec<Option<u32>> {
    s.split(':').map(|f| f.parse().ok()).collect()
}

pub fn decode(tok: &Token) -> Event {
    match tok {
        Token::Csi { params, final_byte, .. } => decode_csi(params, *final_byte),
        Token::Paste(b) => Event::Paste(b.len()),
        Token::Alt(b) => Event::Legacy(format!("alt+{}", printable(*b))),
        Token::Byte(b) => Event::Legacy(printable(*b)),
        Token::Apc(_) => Event::Other,
    }
}

fn printable(b: u8) -> String {
    match b {
        0x1b => "esc".into(),
        0x0d => "enter".into(),
        0x09 => "tab".into(),
        0x7f => "backspace".into(),
        1..=26 => format!("ctrl+{}", (b'a' + b - 1) as char),
        0x20..=0x7e => (b as char).to_string(),
        _ => format!("0x{b:02x}"),
    }
}

fn decode_csi(params: &str, final_byte: u8) -> Event {
    if let Some(p) = params.strip_prefix('<')
        && (final_byte == b'M' || final_byte == b'm')
    {
        return decode_mouse(p, final_byte == b'm');
    }
    if let Some(p) = params.strip_prefix('?') {
        if final_byte == b'u' {
            return p.parse().map(Event::KittyFlags).unwrap_or(Event::Other);
        }
        return Event::Other;
    }
    if params.is_empty() && (final_byte == b'I' || final_byte == b'O') {
        return Event::Focus(final_byte == b'I');
    }
    let parts: Vec<&str> = params.split(';').collect();
    let mod_field = fields(parts.get(1).copied().unwrap_or(""));
    let mods = mods_from(mod_field.first().copied().flatten().unwrap_or(1));
    let kind = match mod_field.get(1).copied().flatten() {
        Some(2) => KeyKind::Repeat,
        Some(3) => KeyKind::Release,
        _ => KeyKind::Press,
    };
    let name = match final_byte {
        b'u' => {
            let Some(code) = fields(parts[0]).first().copied().flatten() else { return Event::Other };
            kitty_key_name(code)
        }
        b'~' => {
            let Some(n) = parts[0].parse().ok() else { return Event::Other };
            tilde_key_name(n)
        }
        b'A' => "up".into(),
        b'B' => "down".into(),
        b'C' => "right".into(),
        b'D' => "left".into(),
        b'E' => "kp_begin".into(),
        b'F' => "end".into(),
        b'H' => "home".into(),
        b'P' => "f1".into(),
        b'Q' => "f2".into(),
        b'S' => "f4".into(),
        _ => return Event::Other,
    };
    let text =
        parts.get(2).map(|t| fields(t).into_iter().flatten().filter_map(char::from_u32).collect::<String>()).filter(|t| !t.is_empty());
    Event::Key { name, mods, kind, text }
}

fn decode_mouse(p: &str, release: bool) -> Event {
    let v: Vec<u32> = p.split(';').filter_map(|f| f.parse().ok()).collect();
    let [b, x, y] = v[..] else { return Event::Other };
    let mut mods = Vec::new();
    if b & 4 != 0 {
        mods.push("shift");
    }
    if b & 8 != 0 {
        mods.push("alt");
    }
    if b & 16 != 0 {
        mods.push("ctrl");
    }
    let low = b & 3;
    let button = if b & 64 != 0 {
        ["wheel_up", "wheel_down", "wheel_left", "wheel_right"][low as usize].to_string()
    } else if b & 128 != 0 {
        format!("button{}", 8 + low)
    } else {
        ["left", "middle", "right", "none"][low as usize].to_string()
    };
    let action = if b & 32 != 0 {
        "motion"
    } else if release {
        "release"
    } else {
        "press"
    };
    Event::Mouse { button, mods, action, x, y }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn csi(params: &str, f: u8) -> Event {
        decode_csi(params, f)
    }

    #[test]
    fn decodes_kitty_keys() {
        assert_eq!(csi("99;9", b'u'), Event::Key { name: "c".into(), mods: vec!["super"], kind: KeyKind::Press, text: None });
        assert_eq!(csi("97;1:3", b'u'), Event::Key { name: "a".into(), mods: vec![], kind: KeyKind::Release, text: None });
        assert_eq!(csi("97;1:2;97", b'u'), Event::Key { name: "a".into(), mods: vec![], kind: KeyKind::Repeat, text: Some("a".into()) });
        assert_eq!(csi("57441;2", b'u'), Event::Key { name: "left_shift".into(), mods: vec!["shift"], kind: KeyKind::Press, text: None });
        assert_eq!(csi("1;5:3", b'A'), Event::Key { name: "up".into(), mods: vec!["ctrl"], kind: KeyKind::Release, text: None });
        assert_eq!(csi("15;3", b'~'), Event::Key { name: "f5".into(), mods: vec!["alt"], kind: KeyKind::Press, text: None });
        assert_eq!(csi("?31", b'u'), Event::KittyFlags(31));
        assert_eq!(csi("57414;1:3", b'u'), Event::Key { name: "kp_enter".into(), mods: vec![], kind: KeyKind::Release, text: None });
    }

    #[test]
    fn decodes_sgr_pixel_mouse() {
        assert_eq!(csi("<0;812;400", b'M'), Event::Mouse { button: "left".into(), mods: vec![], action: "press", x: 812, y: 400 });
        assert_eq!(csi("<2;1;1", b'm'), Event::Mouse { button: "right".into(), mods: vec![], action: "release", x: 1, y: 1 });
        assert_eq!(csi("<35;5;6", b'M'), Event::Mouse { button: "none".into(), mods: vec![], action: "motion", x: 5, y: 6 });
        assert_eq!(csi("<81;5;6", b'M'), Event::Mouse { button: "wheel_down".into(), mods: vec!["ctrl"], action: "press", x: 5, y: 6 });
    }

    #[test]
    fn decodes_focus_and_legacy() {
        assert_eq!(csi("", b'I'), Event::Focus(true));
        assert_eq!(decode(&Token::Byte(0x11)), Event::Legacy("ctrl+q".into()));
        assert_eq!(decode(&Token::Alt(b'x')), Event::Legacy("alt+x".into()));
    }
}
