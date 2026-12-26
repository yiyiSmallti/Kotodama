//! Windows activates a popup. NSH has no WindowRef for another app.

use nsh_core::desktop::WindowCloseCause;
use windows_sys::Win32::Foundation::HWND;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    GetForegroundWindow, GetWindowThreadProcessId, SetForegroundWindow,
};

pub fn return_focus() -> impl Fn(WindowCloseCause) {
    // These are borrowed window handles. The system checks they still exist.
    let previous = unsafe { GetForegroundWindow() };
    move |reason| {
        if !matches!(reason, WindowCloseCause::Close | WindowCloseCause::Escape) {
            return;
        }
        // Never pull focus back after the user has switched apps.
        if !previous.is_null() && owner(unsafe { GetForegroundWindow() }) == std::process::id() {
            unsafe { SetForegroundWindow(previous) };
        }
    }
}

fn owner(window: HWND) -> u32 {
    let mut pid = 0;
    unsafe { GetWindowThreadProcessId(window, &mut pid) };
    pid
}
