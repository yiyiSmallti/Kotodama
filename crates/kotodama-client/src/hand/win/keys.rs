//! Which key of the keyboard is which.

use windows_sys::Win32::UI::Input::KeyboardAndMouse::*;

use super::front;

/// The number of a key that has a name.
pub fn named(key: &str) -> Option<VIRTUAL_KEY> {
    Some(match key {
        "ctrl" => VK_CONTROL,
        "alt" => VK_MENU,
        "shift" => VK_SHIFT,
        "super" => VK_LWIN,
        "return" => VK_RETURN,
        "tab" => VK_TAB,
        "space" => VK_SPACE,
        "backspace" => VK_BACK,
        "delete" => VK_DELETE,
        "escape" => VK_ESCAPE,
        "home" => VK_HOME,
        "end" => VK_END,
        "pageup" => VK_PRIOR,
        "pagedown" => VK_NEXT,
        "up" => VK_UP,
        "down" => VK_DOWN,
        "left" => VK_LEFT,
        "right" => VK_RIGHT,
        "capslock" => VK_CAPITAL,
        "insert" => VK_INSERT,
        "printscreen" => VK_SNAPSHOT,
        _ => {
            let n: u16 = key.strip_prefix('f')?.parse().ok()?;
            (1..=12).contains(&n).then_some(VK_F1 + n - 1)?
        }
    })
}

/// The key that writes a character, and whether it takes Shift.
pub fn writes(c: char) -> Option<(VIRTUAL_KEY, bool)> {
    let unit = u16::try_from(u32::from(c)).ok()?;
    let r = unsafe { VkKeyScanExW(unit, layout()) };
    let (vk, with) = (r as u16 & 0xff, r >> 8);
    match with {
        0 | 1 if r != -1 => Some((vk, with == 1)),
        // Shortcuts go by the letter on the key even where it writes another alphabet.
        _ if c.is_ascii_alphanumeric() => Some((c.to_ascii_uppercase() as u16, false)),
        _ => None,
    }
}

/// The layout of the keyboard in the window that has it.
fn layout() -> HKL {
    let thread = front().map_or(0, |w| w.thread().0);
    unsafe { GetKeyboardLayout(thread) }
}

/// What the keyboard itself would send for a key, and whether that is one of those that were added
/// to it later.
pub fn scan(vk: VIRTUAL_KEY) -> (u16, bool) {
    let code = unsafe { MapVirtualKeyExW(vk.into(), MAPVK_VK_TO_VSC_EX, layout()) };
    let added = [
        VK_INSERT,
        VK_DELETE,
        VK_HOME,
        VK_END,
        VK_PRIOR,
        VK_NEXT,
        VK_LEFT,
        VK_UP,
        VK_RIGHT,
        VK_DOWN,
        VK_SNAPSHOT,
        VK_LWIN,
        VK_RWIN,
    ];
    (code as u16 & 0xff, added.contains(&vk))
}

/// The left and the right one of a pair as one.
pub fn plain(vk: VIRTUAL_KEY) -> VIRTUAL_KEY {
    match vk {
        VK_LSHIFT | VK_RSHIFT => VK_SHIFT,
        VK_LCONTROL | VK_RCONTROL => VK_CONTROL,
        VK_LMENU | VK_RMENU => VK_MENU,
        VK_RWIN => VK_LWIN,
        vk => vk,
    }
}

pub fn is_modifier(vk: VIRTUAL_KEY) -> bool {
    is_chord(vk) || vk == VK_SHIFT
}

/// Ctrl, Alt or the Windows key.
pub fn is_chord(vk: VIRTUAL_KEY) -> bool {
    matches!(vk, VK_CONTROL | VK_MENU | VK_LWIN)
}

pub fn is_letter(vk: VIRTUAL_KEY) -> bool {
    match vk {
        VK_A..=VK_Z => true,
        VK_OEM_1..=VK_OEM_3 | VK_OEM_4..=VK_OEM_8 | VK_OEM_102 => {
            let c = unsafe { MapVirtualKeyExW(vk.into(), MAPVK_VK_TO_CHAR, layout()) };
            // The highest bit marks an accent that waits for its letter.
            char::from_u32(c & 0xffff).is_some_and(char::is_alphabetic)
        }
        _ => false,
    }
}

/// Keys, one bit for each.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub struct Set([u64; 4]);

impl Set {
    pub fn put(&mut self, vk: VIRTUAL_KEY, on: bool) {
        let (i, bit) = (usize::from(vk) / 64 % 4, 1 << (vk % 64));
        match on {
            true => self.0[i] |= bit,
            false => self.0[i] &= !bit,
        }
    }

    pub fn iter(self) -> impl Iterator<Item = VIRTUAL_KEY> {
        (0..256).filter(move |vk| self.0[usize::from(*vk) / 64] >> (vk % 64) & 1 != 0)
    }

    pub fn is_empty(&self) -> bool {
        self.0 == [0; 4]
    }

    pub fn or(self, o: Self) -> Self {
        Self(std::array::from_fn(|i| self.0[i] | o.0[i]))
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
        assert_eq!(named("f12"), Some(VK_F12));
        assert_eq!(named("f13"), None);
        assert_eq!(named("a"), None);
    }

    #[test]
    fn sets() {
        let mut s = Set::default();
        for vk in [0, 63, 64, 255] {
            s.put(vk, true);
        }
        s.put(63, false);
        assert_eq!(s.iter().collect::<Vec<_>>(), [0, 64, 255]);
        assert!(!s.is_empty() && Set::default().is_empty());
    }
}
