//! Input methods, as somebody needs them to write Chinese: they make words of the letters that
//! are typed.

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

/// Whether the window that has the keyboard makes words of letters.
pub fn is_on() -> bool {
    let Some(w) = front() else {
        return false;
    };
    let method = unsafe { ImmGetDefaultIMEWnd(w.busy().map_or(w.raw(), |i| i.hwndFocus)) };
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
    w.class() == OFFERS
}
