//! Keys by the names they go by in `Phone2D.ini`: `F6`, `K`, `Num5`, `PageUp` (the same as in ReaperVI).
//!
//! VISE hands the plugin what the game's window is told of the keyboard, so there are no names for the mouse's
//! buttons. Presses with Shift, Ctrl or Alt held aren't taken (`runtime::on_key`), so there are none for those either.

use windows_sys::Win32::UI::Input::KeyboardAndMouse::VkKeyScanW;

/// Its name, its virtual-key code, and what else it may be called (small letters, no spaces).
const NAMED: [(&str, i32, &[&str]); 25] = [
    ("Insert", 0x2D, &["ins"]),
    ("Delete", 0x2E, &["del"]),
    ("Home", 0x24, &[]),
    ("End", 0x23, &[]),
    ("PageUp", 0x21, &["pgup"]),
    ("PageDown", 0x22, &["pgdn", "pgdown"]),
    ("Up", 0x26, &["uparrow"]),
    ("Down", 0x28, &["downarrow"]),
    ("Left", 0x25, &["leftarrow"]),
    ("Right", 0x27, &["rightarrow"]),
    ("Space", 0x20, &["spacebar"]),
    ("Enter", 0x0D, &["return"]),
    ("Tab", 0x09, &[]),
    ("Backspace", 0x08, &[]),
    ("Escape", 0x1B, &["esc"]),
    ("CapsLock", 0x14, &["caps"]),
    ("NumLock", 0x90, &[]),
    ("ScrollLock", 0x91, &[]),
    ("Pause", 0x13, &["break", "pausebreak"]),
    ("Menu", 0x5D, &["apps"]),
    ("NumPlus", 0x6B, &["num+", "numadd"]),
    ("NumMinus", 0x6D, &["num-", "numsubtract"]),
    ("NumMultiply", 0x6A, &["num*", "numstar"]),
    ("NumDivide", 0x6F, &["num/", "numslash"]),
    ("NumDot", 0x6E, &["num.", "numdecimal"]),
];

/// Those with a sign on them. Which key that is depends on the keyboard (a British one has `'` where an American one
/// has a different code), so Windows is asked. `Hash` has to be written out: `#` starts a remark in the file.
const SIGNS: [(&str, char, &[&str]); 12] = [
    ("Minus", '-', &["hyphen"]),
    ("Equals", '=', &["equal"]),
    ("LeftBracket", '[', &[]),
    ("RightBracket", ']', &[]),
    ("Semicolon", ';', &[]),
    ("Apostrophe", '\'', &["quote"]),
    ("Comma", ',', &[]),
    ("Period", '.', &["dot", "fullstop"]),
    ("Slash", '/', &[]),
    ("Backslash", '\\', &[]),
    ("Backtick", '`', &["grave", "tilde"]),
    ("Hash", '#', &[]),
];

/// The key that types `sign` by itself.
fn with_sign(sign: char) -> Option<i32> {
    let key = unsafe { VkKeyScanW(u16::try_from(sign as u32).ok()?) };
    // The high byte is what has to be held with it, and all of it is set if no key types it
    (key > 0 && key >> 8 == 0).then_some(key as i32)
}

/// The code of the key called `text`, 0 for none. `None` if no key is called that.
pub fn code(text: &str) -> Option<i32> {
    let text = text.trim();
    let mut signs = text.chars();
    if let (Some(c), None) = (signs.next(), signs.next()) {
        return if c.is_ascii_alphanumeric() { Some(c.to_ascii_uppercase() as i32) } else { with_sign(c) };
    }
    let name: String = text.chars().filter(|c| !matches!(c, ' ' | '_')).collect::<String>().to_ascii_lowercase();
    if let Some(hex) = name.strip_prefix("0x") {
        return i32::from_str_radix(hex, 16).ok().filter(|n| (0..=0xFE).contains(n));
    }
    let name = name.strip_prefix("vk").unwrap_or(&name);
    if matches!(name, "" | "none" | "off") {
        return Some(0);
    }
    let number = |after: &str| {
        let n = name.strip_prefix(after)?;
        n.bytes().all(|b| b.is_ascii_digit()).then(|| n.parse::<i32>().ok()).flatten()
    };
    if let Some(n) = number("f").filter(|n| (1..=24).contains(n)) {
        return Some(0x6F + n);
    }
    if let Some(n) = number("numpad").or_else(|| number("num")).filter(|n| (0..=9).contains(n)) {
        return Some(0x60 + n);
    }
    let called = |is: &str, also: &[&str]| is.eq_ignore_ascii_case(name) || also.contains(&name);
    NAMED
        .iter()
        .find(|(is, _, also)| called(is, also))
        .map(|(_, code, _)| *code)
        .or_else(|| SIGNS.iter().find(|(is, _, also)| called(is, also)).and_then(|(_, sign, _)| with_sign(*sign)))
}

/// What the key with this code is called. One without a name keeps its code, which `code` takes as well.
pub fn name(code: i32) -> String {
    match code {
        0 => return "None".into(),
        0x30..=0x39 | 0x41..=0x5A => return char::from(code as u8).into(),
        0x60..=0x69 => return format!("Num{}", code - 0x60),
        0x70..=0x87 => return format!("F{}", code - 0x6F),
        _ => {}
    }
    let named = NAMED.iter().find(|(_, c, _)| *c == code).map(|(is, ..)| *is);
    named.or_else(|| SIGNS.iter().find(|(_, sign, _)| with_sign(*sign) == Some(code)).map(|(is, ..)| *is)).map_or_else(|| format!("{code:#x}"), str::to_string)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_go_by_their_names() {
        for (text, want) in [
            ("F8", 0x77), ("f3", 0x72), ("F1", 0x70), ("F24", 0x87), ("k", 0x4B), ("5", 0x35), ("Num5", 0x65), ("Numpad 0", 0x60), ("Page Up", 0x21),
            ("PGDN", 0x22), ("page_down", 0x22), ("Num+", 0x6B), ("num -", 0x6D), ("NumLock", 0x90), ("VK_F8", 0x77), ("VK_HOME", 0x24), ("0x77", 0x77),
            ("None", 0), ("off", 0), ("", 0),
        ] {
            assert_eq!(code(text), Some(want), "{text:?}");
        }
        for text in ["F0", "F25", "F+8", "Num10", "119", "Ctrl+F8", "Shift", "Mouse4", "banana", "0xFFF", "-0x1", "é"] {
            assert_eq!(code(text), None, "{text:?}");
        }
    }

    #[test]
    fn every_name_is_read_back() {
        for (is, code_is, also) in NAMED {
            assert_eq!(name(code_is), is);
            also.iter().chain([&is]).for_each(|n| assert_eq!(code(n), Some(code_is), "{n}"));
        }
        // Whatever the code, and whatever keyboard this runs on
        for n in 0..=0xFE {
            assert_eq!(code(&name(n)), Some(n), "{n:#x} is {}", name(n));
        }
        for (is, sign, _) in SIGNS {
            assert_eq!(code(is), code(&sign.to_string()), "{is}");
        }
    }
}
