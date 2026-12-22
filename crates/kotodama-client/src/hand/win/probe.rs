//! What the user does with keyboard and mouse. The system tells us of every key and click,
//! wherever it goes, and what we press ourselves is marked.

use std::mem::size_of;
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
use std::sync::Mutex;

use anyhow::{ensure, Result};
use windows_sys::Win32::Foundation::{HWND, POINT};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{VIRTUAL_KEY, VK_ESCAPE};
use windows_sys::Win32::UI::Input::*;
use windows_sys::Win32::UI::WindowsAndMessaging::*;

use super::keys::{is_chord, is_letter, plain};
use super::OURS;
use crate::hand::set::Set;
use crate::takeover::{Held, InputProbe, InputSample};

/// A key that goes down or up, and when.
#[derive(Clone, Copy)]
struct Stroke {
    time: u32,
    vk: VIRTUAL_KEY,
    down: bool,
    ours: bool,
}

/// What the guard has caught. The system may not tell anybody of that.
static CAUGHT: Mutex<Vec<Stroke>> = Mutex::new(Vec::new());
/// The user has put the cursor somewhere, with something that knows its place on the screen.
pub static PLACED: AtomicBool = AtomicBool::new(false);

pub fn heard(time: u32, vk: VIRTUAL_KEY, down: bool) {
    let mut all = CAUGHT.lock().unwrap_or_else(|e| e.into_inner());
    // There may be nobody who asks for them.
    if all.len() < 1000 {
        let ours = false;
        all.push(Stroke {
            time,
            vk,
            down,
            ours,
        });
    }
}

#[derive(Clone, Copy, Default)]
struct Down {
    keys: Set,
    buttons: u32,
}

pub struct Probe {
    window: HWND,
    theirs: Down,
    ours: Down,
}

const KEYBOARDS: u16 = 6;
const MICE: u16 = 2;
/// The left, right and middle one: the bit of each when it goes down, followed by the one for up.
const BUTTONS: [u32; 3] = [
    RI_MOUSE_LEFT_BUTTON_DOWN,
    RI_MOUSE_RIGHT_BUTTON_DOWN,
    RI_MOUSE_MIDDLE_BUTTON_DOWN,
];
/// No key, but part of what old keyboards send for some.
const NO_KEY: u16 = 0xff;

impl Probe {
    pub fn open() -> Result<Self> {
        // Something has to hear of it. This one is never seen, and gets nothing else.
        let window = unsafe {
            CreateWindowExW(
                0,
                windows_sys::core::w!("STATIC"),
                null(),
                0,
                0,
                0,
                0,
                0,
                HWND_MESSAGE,
                null_mut(),
                GetModuleHandleW(null()),
                null(),
            )
        };
        let error = std::io::Error::last_os_error;
        ensure!(!window.is_null(), "no window to listen with: {}", error());
        let probe = Self {
            window,
            theirs: Down::default(),
            ours: Down::default(),
        };
        ensure!(
            register(RIDEV_INPUTSINK, window),
            "Windows does not tell us what the user does: {}",
            error()
        );
        Ok(probe)
    }
}

impl Drop for Probe {
    fn drop(&mut self) {
        register(RIDEV_REMOVE, null_mut());
        unsafe { DestroyWindow(self.window) };
    }
}

fn register(flags: RAWINPUTDEVICE_FLAGS, window: HWND) -> bool {
    let all = [KEYBOARDS, MICE].map(|usage| RAWINPUTDEVICE {
        // Of the generic desktop devices.
        usUsagePage: 1,
        usUsage: usage,
        dwFlags: flags,
        hwndTarget: window,
    });
    let size = size_of::<RAWINPUTDEVICE>() as u32;
    unsafe { RegisterRawInputDevices(all.as_ptr(), all.len() as u32, size) != 0 }
}

fn read(input: HRAWINPUT) -> Option<RAWINPUT> {
    let mut r = RAWINPUT::default();
    let mut size = size_of::<RAWINPUT>() as u32;
    let head = size_of::<RAWINPUTHEADER>() as u32;
    let to = (&raw mut r).cast();
    let n = unsafe { GetRawInputData(input, RID_INPUT, to, &mut size, head) };
    (n != u32::MAX && n > 0).then_some(r)
}

impl InputProbe for Probe {
    fn sample(&mut self) -> Option<InputSample> {
        let mut keys = std::mem::take(&mut *CAUGHT.lock().unwrap_or_else(|e| e.into_inner()));
        let mut m = MSG::default();
        while unsafe { PeekMessageW(&mut m, null_mut(), 0, 0, PM_REMOVE) } != 0 {
            let input = (m.message == WM_INPUT).then(|| read(m.lParam as HRAWINPUT));
            match input.flatten() {
                Some(r) if r.header.dwType == RIM_TYPEKEYBOARD => {
                    let k = unsafe { r.data.keyboard };
                    if k.VKey < NO_KEY {
                        keys.push(Stroke {
                            time: m.time,
                            vk: k.VKey,
                            down: u32::from(k.Flags) & RI_KEY_BREAK == 0,
                            ours: k.ExtraInformation as usize == OURS,
                        });
                    }
                }
                Some(r) if r.header.dwType == RIM_TYPEMOUSE => {
                    let k = unsafe { r.data.mouse };
                    let ours = k.ulExtraInformation as usize == OURS;
                    let who = if ours {
                        &mut self.ours
                    } else {
                        &mut self.theirs
                    };
                    let flags = u32::from(unsafe { k.Anonymous.Anonymous.usButtonFlags });
                    for b in BUTTONS {
                        if flags & b != 0 {
                            who.buttons |= b;
                        }
                        if flags & b << 1 != 0 {
                            who.buttons &= !b;
                        }
                    }
                    if !ours && k.usFlags & MOUSE_MOVE_ABSOLUTE != 0 {
                        PLACED.store(true, SeqCst);
                    }
                }
                _ => {}
            }
            unsafe { DispatchMessageW(&m) };
        }
        // It may be up again by now.
        let mut tapped = [Set::default(); 2];
        // The clock starts over every few weeks.
        let start = keys.first().map_or(0, |k| k.time);
        keys.sort_by_key(|k| k.time.wrapping_sub(start) as i32);
        for k in keys {
            let who = if k.ours {
                &mut self.ours
            } else {
                &mut self.theirs
            };
            who.keys.put(plain(k.vk), k.down);
            if k.down {
                tapped[usize::from(k.ours)].put(plain(k.vk), true);
            }
        }
        let mut at = POINT::default();
        if unsafe { GetCursorPos(&mut at) } == 0 {
            // Another desktop is there, such as the one that asks for a password.
            (self.theirs, self.ours) = Default::default();
            return None;
        }
        let held = |d: Down, tapped: Set| {
            let keys = d.keys.or(tapped);
            Held {
                escape: keys.iter().any(|k| k == VK_ESCAPE),
                key: !keys.is_empty(),
                letter: keys.iter().any(is_letter),
                chord: keys.iter().any(is_chord),
                button: d.buttons != 0,
            }
        };
        let theirs = held(self.theirs, tapped[0]);
        let all = Down {
            keys: self.theirs.keys.or(self.ours.keys),
            buttons: self.theirs.buttons | self.ours.buttons,
        };
        Some(InputSample {
            cursor: (at.x, at.y),
            theirs,
            any: held(all, tapped[0].or(tapped[1])),
        })
    }
}
