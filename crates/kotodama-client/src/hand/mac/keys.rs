//! Which key of the keyboard is which.

use std::collections::HashMap;
use std::ptr::NonNull;
use std::sync::OnceLock;

use objc2_core_foundation::{CFData, CFRetained, CFString, CFType, Type};
use objc2_core_graphics::CGEventFlags as Flags;

use crate::hand::set::Set;

pub const ESCAPE: u16 = 0x35;
pub const RETURN: u16 = 0x24;
pub const TAB: u16 = 0x30;
const CAPS_LOCK: u16 = 0x39;
const FN: u16 = 0x3f;
/// These do nothing by themselves. The first one says whether it is on, not whether somebody
/// holds it, and the other one may stay down for ever.
pub const IDLE: [u16; 2] = [CAPS_LOCK, FN];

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
        FN => (Flags::MaskSecondaryFn, 0),
        _ => return None,
    })
}

/// What an event says of its key besides that: it is on the keypad, or one that small keyboards
/// have only together with Fn. Arrows are both.
pub fn kind(code: u16) -> Flags {
    let (pad, far) = (Flags::MaskNumericPad, Flags::MaskSecondaryFn);
    match code {
        0x7b..=0x7e => pad | far,
        0x41 | 0x43 | 0x45 | 0x47 | 0x4b | 0x4c | 0x4e | 0x51..=0x59 | 0x5b | 0x5c => pad,
        0x60..=0x65 | 0x67 | 0x69..=0x6b | 0x6d | 0x6f | 0x71..=0x7a => far,
        _ => Flags::empty(),
    }
}

/// Command, Option or Control.
pub fn is_chord(code: u16) -> bool {
    matches!(code, 0x36 | 0x37 | 0x3a | 0x3b | 0x3d | 0x3e)
}

/// Which key writes what, and with which others.
pub type Layout = HashMap<char, (u16, Flags)>;

static LAYOUT: OnceLock<Layout> = OnceLock::new();

/// The keyboard as it was when the program started.
pub fn layout() -> &'static Layout {
    LAYOUT.get_or_init(|| read(american))
}

/// What a key writes together with Shift.
pub fn shifted(code: u16) -> Option<char> {
    let mut all = layout().iter();
    all.find_map(|(c, by)| (*by == (code, SHIFTED)).then_some(*c))
}

/// Finds out what the keys of this keyboard write. Only the main thread may ask.
pub fn learn() {
    if unsafe { libc::pthread_main_np() } == 0 {
        return;
    }
    if let Some(keyboard) = Keyboard::current() {
        let _ = LAYOUT.set(read(|code, shift| keyboard.writes(code, shift)));
    }
}

fn read(writes: impl Fn(u16, bool) -> Option<char>) -> Layout {
    let mut all = Layout::new();
    // Japanese keyboards have some of their own.
    let keys = (0..RETURN).chain(RETURN + 1..TAB).chain(TAB + 1..0x33);
    for code in keys.chain([0x5d, 0x5e]) {
        for shift in [false, true] {
            if let Some(c) = writes(code, shift).filter(|c| !c.is_control()) {
                let with = if shift { SHIFTED } else { Flags::empty() };
                all.entry(c).or_insert((code, with));
            }
        }
    }
    all
}

/// What most keyboards write, more or less.
fn american(code: u16, shift: bool) -> Option<char> {
    const PLAIN: &str = "asdfhgzxcv\u{a7}bqweryt123465=97-80]ou[ip\nlj'k;\\,/nm.\t `";
    const SHIFT: &str = "ASDFHGZXCV\u{b1}BQWERYT!@#$^%+(&_*)}OU{IP\nLJ\"K:|<?NM>\t ~";
    let all = if shift { SHIFT } else { PLAIN };
    all.chars().nth(code.into())
}

/// Whether it ends a word, or chooses one from what an input method offers.
pub fn is_end(code: u16) -> bool {
    const SPACE: u16 = 0x31;
    const DIGITS: [u16; 10] = [0x12, 0x13, 0x14, 0x15, 0x17, 0x16, 0x1a, 0x1c, 0x19, 0x1d];
    let keypad = matches!(code, 0x4c | 0x52..=0x59 | 0x5b | 0x5c);
    keypad || DIGITS.contains(&code) || matches!(code, SPACE | RETURN | TAB | ESCAPE)
}

pub fn is_letter(code: u16) -> bool {
    static LETTERS: OnceLock<Set> = OnceLock::new();
    let find = || {
        let mut all = Set::default();
        for (c, (code, _)) in layout() {
            if c.is_alphabetic() {
                all.put(*code, true);
            }
        }
        all
    };
    LETTERS.get_or_init(find).has(code)
}

/// The left Shift key.
const SHIFTED: Flags = Flags(Flags::MaskShift.0 | 0x02);

#[link(name = "Carbon", kind = "framework")]
unsafe extern "C-unwind" {
    static kTISPropertyUnicodeKeyLayoutData: &'static CFString;
    fn TISCopyCurrentKeyboardLayoutInputSource() -> Option<NonNull<CFType>>;
    fn TISGetInputSourceProperty(of: &CFType, name: &CFString) -> *const CFData;
    fn LMGetKbdType() -> u8;
    fn UCKeyTranslate(
        layout: *const u8,
        code: u16,
        action: u16,
        modifiers: u32,
        kind: u32,
        options: u32,
        dead: *mut u32,
        most: usize,
        n: *mut usize,
        to: *mut u16,
    ) -> i32;
}

/// The keyboard that the user has chosen.
struct Keyboard {
    layout: CFRetained<CFData>,
    kind: u32,
}

impl Keyboard {
    fn current() -> Option<Self> {
        unsafe {
            let source = CFRetained::from_raw(TISCopyCurrentKeyboardLayoutInputSource()?);
            let layout = TISGetInputSourceProperty(&source, kTISPropertyUnicodeKeyLayoutData);
            Some(Self {
                layout: layout.as_ref()?.retain(),
                kind: LMGetKbdType().into(),
            })
        }
    }

    /// Nothing for keys that only put an accent on the next letter.
    fn writes(&self, code: u16, shift: bool) -> Option<char> {
        const DOWN: u16 = 0;
        let (mut dead, mut n, mut to) = (0, 0, [0u16; 4]);
        let r = unsafe {
            UCKeyTranslate(
                self.layout.byte_ptr(),
                code,
                DOWN,
                if shift { 2 } else { 0 },
                self.kind,
                0,
                &mut dead,
                to.len(),
                &mut n,
                to.as_mut_ptr(),
            )
        };
        let mut all = char::decode_utf16(to[..n.min(4)].iter().copied());
        match (r, all.next(), all.next()) {
            (0, Some(Ok(c)), None) => Some(c),
            _ => None,
        }
    }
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
    fn kinds() {
        let of = |k| kind(named(k).unwrap());
        assert_eq!(of("left"), Flags::MaskNumericPad | Flags::MaskSecondaryFn);
        for k in [
            "f1", "f5", "f12", "home", "end", "pageup", "pagedown", "delete",
        ] {
            assert_eq!(of(k), Flags::MaskSecondaryFn, "{k}");
        }
        for k in ["return", "backspace", "tab", "escape", "space", "shift"] {
            assert_eq!(of(k), Flags::empty(), "{k}");
        }
    }

    #[test]
    fn letters() {
        let all = read(american);
        assert_eq!(all[&'a'], (0, Flags::empty()));
        assert_eq!(all[&'.'], (0x2f, Flags::empty()));
        assert_eq!(all[&'~'], (0x32, SHIFTED));
        assert_eq!(all.len(), 2 * 48 + 1);
        assert!(is_letter(0) && !is_letter(0x2f));
        assert_eq!((shifted(0), shifted(0x2f)), (Some('A'), Some('>')));
        let ends = |c| is_end(all[&c].0);
        assert!("0123456789".chars().all(ends));
        assert!(!"abcxyz-=[];',.".chars().any(ends));
    }
}
