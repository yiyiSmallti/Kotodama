//! What the keys of an X server mean.

use anyhow::{Context, Result};
use x11rb::connection::RequestConnection;
use x11rb::protocol::xkb::{
    ConnectionExt as _, DeviceSpec, GetMapReply, KeySymMap, KeyType, MapPart, SetMapAux,
    SetMapFlags, VMod,
};
use x11rb::protocol::xproto::{Keycode, Keysym, ModMask};

/// Keys, one bit for each, as the server tells which are down.
pub type Set = [u8; 32];

pub struct Keys {
    first: Keycode,
    kinds: Vec<KeyType>,
    syms: Vec<KeySymMap>,
    /// Keys without a meaning, to lend one to. The last ones go first.
    pub spare: Vec<Keycode>,
    /// One that never gets any. Among others it tells how far the server is.
    pub mark: Option<Keycode>,
    /// Another one, for programs to see.
    pub blank: Option<Keycode>,
    /// Those that are lent, and what they were before.
    lent: Vec<(Keycode, KeySymMap)>,
}

impl Keys {
    pub fn read(conn: &impl RequestConnection, keyboard: DeviceSpec) -> Result<Self> {
        let r = ask(conn, keyboard, MapPart::KEY_TYPES | MapPart::KEY_SYMS)?;
        let kinds = r.map.types_rtrn.unwrap_or_default();
        let syms = r.map.syms_rtrn.context("a keyboard without keys")?;
        Ok(Self::new(r.first_key_sym, kinds, syms))
    }

    fn new(first: Keycode, kinds: Vec<KeyType>, syms: Vec<KeySymMap>) -> Self {
        let all = (first..=Keycode::MAX).zip(&syms);
        let unused = all.filter(|(_, k)| k.syms.iter().all(|s| *s == 0));
        let codes = unused.map(|(code, _)| code);
        let mut spare: Vec<Keycode> = codes.filter(|code| !does_more(*code)).collect();
        Self {
            first,
            kinds,
            syms,
            mark: spare.pop(),
            blank: spare.pop(),
            spare,
            lent: Vec::new(),
        }
    }

    /// Has a spare key mean this, if there is one left. A letter comes with its capital or the
    /// small one, as on other keys. Else programs would turn it round for Caps Lock.
    pub fn lend(&mut self, sym: Keysym, alone: bool) -> Option<Keycode> {
        let code = self.spare.pop()?;
        let (kind, syms) = match sizes(sym).filter(|_| !alone) {
            Some(both) => (LETTER, both.to_vec()),
            None => (ONE_LEVEL, vec![sym]),
        };
        let new = KeySymMap {
            kt_index: [kind, 0, 0, 0],
            group_info: 1,
            width: syms.len() as u8,
            syms,
        };
        let was = std::mem::replace(&mut self.syms[usize::from(code - self.first)], new);
        self.lent.push((code, was));
        Some(code)
    }

    /// Takes them all back, and tells which.
    pub fn take_back(&mut self) -> Vec<Keycode> {
        let mut all = Vec::new();
        while let Some((code, was)) = self.lent.pop() {
            self.syms[usize::from(code - self.first)] = was;
            self.spare.push(code);
            all.push(code);
        }
        all
    }

    pub fn is_lent(&self, code: Keycode) -> bool {
        self.lent.iter().any(|l| l.0 == code)
    }

    pub fn lends(&self) -> bool {
        !self.lent.is_empty()
    }

    /// The key that has it in a layout, and whether it takes Shift. Caps Lock may be on.
    pub fn find(&self, sym: Keysym, layout: usize, lock: bool) -> Option<(Keycode, bool)> {
        let lock = ModMask::from(if lock { u16::from(ModMask::LOCK) } else { 0 });
        let on = |shift: bool| {
            let mods = if shift { lock | ModMask::SHIFT } else { lock };
            let mut all = (self.first..=Keycode::MAX).zip(&self.syms);
            let is = |k: &KeySymMap| self.what(k, layout, mods) == sym && !is_keypad(k.syms[0]);
            all.find(|(_, k)| is(k)).map(|(code, _)| (code, shift))
        };
        on(false).or_else(|| on(true))
    }

    /// What a key means by itself.
    pub fn plain(&self, code: Keycode, layout: usize) -> Keysym {
        let key = code.checked_sub(self.first);
        let key = key.and_then(|i| self.syms.get(usize::from(i)));
        key.map_or(0, |k| self.what(k, layout, ModMask::from(0u16)))
    }

    /// What it means in a layout with these modifiers. 0 is nothing.
    fn what(&self, key: &KeySymMap, layout: usize, mods: ModMask) -> Keysym {
        let groups = usize::from(key.group_info & 0xf).min(key.kt_index.len());
        // One that is the same in all layouts has only the first.
        let Some(group) = layout.checked_rem(groups) else {
            return 0;
        };
        let level = match self.kinds.get(usize::from(key.kt_index[group])) {
            Some(kind) => {
                let is = u16::from(mods) & u16::from(kind.mods_mask);
                let mut all = kind.map.iter().filter(|e| e.active);
                let way = all.find(|e| u16::from(e.mods_mask) == is);
                way.map_or(0, |e| usize::from(e.level))
            }
            None => 0,
        };
        let at = group * usize::from(key.width) + level;
        key.syms.get(at).copied().unwrap_or(0)
    }

    /// All keys that mean such a thing without Shift.
    pub fn all(&self, such: impl Fn(Keysym) -> bool) -> Set {
        let mut set = Set::default();
        for (code, key) in (self.first..=Keycode::MAX).zip(&self.syms) {
            if such(key.syms.first().copied().unwrap_or(0)) {
                set[usize::from(code / 8)] |= 1 << (code % 8);
            }
        }
        set
    }

    /// Tells the server what these keys mean by now.
    ///
    /// Only on the keyboard that we type on: the user's own keeps its keys as they are. The
    /// server tells every program about each change, and window managers take hold of all their
    /// shortcuts anew then, with the user's next click waiting for them. So this is one, whatever
    /// it takes. What lies in between is written once more as it is.
    pub fn write(
        &self,
        conn: &impl RequestConnection,
        keyboard: DeviceSpec,
        keys: &[Keycode],
    ) -> Result<()> {
        let (Some(from), Some(to)) = (keys.iter().min(), keys.iter().max()) else {
            return Ok(());
        };
        let now = ask(conn, keyboard, MapPart::KEY_SYMS)?;
        let syms = now.map.syms_rtrn.unwrap_or_default();
        let all = (now.first_key_sym..=Keycode::MAX).zip(syms);
        let all = all.filter(|(code, _)| (from..=to).contains(&code));
        let new = |(code, is): (Keycode, KeySymMap)| match keys.contains(&code) {
            true => self.syms[usize::from(code - self.first)].clone(),
            false => is,
        };
        let syms: Vec<KeySymMap> = all.map(new).collect();
        let count = syms.len() as u8;
        let total = syms.iter().map(|k| k.syms.len()).sum::<usize>() as u16;
        let (first, last) = (now.min_key_code, now.max_key_code);
        let (same, none) = (SetMapFlags::from(0u16), VMod::from(0u16));
        let what = SetMapAux::new().syms(syms);
        conn.xkb_set_map(
            keyboard, same, first, last, 0, 0, *from, count, total, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
            0, 0, 0, 0, 0, none, &what,
        )?
        .check()?;
        Ok(())
    }
}

fn ask(conn: &impl RequestConnection, keyboard: DeviceSpec, what: MapPart) -> Result<GetMapReply> {
    let (part, none) = (MapPart::from(0u8), VMod::from(0u16));
    let r = conn.xkb_get_map(
        keyboard, what, part, 0, 0, 0, 0, 0, 0, 0, 0, none, 0, 0, 0, 0, 0, 0,
    )?;
    Ok(r.reply()?)
}

/// Two of the kinds that every keyboard has.
const ONE_LEVEL: u8 = 0;
const LETTER: u8 = 2;

/// The small letter and the capital, if it is one of them. A few small ones have none; they take
/// its place.
fn sizes(sym: Keysym) -> Option<[Keysym; 2]> {
    let c = character(sym)?;
    let (small, large) = (
        Vec::from_iter(c.to_lowercase()),
        Vec::from_iter(c.to_uppercase()),
    );
    match (&small[..], &large[..]) {
        ([one], [other]) if one == other => None,
        ([small], [large]) if [small, large].contains(&&c) => {
            Some([keysym(*small)?, keysym(*large)?])
        }
        _ => Some([0, sym]),
    }
}

/// Browsers know some keys by their number, whatever they mean: they go back, or load the page
/// once more. The numbers are Linux's own, and 8.
fn does_more(code: Keycode) -> bool {
    match code {
        // Sound and power.
        121..=124 => true,
        // From stopping to the calculator, sleeping, and waking up.
        136..=148 | 150..=152 => true,
        // Mail, back and forward, disks and music.
        158..=167 | 169..=177 => true,
        // Settings, home and loading anew.
        179..=181 => true,
        // Close, print, search, brightness, send, networks and screens.
        208..=216 | 223..=225 | 231..=247 | 249.. => true,
        _ => false,
    }
}

pub fn is_letter(sym: Keysym) -> bool {
    // Other alphabets have names from before Unicode, too.
    matches!(sym, 0x1a1..=0x13be) || character(sym).is_some_and(char::is_alphabetic)
}

fn character(sym: Keysym) -> Option<char> {
    match sym {
        0x20..=0xff => Some(char::from(sym as u8)),
        _ => char::from_u32(sym.checked_sub(0x0100_0000)?),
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
    use x11rb::protocol::xkb::KTMapEntry;

    /// The kinds that every keyboard has: one level, two, letters.
    fn kinds() -> Vec<KeyType> {
        let kind = |mods: u16, levels: &[(u16, u8)]| KeyType {
            mods_mask: mods.into(),
            num_levels: 1 + u8::from(mods != 0),
            map: Vec::from_iter(levels.iter().map(|(mods, level)| KTMapEntry {
                active: true,
                mods_mask: (*mods).into(),
                level: *level,
                ..Default::default()
            })),
            ..Default::default()
        };
        vec![kind(0, &[]), kind(1, &[(1, 1)]), kind(3, &[(1, 1), (2, 1)])]
    }

    fn key(kind: u8, width: u8, syms: &[Keysym]) -> KeySymMap {
        KeySymMap {
            kt_index: [kind; 4],
            group_info: (syms.len() / usize::from(width.max(1))) as u8,
            width,
            syms: syms.to_vec(),
        }
    }

    #[test]
    fn finds_keys_and_spares() {
        // A digit, a letter in two layouts, the keypad, Shift, and some without a meaning.
        let mut syms = vec![
            key(1, 2, &[0x31, 0x21]),
            key(2, 2, &[0x61, 0x41, 0x6c6, 0x6e6]),
            key(1, 2, &[0xff9c, 0x31]),
            key(0, 1, &[0xffe1]),
        ];
        syms.extend(vec![key(0, 0, &[]); 6]);
        let k = Keys::new(10, kinds(), syms);
        assert_eq!(k.find('1' as u32, 0, false), Some((10, false)));
        assert_eq!(k.find('1' as u32, 1, true), Some((10, false)));
        assert_eq!(k.find('!' as u32, 1, false), Some((10, true)));
        assert_eq!(k.find('A' as u32, 0, false), Some((11, true)));
        // Caps Lock turns letters round, in every layout.
        assert_eq!(k.find('A' as u32, 0, true), Some((11, false)));
        assert_eq!(k.find('a' as u32, 0, true), Some((11, true)));
        assert_eq!(k.find('a' as u32, 1, false), None);
        assert_eq!(k.find(0x6c6, 1, false), Some((11, false)));
        assert_eq!(k.find(0x6c6, 1, true), Some((11, true)));
        assert_eq!(k.find(0x6c6, 3, false), Some((11, false)));
        assert_eq!(k.find(SHIFT, 1, false), Some((13, false)));
        assert_eq!(
            (k.plain(11, 1), k.plain(14, 0), k.plain(9, 0)),
            (0x6c6, 0, 0)
        );
        assert_eq!(
            (k.mark, k.blank, &k.spare[..]),
            (Some(19), Some(18), &[14, 15, 16, 17][..])
        );
        let mut set = Set::default();
        set[1] = 1 << 3;
        assert_eq!(k.all(is_letter), set);
    }

    #[test]
    fn lends_none_that_a_browser_knows() {
        let k = Keys::new(8, kinds(), vec![key(0, 0, &[]); 248]);
        // Those that no keyboard of a Linux desktop has.
        for code in [
            8, 93, 97, 103, 120, 132, 149, 154, 168, 178, 183, 184, 197, 202, 217, 219, 222,
        ] {
            assert!(k.spare.contains(&code), "{code}");
        }
        assert_eq!((k.mark, k.blank), (Some(248), Some(230)));
        // Loading the page anew, back, home, mail, less sound.
        for code in [181, 166, 180, 163, 122] {
            assert!(!k.spare.contains(&code), "{code}");
        }
    }

    #[test]
    fn lends_letters_in_pairs() {
        let mut k = Keys::new(10, kinds(), vec![key(0, 0, &[]); 5]);
        let sym = |c| keysym(c).unwrap();
        let lent = ['é', '好', 'ß', 'b'].map(|c| k.lend(sym(c), false));
        assert_eq!(lent, [Some(12), Some(11), Some(10), None]);
        for (c, lock, key) in [
            ('é', false, (12, false)),
            ('É', false, (12, true)),
            ('é', true, (12, true)),
            ('É', true, (12, false)),
            ('好', true, (11, false)),
            ('ß', false, (10, true)),
            ('ß', true, (10, false)),
        ] {
            assert_eq!(k.find(sym(c), 1, lock), Some(key), "{c} {lock}");
        }
        assert!(k.lends() && k.is_lent(10) && !k.is_lent(13));
        assert_eq!(k.take_back(), [10, 11, 12]);
        assert_eq!(k.find(sym('é'), 0, false), None);
        assert!(!k.lends() && k.spare == [10, 11, 12]);
        // A shortcut has no use for Shift.
        assert_eq!(k.lend(sym('A'), true), Some(12));
        assert_eq!(k.find(sym('A'), 0, false), Some((12, false)));

        assert_eq!(sizes(sym('Ж')), Some([0x0100_0436, 0x0100_0416]));
        assert_eq!(['世', '1'].map(|c| sizes(sym(c))), [None; 2]);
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
