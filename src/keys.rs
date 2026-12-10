//! Keys as the Kitty keyboard protocol names them (see `term::events`) to the
//! Windows virtual-key codes GameStream hosts (Apollo, Sunshine) take, plus
//! modifier flags. Sunshine maps the same codes to X11 keys on Linux hosts.

/// Modifier bits in GameStream keyboard events (Limelight.h MODIFIER_*).
pub const MOD_SHIFT: u8 = 0x01;
pub const MOD_CTRL: u8 = 0x02;
pub const MOD_ALT: u8 = 0x04;
pub const MOD_META: u8 = 0x08;

pub fn modifier_flags(mods: &[&str]) -> u8 {
    let mut f = 0;
    for m in mods {
        f |= match *m {
            "shift" => MOD_SHIFT,
            "ctrl" => MOD_CTRL,
            "alt" => MOD_ALT,
            "super" => MOD_META,
            _ => 0,
        };
    }
    f
}

/// The Windows virtual-key code for a key name, or None for keys with no
/// equivalent (media keys, hyper).
pub fn windows_vk(name: &str) -> Option<u16> {
    let mut chars = name.chars();
    if let (Some(c), None) = (chars.next(), chars.next()) {
        return char_vk(c);
    }
    let vk = match name {
        "enter" => 0x0D,
        "esc" => 0x1B,
        "tab" => 0x09,
        "backspace" => 0x08,
        "space" => 0x20,
        "insert" => 0x2D,
        "delete" => 0x2E,
        "home" => 0x24,
        "end" => 0x23,
        "page_up" => 0x21,
        "page_down" => 0x22,
        "left" => 0x25,
        "up" => 0x26,
        "right" => 0x27,
        "down" => 0x28,
        "caps_lock" => 0x14,
        "scroll_lock" => 0x91,
        "num_lock" => 0x90,
        "print_screen" => 0x2C,
        "pause" => 0x13,
        "menu" => 0x5D,
        "left_shift" => 0xA0,
        "right_shift" => 0xA1,
        "left_ctrl" => 0xA2,
        "right_ctrl" => 0xA3,
        "left_alt" => 0xA4,
        "right_alt" => 0xA5,
        "left_super" => 0x5B,
        "right_super" => 0x5C,
        "kp_begin" => 0x0C,
        "kp_decimal" => 0x6E,
        "kp_divide" => 0x6F,
        "kp_multiply" => 0x6A,
        "kp_subtract" => 0x6D,
        "kp_add" => 0x6B,
        "kp_enter" => 0x0D,
        "kp_equal" => 0xBB,
        "kp_separator" => 0x6C,
        "kp_left" => 0x25,
        "kp_right" => 0x27,
        "kp_up" => 0x26,
        "kp_down" => 0x28,
        "kp_page_up" => 0x21,
        "kp_page_down" => 0x22,
        "kp_home" => 0x24,
        "kp_end" => 0x23,
        "kp_insert" => 0x2D,
        "kp_delete" => 0x2E,
        _ => {
            if let Some(n) = name.strip_prefix('f').and_then(|n| n.parse::<u16>().ok())
                && (1..=24).contains(&n)
            {
                return Some(0x70 + n - 1);
            }
            if let Some(n) = name.strip_prefix("kp_").and_then(|n| n.parse::<u16>().ok())
                && n <= 9
            {
                return Some(0x60 + n);
            }
            return None;
        }
    };
    Some(vk)
}

/// Unshifted characters on a US layout, which is what the Kitty protocol
/// reports as the key (the base key, whatever the active layout types).
fn char_vk(c: char) -> Option<u16> {
    let c = c.to_ascii_lowercase();
    Some(match c {
        'a'..='z' => c as u16 - 'a' as u16 + 0x41,
        '0'..='9' => c as u16 - '0' as u16 + 0x30,
        ' ' => 0x20,
        ';' => 0xBA,
        '=' => 0xBB,
        ',' => 0xBC,
        '-' => 0xBD,
        '.' => 0xBE,
        '/' => 0xBF,
        '`' => 0xC0,
        '[' => 0xDB,
        '\\' => 0xDC,
        ']' => 0xDD,
        '\'' => 0xDE,
        _ => return None,
    })
}

/// Text to send as Unicode instead of a key press: a character typed with
/// Option (Polish letters such as "ą") that the host's layout would not
/// produce from the same key with Alt. Whitespace stays a key: Option+Space
/// types a no-break space on macOS, but Alt+Space is the window menu (or a
/// launcher) on the host.
pub fn text_instead_of_key(mods: &[&str], text: Option<&str>) -> Option<String> {
    let t = text?;
    let only_alt_shift = mods.iter().all(|m| matches!(*m, "alt" | "shift" | "caps_lock" | "num_lock")) && mods.contains(&"alt");
    (only_alt_shift && !t.is_empty() && t.chars().all(|c| !c.is_control() && !c.is_ascii() && !c.is_whitespace())).then(|| t.to_string())
}

/// macOS virtual key codes (Carbon kVK_*), for the rexdesk agent on a Mac
/// host. ANSI positions: the host's layout decides what a key types, as on a
/// local keyboard.
pub fn mac_vk(name: &str) -> Option<u16> {
    let mut chars = name.chars();
    if let (Some(c), None) = (chars.next(), chars.next()) {
        const ANSI: &str = "asdfhgzxcv\0bqweryt123465=97-80]ou[ip\0lj'k;\\,/nm.";
        if c == ' ' {
            return Some(0x31);
        }
        if c == '`' {
            return Some(0x32);
        }
        let c = c.to_ascii_lowercase();
        return ANSI.chars().position(|a| a == c && a != '\0').map(|p| p as u16);
    }
    Some(match name {
        "enter" => 0x24,
        "tab" => 0x30,
        "space" => 0x31,
        "backspace" => 0x33,
        "esc" => 0x35,
        "right_super" => 0x36,
        "left_super" => 0x37,
        "left_shift" => 0x38,
        "caps_lock" => 0x39,
        "left_alt" => 0x3A,
        "left_ctrl" => 0x3B,
        "right_shift" => 0x3C,
        "right_alt" => 0x3D,
        "right_ctrl" => 0x3E,
        "kp_decimal" => 0x41,
        "kp_multiply" => 0x43,
        "kp_add" => 0x45,
        "num_lock" => 0x47,
        "kp_divide" => 0x4B,
        "kp_enter" => 0x4C,
        "kp_subtract" => 0x4E,
        "kp_equal" => 0x51,
        "kp_0" => 0x52,
        "kp_1" => 0x53,
        "kp_2" => 0x54,
        "kp_3" => 0x55,
        "kp_4" => 0x56,
        "kp_5" => 0x57,
        "kp_6" => 0x58,
        "kp_7" => 0x59,
        "kp_8" => 0x5B,
        "kp_9" => 0x5C,
        "f1" => 0x7A,
        "f2" => 0x78,
        "f3" => 0x63,
        "f4" => 0x76,
        "f5" => 0x60,
        "f6" => 0x61,
        "f7" => 0x62,
        "f8" => 0x64,
        "f9" => 0x65,
        "f10" => 0x6D,
        "f11" => 0x67,
        "f12" => 0x6F,
        "insert" => 0x72,
        "home" | "kp_home" => 0x73,
        "page_up" | "kp_page_up" => 0x74,
        "delete" | "kp_delete" => 0x75,
        "end" | "kp_end" => 0x77,
        "page_down" | "kp_page_down" => 0x79,
        "left" | "kp_left" => 0x7B,
        "right" | "kp_right" => 0x7C,
        "down" | "kp_down" => 0x7D,
        "up" | "kp_up" => 0x7E,
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_common_keys() {
        assert_eq!(windows_vk("a"), Some(0x41));
        assert_eq!(windows_vk("z"), Some(0x5A));
        assert_eq!(windows_vk("7"), Some(0x37));
        assert_eq!(windows_vk("f1"), Some(0x70));
        assert_eq!(windows_vk("f12"), Some(0x7B));
        assert_eq!(windows_vk("kp_5"), Some(0x65));
        assert_eq!(windows_vk("left_super"), Some(0x5B));
        assert_eq!(windows_vk("/"), Some(0xBF));
        assert_eq!(windows_vk("enter"), Some(0x0D));
        assert_eq!(windows_vk("kp_enter"), Some(0x0D));
        assert_eq!(windows_vk("kp_add"), Some(0x6B));
        assert_eq!(windows_vk("media_57428"), None);
    }

    #[test]
    fn maps_mac_keys() {
        assert_eq!(mac_vk("a"), Some(0x00));
        assert_eq!(mac_vk("s"), Some(0x01));
        assert_eq!(mac_vk("b"), Some(0x0B));
        assert_eq!(mac_vk("q"), Some(0x0C));
        assert_eq!(mac_vk("1"), Some(0x12));
        assert_eq!(mac_vk("5"), Some(0x17));
        assert_eq!(mac_vk("0"), Some(0x1D));
        assert_eq!(mac_vk("l"), Some(0x25));
        assert_eq!(mac_vk("'"), Some(0x27));
        assert_eq!(mac_vk("\\"), Some(0x2A));
        assert_eq!(mac_vk("m"), Some(0x2E));
        assert_eq!(mac_vk("."), Some(0x2F));
        assert_eq!(mac_vk("`"), Some(0x32));
        assert_eq!(mac_vk("left_super"), Some(0x37));
        assert_eq!(mac_vk("f1"), Some(0x7A));
        assert_eq!(mac_vk("up"), Some(0x7E));
        assert_eq!(mac_vk("media_57428"), None);
    }

    #[test]
    fn modifier_bits() {
        assert_eq!(modifier_flags(&["shift", "ctrl", "alt", "super", "caps_lock"]), 0x0F);
        assert_eq!(modifier_flags(&[]), 0);
    }

    #[test]
    fn option_letters_go_as_text() {
        assert_eq!(text_instead_of_key(&["alt"], Some("ą")), Some("ą".into()));
        assert_eq!(text_instead_of_key(&["alt", "shift"], Some("Ę")), Some("Ę".into()));
        // Alt+Tab or Ctrl+Alt+letter stay keys.
        assert_eq!(text_instead_of_key(&["alt"], Some("\t")), None);
        assert_eq!(text_instead_of_key(&["alt"], Some("\u{a0}")), None);
        assert_eq!(text_instead_of_key(&["ctrl", "alt"], Some("ą")), None);
        assert_eq!(text_instead_of_key(&["alt"], Some("a")), None);
        assert_eq!(text_instead_of_key(&[], Some("ą")), None);
    }
}
