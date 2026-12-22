//! Input methods, as somebody needs them to write Chinese: they make words of the letters that
//! are typed.

use std::mem::size_of;

use windows_sys::Win32::UI::Input::Ime::ImmGetDefaultIMEWnd;
use windows_sys::Win32::UI::WindowsAndMessaging::*;

use super::{front, Hwnd};

/// Questions to an input method, which have no names in the headers: whether it is on, and what
/// it makes of letters.
const IS_ON: usize = 5;
const MODE: usize = 1;
/// Words of its own language.
const NATIVE: usize = 1;
/// Programs that hang do not answer.
const PATIENCE: u32 = 50;
/// What shows the user the words that they can choose from.
const OFFERS: &str = "Microsoft.IME.UIManager.CandidateWindow.Host";

/// The part of the window in front that has the keyboard, and whether a menu is open there.
fn focus() -> Option<(Hwnd, bool)> {
    let w = front()?;
    let mut info = GUITHREADINFO {
        cbSize: size_of::<GUITHREADINFO>() as u32,
        ..GUITHREADINFO::default()
    };
    if unsafe { GetGUIThreadInfo(w.thread().0, &mut info) } == 0 {
        return Some((w, false));
    }
    let part = info.hwndFocus as isize;
    let menu = GUI_INMENUMODE | GUI_POPUPMENUMODE | GUI_SYSTEMMENUMODE;
    let part = if part == 0 { w } else { Hwnd(part) };
    Some((part, info.flags & menu != 0))
}

pub fn menu() -> bool {
    focus().is_some_and(|f| f.1)
}

/// Whether the window that has the keyboard makes words of letters.
pub fn is_on() -> bool {
    let Some((part, _)) = focus() else {
        return false;
    };
    let method = unsafe { ImmGetDefaultIMEWnd(part.raw()) };
    let ask = |what| {
        let (mut answer, how) = (0, SMTO_ABORTIFHUNG);
        let to = &raw mut answer;
        let ok = unsafe { SendMessageTimeoutW(method, WM_IME_CONTROL, what, 0, how, PATIENCE, to) };
        (ok != 0).then_some(answer)
    };
    !method.is_null()
        && ask(IS_ON).is_some_and(|on| on != 0)
        && ask(MODE).is_some_and(|mode| mode & NATIVE != 0)
}

/// Whether this window shows words to choose from.
pub fn offers(w: Hwnd) -> bool {
    let mut name = [0; 64];
    let n = unsafe { GetClassNameW(w.raw(), name.as_mut_ptr(), name.len() as i32) };
    OFFERS
        .encode_utf16()
        .eq(name[..n.max(0) as usize].iter().copied())
}
