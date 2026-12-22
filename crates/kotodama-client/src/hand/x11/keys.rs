//! What the keys of an X server mean.

use x11rb::protocol::xproto::{Keycode, Keysym};

/// Keys, one bit for each, as the server tells which are down.
pub type Set = [u8; 32];

pub struct Keys {
    first: Keycode,
    per: usize,
    syms: Vec<Keysym>,
    /// Keys without a meaning, to lend one to.
    pub spare: Vec<Keycode>,
    /// One that never gets any. Among others it tells how far the server is.
    pub mark: Option<Keycode>,
    /// Characters that have one for now.
    pub borrowed: Vec<(Keysym, Keycode)>,
}

impl Keys {
    pub fn new(first: Keycode, per: u8, syms: Vec<Keysym>) -> Self {
        let per = (per as usize).max(1);
        let mut spare: Vec<Keycode> = syms
            .chunks(per)
            .enumerate()
            .filter(|(_, s)| s.iter().all(|x| *x == 0))
            .map(|(i, _)| first + i as u8)
            .collect();
        Self {
            first,
            per,
            syms,
            mark: spare.pop(),
            spare,
            borrowed: Vec::new(),
        }
    }

    /// The spare key that has this character for now.
    pub fn lent(&self, sym: Keysym) -> Option<Keycode> {
        self.borrowed.iter().find(|l| l.0 == sym).map(|l| l.1)
    }

    /// The key that has it in a layout, and whether it takes Shift.
    pub fn find(&self, sym: Keysym, layout: usize) -> Option<(Keycode, bool)> {
        // The list has two layouts, each without and with Shift. More are not in it.
        let on = |shift: usize| {
            let keys = self.syms.chunks(self.per);
            keys.enumerate()
                .find(|(_, s)| {
                    let one = s.iter().skip(2).all(|x| *x == 0);
                    let i = if one { shift } else { 2 * layout + shift };
                    layout < 2 && s.get(i) == Some(&sym) && !is_keypad(s[0])
                })
                .map(|(i, _)| (self.first + i as u8, shift == 1))
        };
        on(0).or_else(|| on(1))
    }

    /// All keys that mean such a thing without Shift.
    pub fn all(&self, such: impl Fn(Keysym) -> bool) -> Set {
        let mut set = Set::default();
        for (i, syms) in self.syms.chunks(self.per).enumerate() {
            if such(syms[0]) {
                let code = self.first as usize + i;
                set[code / 8] |= 1 << (code % 8);
            }
        }
        set
    }
}

pub fn is_letter(sym: Keysym) -> bool {
    match sym {
        0x20..=0xff => char::from(sym as u8).is_alphabetic(),
        // Other alphabets have names from before Unicode, too.
        0x1a1..=0x13be => true,
        _ => sym
            .checked_sub(0x0100_0000)
            .and_then(char::from_u32)
            .is_some_and(char::is_alphabetic),
    }
}

/// Whether it ends a word, or chooses one from what an input method offers.
pub fn is_end(sym: Keysym) -> bool {
    // Space, digits, Tab, Return, Escape, and those of the keypad.
    matches!(sym, 0x20 | 0x30..=0x39 | 0xff09 | 0xff0d | 0xff1b | 0xff80..=0xffbd)
}

/// Ctrl, Meta, Alt and Super, as in what changes windows.
pub fn is_chord(sym: Keysym) -> bool {
    matches!(sym, 0xffe3 | 0xffe4 | 0xffe7..=0xffec)
}

fn is_keypad(sym: Keysym) -> bool {
    (0xff80..=0xffbd).contains(&sym)
}

pub const SHIFT: Keysym = 0xffe1;

/// The name that X has for a character; `None` for control characters.
pub fn keysym(c: char) -> Option<Keysym> {
    Some(match c {
        '\n' => 0xff0d,
        '\t' => 0xff09,
        ' '..='~' | '\u{a0}'..='\u{ff}' => c as u32,
        c if c.is_control() => return None,
        c => 0x0100_0000 | c as u32,
    })
}

pub fn named(key: &str) -> Option<Keysym> {
    Some(match key {
        "ctrl" => 0xffe3,
        "alt" => 0xffe9,
        "shift" => SHIFT,
        "super" => 0xffeb,
        "return" => 0xff0d,
        "tab" => 0xff09,
        "space" => 0x20,
        "backspace" => 0xff08,
        "delete" => 0xffff,
        "escape" => 0xff1b,
        "home" => 0xff50,
        "left" => 0xff51,
        "up" => 0xff52,
        "right" => 0xff53,
        "down" => 0xff54,
        "pageup" => 0xff55,
        "pagedown" => 0xff56,
        "end" => 0xff57,
        "printscreen" => 0xff61,
        "insert" => 0xff63,
        "capslock" => 0xffe5,
        _ => {
            let f = key.strip_prefix('f').and_then(|n| n.parse::<u32>().ok());
            if let Some(n @ 1..=12) = f {
                return Some(0xffbd + n);
            }
            let mut chars = key.chars();
            return chars
                .next()
                .filter(|_| chars.next().is_none())
                .and_then(keysym);
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_keys_and_spares() {
        // Codes 10 to 15: a digit, a letter, an empty one, the keypad, one that has no layouts,
        // another empty one.
        let k = Keys::new(
            10,
            4,
            vec![
                0x31, 0x21, 0x31, 0x21, //
                0x61, 0x41, 0x6c6, 0x6e6, //
                0, 0, 0, 0, //
                0xff9c, 0x31, 0, 0, //
                0xffe1, 0, 0, 0, //
                0, 0, 0, 0, //
            ],
        );
        assert_eq!(k.find('1' as u32, 0), Some((10, false)));
        assert_eq!(k.find('!' as u32, 1), Some((10, true)));
        assert_eq!(k.find('A' as u32, 0), Some((11, true)));
        assert_eq!(k.find('a' as u32, 1), None);
        assert_eq!(k.find(0x6c6, 1), Some((11, false)));
        assert_eq!(k.find(0x6c6, 2), None);
        assert_eq!(k.find(SHIFT, 1), Some((14, false)));
        assert_eq!((&k.spare[..], k.mark), (&[12][..], Some(15)));
        let mut set = Set::default();
        set[1] = 1 << 3;
        assert_eq!(k.all(is_letter), set);
    }

    #[test]
    fn names_of_characters_and_keys() {
        assert_eq!(keysym('a'), Some(0x61));
        assert_eq!(keysym('é'), Some(0xe9));
        assert_eq!(keysym('你'), Some(0x0100_4f60));
        assert_eq!(keysym('\n'), named("return"));
        assert_eq!(keysym('\u{7}'), None);
        assert_eq!(named("f12"), Some(0xffc9));
        assert_eq!(named("f"), Some(0x66));
        assert_eq!(named("ctrl"), Some(0xffe3));
        for k in crate::input::NAMED_KEYS {
            assert!(named(k).is_some(), "{k}");
        }
    }
}
