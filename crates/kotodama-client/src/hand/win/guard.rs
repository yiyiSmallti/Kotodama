//! Takes from a window what the user types there.
//!
//! The system asks a hook about every key before any program gets to see it, and waits for the
//! answer. So the hook has a thread of its own that does nothing else. It is there only while the
//! model is at work.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::ptr::null_mut;
use std::sync::mpsc::{sync_channel, SyncSender};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::{sleep, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use windows_sys::Win32::Foundation::{LPARAM, LRESULT, WPARAM};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Threading::{
    GetCurrentThread, GetCurrentThreadId, SetThreadPriority, THREAD_PRIORITY_HIGHEST,
};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{VIRTUAL_KEY, VK_ESCAPE, VK_PACKET};
use windows_sys::Win32::UI::WindowsAndMessaging::*;

use super::probe::heard;
use super::{front, send, stroke, Hwnd, OURS, THEIRS};
use crate::hand::Caught;

/// A window that is given the keyboard and does not have it by then does not want it.
const COMES: Duration = Duration::from_millis(100);
/// If nobody asks for what was caught within this time, nobody will.
const FORGOTTEN: Duration = Duration::from_secs(1);
/// Nobody types any more.
const QUIET: Duration = Duration::from_secs(1);
/// Has the thread give it back.
const GIVE_UP: u32 = WM_APP;

/// A key of the user's that goes down or up.
#[derive(Clone, Copy, Debug)]
struct Key {
    vk: VIRTUAL_KEY,
    scan: u16,
    extended: bool,
    down: bool,
}

#[derive(Default)]
struct State {
    windows: Vec<Hwnd>,
    /// What the user has typed since the first was caught, and when that was.
    waiting: VecDeque<Key>,
    since: Option<Instant>,
    /// Their own window, which is about to get the keyboard back. As long as nobody has it, keys
    /// would get lost. So they are caught until then.
    given: Option<Hwnd>,
    /// They may still hold one that went nowhere.
    dropped: Option<VIRTUAL_KEY>,
    /// When the last one came past.
    last: Option<Instant>,
}

#[derive(Default)]
struct Shared(Mutex<State>);

impl Shared {
    fn state(&self) -> MutexGuard<'_, State> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Whether this one is caught.
    fn takes(&self, key: Key) -> bool {
        let mut s = self.state();
        s.last = Some(Instant::now());
        if s.dropped == Some(key.vk) {
            s.dropped = s.dropped.filter(|_| key.down);
            return true;
        }
        if s.since.is_none() {
            // One that goes up was pressed before.
            let guarded = !s.windows.is_empty() && front().is_none_or(|w| s.windows.contains(&w));
            if !key.down || !guarded && s.given.is_none() {
                return false;
            }
        }
        let since = *s.since.get_or_insert_with(Instant::now);
        if since.elapsed() > FORGOTTEN {
            unsafe { PostThreadMessageW(GetCurrentThreadId(), GIVE_UP, 0, 0) };
        }
        s.waiting.push_back(key);
        true
    }

    /// Presses what waits for the window that has the keyboard now. What the user types in the
    /// meantime waits behind it.
    fn pass_on(&self) -> Result<()> {
        loop {
            let keys: Vec<Key> = {
                let mut s = self.state();
                s.given = None;
                if s.waiting.is_empty() {
                    s.since = None;
                    return Ok(());
                }
                s.waiting.drain(..).collect()
            };
            let press = |k: &Key| stroke(k.vk, k.scan, k.extended, k.down, THEIRS);
            let all: Vec<_> = keys.iter().map(press).collect();
            // The hook is asked about these, too, so nothing is locked by now.
            if let Err(e) = send(&all) {
                self.state().since = None;
                return Err(e);
            }
        }
    }
}

pub struct Guard {
    shared: Arc<Shared>,
    hook: Option<(u32, JoinHandle<()>)>,
}

impl Guard {
    pub fn new() -> Self {
        Self {
            shared: Arc::default(),
            hook: None,
        }
    }

    /// Guards these windows from now on, and no others.
    pub fn watch(&mut self, windows: &[Hwnd]) -> Result<()> {
        if !windows.is_empty() && self.hook.is_none() {
            let (ready, begun) = sync_channel(0);
            let shared = self.shared.clone();
            let thread = std::thread::Builder::new()
                .name("guard".into())
                .spawn(move || listen(shared, ready))?;
            let id = begun.recv().context("the guard has died")??;
            self.hook = Some((id, thread));
        }
        self.shared.state().windows = windows.to_vec();
        Ok(())
    }

    pub fn guards(&self, w: Hwnd) -> bool {
        self.shared.state().windows.contains(&w)
    }

    /// Whether the user types, and waits for us to let it through.
    pub fn holds(&self) -> bool {
        self.shared.state().since.is_some()
    }

    pub fn caught(&self) -> Caught {
        let s = self.shared.state();
        match s.waiting.iter().find(|k| k.down) {
            None => Caught::Nothing,
            Some(k) if k.vk == VK_ESCAPE => Caught::Esc,
            Some(_) => Caught::Something,
        }
    }

    /// The first key goes nowhere.
    pub fn forget(&self) -> Result<()> {
        let rest = {
            let mut s = self.shared.state();
            let Some(vk) = s.waiting.iter().find(|k| k.down).map(|k| k.vk) else {
                return Ok(());
            };
            let up = s.waiting.iter().position(|k| k.vk == vk && !k.down);
            if up.is_none() {
                s.dropped = Some(vk);
            }
            let mut i = 0;
            s.waiting.retain(|k| {
                i += 1;
                k.vk != vk || up.is_some_and(|up| i > up + 1)
            });
            s.waiting.iter().any(|k| k.down)
        };
        match rest {
            true => Ok(()),
            // At most they let go of some that they had pressed before.
            false => self.shared.pass_on(),
        }
    }

    /// This window gets the keyboard at any moment.
    pub fn about_to(&self, w: Hwnd) {
        let mut s = self.shared.state();
        s.given = Some(w).filter(|w| !s.windows.is_empty() && !s.windows.contains(w));
    }

    pub fn pass_on(&self) -> Result<()> {
        let (given, start) = (self.shared.state().given, Instant::now());
        while given.is_some_and(|w| !w.listens()) && start.elapsed() < COMES {
            sleep(Duration::from_millis(1));
        }
        self.shared.pass_on()
    }

    /// The hook costs every key a moment, so it does not stay for longer than it is needed. But it
    /// waits until nobody types, and does not come and go between their keys. Returns whether it
    /// is gone.
    pub fn rest(&mut self) -> bool {
        let idle = {
            let s = self.shared.state();
            let quiet = s.last.is_none_or(|t| t.elapsed() > QUIET);
            s.windows.is_empty() && s.since.is_none() && quiet
        };
        if idle {
            self.end();
        }
        self.hook.is_none()
    }

    fn end(&mut self) {
        if let Some((id, thread)) = self.hook.take() {
            unsafe { PostThreadMessageW(id, WM_QUIT, 0, 0) };
            let _ = thread.join();
        }
    }
}

impl Drop for Guard {
    fn drop(&mut self) {
        self.shared.state().windows.clear();
        let _ = self.shared.pass_on();
        self.end();
    }
}

thread_local! {
    static SHARED: RefCell<Option<Arc<Shared>>> = const { RefCell::new(None) };
}

fn listen(shared: Arc<Shared>, ready: SyncSender<Result<u32>>) {
    SHARED.set(Some(shared.clone()));
    let hook = unsafe {
        // Whatever else we are at, the user's keys come first.
        SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST);
        SetWindowsHookExW(WH_KEYBOARD_LL, Some(hear), GetModuleHandleW(null_mut()), 0)
    };
    if hook.is_null() {
        let e = std::io::Error::last_os_error();
        let _ = ready.send(Err(e).context("Windows does not let us guard windows"));
        return;
    }
    let mut m = MSG::default();
    unsafe {
        // There is a queue from now on.
        PeekMessageW(&mut m, null_mut(), 0, 0, PM_NOREMOVE);
        let _ = ready.send(Ok(GetCurrentThreadId()));
        while GetMessageW(&mut m, null_mut(), 0, 0) > 0 {
            if m.message == GIVE_UP {
                shared.state().windows.clear();
                // Nothing can be waited for here.
                if let Err(e) = shared.pass_on() {
                    tracing::warn!("giving the user's keys back: {e:#}");
                }
            }
        }
        UnhookWindowsHookEx(hook);
    }
}

/// Hears of every key. Whatever it returns 1 for never happened.
unsafe extern "system" fn hear(code: i32, what: WPARAM, about: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 {
        let k = unsafe { &*(about as *const KBDLLHOOKSTRUCT) };
        if k.dwExtraInfo != OURS && k.dwExtraInfo != THEIRS {
            let key = Key {
                vk: k.vkCode as VIRTUAL_KEY,
                scan: k.scanCode as u16,
                extended: k.flags & LLKHF_EXTENDED != 0,
                down: k.flags & LLKHF_UP == 0,
            };
            let taken = SHARED.with_borrow(|s| s.as_ref().is_some_and(|s| s.takes(key)));
            if taken {
                // One that some program writes is on no key.
                if key.vk != VK_PACKET {
                    heard(k.time, key.vk, key.down);
                }
                return 1;
            }
        }
    }
    unsafe { CallNextHookEx(null_mut(), code, what, about) }
}
