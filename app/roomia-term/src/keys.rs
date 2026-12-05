//! Keystroke encoding for the PTY: legacy xterm sequences, plus the subset of the kitty keyboard
//! protocol that the program pushed (press events only).
//!
//! The table covers what the agent CLIs need (Phase 0a). The full table, keypad application
//! mode and kitty release/repeat events are listed as follow-up in NOTES.md.

use alacritty_terminal::term::TermMode;
use gpui::Keystroke;

/// The xterm and kitty modifier parameter: 1 + shift + 2 alt + 4 ctrl + 8 super.
fn modifier_param(key: &Keystroke) -> u8 {
    let m = &key.modifiers;
    1 + u8::from(m.shift) + 2 * u8::from(m.alt) + 4 * u8::from(m.control) + 8 * u8::from(m.platform)
}

/// The unshifted character a key carries, when it is a single character.
fn base_char(key: &Keystroke) -> Option<char> {
    match key.key.as_str() {
        "space" => Some(' '),
        name => {
            let mut chars = name.chars();
            let c = chars.next()?;
            chars.next().is_none().then_some(c)
        }
    }
}

/// The text the key types, including shift.
fn text(key: &Keystroke) -> Option<String> {
    if let Some(text) = key.key_char.as_deref().filter(|t| !t.is_empty()) {
        return Some(text.to_owned());
    }
    let c = base_char(key)?;
    Some(if key.modifiers.shift {
        c.to_uppercase().collect()
    } else {
        c.to_string()
    })
}

/// The C0 byte Ctrl+key sends in legacy mode.
fn control_byte(key: &Keystroke) -> Option<u8> {
    let c = base_char(key)?;
    Some(match c.to_ascii_lowercase() {
        c @ 'a'..='z' => c as u8 & 0x1f,
        ' ' | '@' | '2' => 0,
        '[' | '3' => 0x1b,
        '\\' | '4' => 0x1c,
        ']' | '5' => 0x1d,
        '^' | '6' => 0x1e,
        '_' | '-' | '/' | '7' => 0x1f,
        '8' | '?' => 0x7f,
        _ => return None,
    })
}

/// Functional keys: (kitty/legacy number, final byte). Number 1 with a letter final means the
/// unmodified form is `CSI final` (or `SS3 final` in application cursor mode for arrows/home/end).
fn functional(name: &str) -> Option<(u16, u8)> {
    Some(match name {
        "up" => (1, b'A'),
        "down" => (1, b'B'),
        "right" => (1, b'C'),
        "left" => (1, b'D'),
        "home" => (1, b'H'),
        "end" => (1, b'F'),
        "f1" => (1, b'P'),
        "f2" => (1, b'Q'),
        "f3" => (1, b'R'),
        "f4" => (1, b'S'),
        "insert" => (2, b'~'),
        "delete" => (3, b'~'),
        "pageup" => (5, b'~'),
        "pagedown" => (6, b'~'),
        "f5" => (15, b'~'),
        "f6" => (17, b'~'),
        "f7" => (18, b'~'),
        "f8" => (19, b'~'),
        "f9" => (20, b'~'),
        "f10" => (21, b'~'),
        "f11" => (23, b'~'),
        "f12" => (24, b'~'),
        _ => return None,
    })
}

fn encode_functional(name: &str, mods: u8, mode: TermMode) -> Option<Vec<u8>> {
    let (number, last) = functional(name)?;
    let last = char::from(last);
    Some(
        match (mods, last) {
            (1, '~') => format!("\x1b[{number}~"),
            (1, 'P'..='S') => format!("\x1bO{last}"),
            (1, _) if mode.contains(TermMode::APP_CURSOR) => format!("\x1bO{last}"),
            (1, _) => format!("\x1b[{last}"),
            (_, '~') => format!("\x1b[{number};{mods}~"),
            (_, _) => format!("\x1b[1;{mods}{last}"),
        }
        .into_bytes(),
    )
}

/// Kitty `CSI code[:shifted];mods[;text] u`.
fn csi_u(key: &Keystroke, code: u32, mode: TermMode, with_text: bool) -> Vec<u8> {
    let mods = modifier_param(key);
    let mut out = format!("\x1b[{code}");
    if mode.contains(TermMode::REPORT_ALTERNATE_KEYS)
        && key.modifiers.shift
        && let Some(shifted) = text(key).and_then(|t| t.chars().next())
        && shifted as u32 != code
    {
        out += &format!(":{}", shifted as u32);
    }
    let text = with_text
        .then(|| text(key))
        .flatten()
        .filter(|_| !key.modifiers.control && !key.modifiers.alt);
    if mods > 1 || text.is_some() {
        out += &format!(";{mods}");
    }
    if let Some(text) = text {
        let codes: Vec<String> = text.chars().map(|c| (c as u32).to_string()).collect();
        out += &format!(";{}", codes.join(":"));
    }
    out.push('u');
    out.into_bytes()
}

/// Bytes for a key press, or `None` for keys the terminal does not send (bare modifiers).
pub fn encode(key: &Keystroke, mode: TermMode) -> Option<Vec<u8>> {
    let name = key.key.as_str();
    let m = &key.modifiers;
    let mods = modifier_param(key);
    let all_as_esc = mode.contains(TermMode::REPORT_ALL_KEYS_AS_ESC);
    let kitty = all_as_esc || mode.contains(TermMode::DISAMBIGUATE_ESC_CODES);
    let fixed = match name {
        "enter" => Some(13),
        "tab" => Some(9),
        "backspace" => Some(127),
        "escape" => Some(27),
        _ => None,
    };

    if let Some(bytes) = encode_functional(name, mods, mode) {
        return Some(bytes);
    }

    // A dead key (an accent waiting for its letter) types nothing yet: the platform gives it no
    // text, and the composed character comes with the next press.
    let plain = !m.control && !m.alt && !m.platform;
    if plain && key.key_char.is_none() && base_char(key).is_some() {
        return None;
    }

    if kitty {
        if let Some(code) = fixed {
            let legacy = mods == 1 && code != 27 && !all_as_esc;
            return Some(if legacy {
                vec![code as u8]
            } else {
                csi_u(key, code, mode, false)
            });
        }
        if plain && !all_as_esc {
            return text(key).map(String::into_bytes);
        }
        let c = base_char(key)?;
        let with_text = all_as_esc && mode.contains(TermMode::REPORT_ASSOCIATED_TEXT);
        return Some(csi_u(key, c.to_ascii_lowercase() as u32, mode, with_text));
    }

    // Legacy xterm encoding.
    let mut out = Vec::new();
    if m.alt {
        out.push(0x1b);
    }
    match name {
        "enter" if m.shift && !m.alt => out.extend(b"\x1b\r"),
        "enter" => out.push(b'\r'),
        "tab" if m.shift => out.extend(b"\x1b[Z"),
        "tab" => out.push(b'\t'),
        "backspace" if m.control => out.push(0x08),
        "backspace" => out.push(0x7f),
        "escape" => out.push(0x1b),
        _ if m.control => out.push(control_byte(key)?),
        _ => out.extend(text(key)?.into_bytes()),
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::Modifiers;

    fn key(spec: &str, key_char: Option<&str>) -> Keystroke {
        let mut parts: Vec<&str> = spec.split('-').collect();
        let name = parts.pop().unwrap();
        let mut modifiers = Modifiers::default();
        for part in parts {
            match part {
                "ctrl" => modifiers.control = true,
                "alt" => modifiers.alt = true,
                "shift" => modifiers.shift = true,
                "super" => modifiers.platform = true,
                _ => panic!("modifier {part}"),
            }
        }
        Keystroke {
            modifiers,
            key: name.into(),
            key_char: key_char.map(Into::into),
        }
    }

    fn legacy(spec: &str, key_char: Option<&str>) -> Vec<u8> {
        encode(&key(spec, key_char), TermMode::default()).unwrap()
    }

    fn kitty(spec: &str, key_char: Option<&str>, flags: TermMode) -> String {
        String::from_utf8(encode(&key(spec, key_char), flags).unwrap()).unwrap()
    }

    #[test]
    fn legacy_keys() {
        assert_eq!(legacy("a", Some("a")), b"a");
        assert_eq!(legacy("shift-a", Some("A")), b"A");
        assert_eq!(legacy("enter", None), b"\r");
        assert_eq!(legacy("shift-enter", None), b"\x1b\r");
        assert_eq!(legacy("alt-enter", None), b"\x1b\r");
        assert_eq!(legacy("ctrl-c", None), b"\x03");
        assert_eq!(legacy("ctrl-[", None), b"\x1b");
        assert_eq!(legacy("ctrl-space", None), b"\x00");
        assert_eq!(legacy("alt-b", Some("b")), b"\x1bb");
        assert_eq!(legacy("alt-shift-b", Some("B")), b"\x1bB");
        assert_eq!(legacy("alt-backspace", None), b"\x1b\x7f");
        assert_eq!(legacy("ctrl-alt-c", None), b"\x1b\x03");
        assert_eq!(legacy("shift-tab", None), b"\x1b[Z");
        assert_eq!(legacy("ctrl-backspace", None), b"\x08");
        assert_eq!(legacy("up", None), b"\x1b[A");
        assert_eq!(legacy("ctrl-right", None), b"\x1b[1;5C");
        assert_eq!(legacy("pageup", None), b"\x1b[5~");
        assert_eq!(legacy("shift-delete", None), b"\x1b[3;2~");
        assert_eq!(legacy("f1", None), b"\x1bOP");
        assert_eq!(legacy("f12", None), b"\x1b[24~");
        assert!(encode(&key("shift_l", None), TermMode::default()).is_none());
        let app = TermMode::default() | TermMode::APP_CURSOR;
        assert_eq!(encode(&key("left", None), app).unwrap(), b"\x1bOD");
    }

    #[test]
    fn kitty_disambiguate() {
        let flags = TermMode::DISAMBIGUATE_ESC_CODES;
        assert_eq!(kitty("a", Some("a"), flags), "a");
        assert_eq!(kitty("shift-a", Some("A"), flags), "A");
        assert_eq!(kitty("enter", None, flags), "\r");
        assert_eq!(kitty("shift-enter", None, flags), "\x1b[13;2u");
        assert_eq!(kitty("escape", None, flags), "\x1b[27u");
        assert_eq!(kitty("ctrl-c", None, flags), "\x1b[99;5u");
        assert_eq!(kitty("alt-b", Some("b"), flags), "\x1b[98;3u");
        assert_eq!(kitty("ctrl-shift-a", None, flags), "\x1b[97;6u");
        assert_eq!(kitty("shift-tab", None, flags), "\x1b[9;2u");
        assert_eq!(kitty("up", None, flags), "\x1b[A");
        let alternates = flags | TermMode::REPORT_ALTERNATE_KEYS;
        assert_eq!(
            kitty("ctrl-shift-a", Some("A"), alternates),
            "\x1b[97:65;6u"
        );
    }

    #[test]
    fn dead_keys_send_only_the_composed_character() {
        for flags in [TermMode::default(), TermMode::DISAMBIGUATE_ESC_CODES] {
            assert!(encode(&key("[", None), flags).is_none());
            assert!(encode(&key("shift-'", None), flags).is_none());
            assert_eq!(kitty("aacute", Some("á"), flags), "á");
        }
    }

    #[test]
    fn kitty_all_keys() {
        let flags = TermMode::REPORT_ALL_KEYS_AS_ESC;
        assert_eq!(kitty("a", Some("a"), flags), "\x1b[97u");
        assert_eq!(kitty("enter", None, flags), "\x1b[13u");
        let text = flags | TermMode::REPORT_ASSOCIATED_TEXT;
        assert_eq!(kitty("shift-a", Some("A"), text), "\x1b[97;2;65u");
    }
}
