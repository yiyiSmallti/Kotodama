//! Which key of the keyboard is which.

use std::collections::HashMap;

use objc2_core_graphics::{CGEvent, CGEventFlags as Flags};

pub const ESCAPE: u16 = 0x35;
pub const RETURN: u16 = 0x24;
pub const TAB: u16 = 0x30;
/// It says whether it is on, not whether somebody holds it.
pub const CAPS_LOCK: u16 = 0x39;

/// The number of a key that has a name.
pub fn named(key: &str) -> Option<u16> {
    const F: [u16; 12] = [
        0x7a, 0x78, 0x63, 0x76, 0x60, 0x61, 0x62, 0x64, 0x65, 0x6d, 0x67, 0x6f,
    ];
    Some(match key {
        "ctrl" => 0x3b,
        "alt" => 0x3a,
        "shift" => 0x38,
        "super" => 0x37,
        "return" => RETURN,
        "tab" => TAB,
        "space" => 0x31,
        "backspace" => 0x33,
        "delete" => 0x75,
        "escape" => ESCAPE,
        "home" => 0x73,
        "end" => 0x77,
        "pageup" => 0x74,
        "pagedown" => 0x79,
        "up" => 0x7e,
        "down" => 0x7d,
        "left" => 0x7b,
        "right" => 0x7c,
        "capslock" => CAPS_LOCK,
        // What sits there on keyboards made for a Mac.
        "insert" => 0x72,
        "printscreen" => 0x69,
        _ => {
            let n: usize = key.strip_prefix('f')?.parse().ok()?;
            *F.get(n.checked_sub(1)?)?
        }
    })
}

/// What an event says while this key is down: the kind, and which of the two it is.
pub fn modifier(code: u16) -> Option<(Flags, u64)> {
    Some(match code {
        0x37 => (Flags::MaskCommand, 0x08),
        0x36 => (Flags::MaskCommand, 0x10),
        0x38 => (Flags::MaskShift, 0x02),
        0x3c => (Flags::MaskShift, 0x04),
        0x3a => (Flags::MaskAlternate, 0x20),
        0x3d => (Flags::MaskAlternate, 0x40),
        0x3b => (Flags::MaskControl, 0x0001),
        0x3e => (Flags::MaskControl, 0x2000),
        CAPS_LOCK => (Flags::MaskAlphaShift, 0),
        0x3f => (Flags::MaskSecondaryFn, 0),
        _ => return None,
    })
}

/// Command, Option or Control.
pub fn is_chord(code: u16) -> bool {
    matches!(code, 0x36 | 0x37 | 0x3a | 0x3b | 0x3d | 0x3e)
}

/// What a key writes.
pub fn writes(code: u16, with: Flags) -> Option<char> {
    let e = CGEvent::new_keyboard_event(None, code, true)?;
    CGEvent::set_flags(Some(&e), with);
    let (mut n, mut to) = (0, [0u16; 4]);
    unsafe { CGEvent::keyboard_get_unicode_string(Some(&e), 4, &mut n, to.as_mut_ptr()) };
    let mut all = char::decode_utf16(to[..(n as usize).min(4)].iter().copied());
    match (all.next(), all.next()) {
        (Some(Ok(c)), None) => Some(c),
        _ => None,
    }
}

pub fn is_letter(code: u16) -> bool {
    writes(code, Flags::empty()).is_some_and(char::is_alphabetic)
}

/// Which key writes what, and with which others.
pub type Layout = HashMap<char, (u16, Flags)>;

pub fn layout() -> Layout {
    let mut all = Layout::new();
    // Japanese keyboards have some of their own.
    let keys = (0..RETURN).chain(RETURN + 1..TAB).chain([0x32, 0x5d, 0x5e]);
    for code in keys {
        for with in [Flags::empty(), Flags::MaskShift] {
            if let Some(c) = writes(code, with).filter(|c| !c.is_control()) {
                all.entry(c).or_insert((code, with));
            }
        }
    }
    all
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names() {
        for k in crate::input::NAMED_KEYS {
            assert!(named(k).is_some(), "{k}");
        }
        assert_eq!(named("f12"), Some(0x6f));
        assert_eq!(named("f13"), None);
        assert_eq!(named("f0"), None);
        assert_eq!(named("a"), None);
    }

    #[test]
    fn letters() {
        let all = layout();
        assert!(all.len() > 80, "{all:?}");
        for (c, (code, with)) in all {
            assert_eq!(writes(code, with), Some(c));
        }
    }
}
