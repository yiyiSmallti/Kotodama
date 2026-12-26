//! Windows: input through `SendInput`, which takes a whole click in one piece.
//!
//! What we press bears a mark. So a hook can tell the user's keys from ours: the system asks it
//! about every one before any program gets to see it (see [`guard`]). What the user types for a
//! guarded window is taken from it there, and pressed once more when their own window has the
//! keyboard.

use std::mem::size_of;
use std::sync::atomic::Ordering::SeqCst;
use std::thread::sleep;
use std::time::{Duration, Instant};

use anyhow::{ensure, Context, Result};
use kotodama_proto::MouseButton;
use windows_sys::core::BOOL;
use windows_sys::Win32::Foundation::{HWND, LPARAM, POINT, RECT};
use windows_sys::Win32::Graphics::Dwm::*;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::*;
use windows_sys::Win32::UI::WindowsAndMessaging::*;

use super::set::Set;
use super::{minus, plus, shows, Act, Caught, Rect, Seat, Strokes, Way, SETTLE};
use crate::keep_off::{KeepOff, Windows};
use guard::Guard;
use keys::{is_chord, is_modifier, is_shift, named, scan, shifted, writes};
use probe::PLACED;

mod guard;
mod ime;
mod keys;
mod probe;

pub use probe::Probe;

const OURS: usize = super::OURS as usize;
const THEIRS: usize = super::THEIRS as usize;

/// A key that is held repeats itself after a while.
const REPEAT: Duration = Duration::from_millis(500);
const REPEATS: Duration = Duration::from_millis(33);
/// What looks like a menu and stays for longer is something else.
const STAYS: Duration = Duration::from_secs(6);

pub struct Desk {
    keep_off: KeepOff,
    guard: Guard,
    /// The window that had the keyboard when we last looked.
    front: Option<Hwnd>,
    /// What could be seen before the last click, and what came up after it.
    before: Vec<Hwnd>,
    came: Vec<Hwnd>,
    /// What is on the screen, and since when we know of it, if it was not there before us.
    known: Vec<(Hwnd, Option<Instant>)>,
    /// Those that we hold, with what was pressed for each, and when the last one is due once more.
    held: Vec<(Key, Key)>,
    due: Option<Instant>,
}

/// The number of a window that a program has opened.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Hwnd(isize);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Key {
    /// One of the keyboard. Some write what they should only together with Shift.
    Code {
        vk: VIRTUAL_KEY,
        shift: bool,
        writes: Option<u16>,
    },
    /// A character, which may be on none, or half of one.
    Char(u16),
}

impl Key {
    fn is(self, such: fn(VIRTUAL_KEY) -> bool) -> bool {
        matches!(self, Self::Code { vk, .. } if such(vk))
    }

    /// What it writes, if it is one of those that write something.
    fn character(self) -> Option<u16> {
        match self {
            Self::Code { writes, .. } => writes,
            Self::Char(_) => None,
        }
    }
}

/// One of those that have a name.
fn code(vk: VIRTUAL_KEY) -> Key {
    Key::Code {
        vk,
        shift: false,
        writes: None,
    }
}

pub fn see_every_pixel() {
    use windows_sys::Win32::UI::HiDpi::*;
    unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
}

impl Hwnd {
    /// The window that it is a part of.
    fn of(part: HWND) -> Option<Self> {
        let w = unsafe { GetAncestor(part, GA_ROOT) } as isize;
        (w != 0).then_some(Self(w))
    }

    fn raw(self) -> HWND {
        self.0 as HWND
    }

    /// Its thread and its program.
    fn thread(self) -> (u32, u32) {
        let mut program = 0;
        let thread = unsafe { GetWindowThreadProcessId(self.raw(), &mut program) };
        (thread, program)
    }

    /// What its thread is at.
    fn busy(self) -> Option<GUITHREADINFO> {
        let mut info = GUITHREADINFO {
            cbSize: size_of::<GUITHREADINFO>() as u32,
            ..GUITHREADINFO::default()
        };
        let ok = unsafe { GetGUIThreadInfo(self.thread().0, &mut info) } != 0;
        ok.then_some(info)
    }

    /// Whether what is typed gets there.
    fn listens(self) -> bool {
        front() == Some(self) && self.busy().is_none_or(|i| !i.hwndFocus.is_null())
    }

    fn class(self) -> String {
        let mut name = [0; 64];
        let n = unsafe { GetClassNameW(self.raw(), name.as_mut_ptr(), name.len() as i32) };
        String::from_utf16_lossy(&name[..n.max(0) as usize])
    }

    fn owner(self) -> Option<Self> {
        Self::of(unsafe { GetWindow(self.raw(), GW_OWNER) })
    }

    fn style(self) -> u32 {
        unsafe { GetWindowLongW(self.raw(), GWL_EXSTYLE) as u32 }
    }

    /// Whether this looks like a menu or a list of that window: it has no place of its own among
    /// the windows, and leaves the keyboard where it is.
    fn pops_up(self, from: Self) -> bool {
        let popup = unsafe { GetWindowLongW(self.raw(), GWL_STYLE) as u32 } & WS_POPUP != 0;
        let aside = self.style() & (WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW) != 0;
        let belongs = self.owner() == Some(from) || self.thread() == from.thread();
        popup && aside && belongs && self != from && self.class() != "tooltips_class32"
    }

    fn attribute<T: Default>(self, name: DWMWINDOWATTRIBUTE) -> Option<T> {
        let mut v = T::default();
        let (to, size) = ((&raw mut v).cast(), size_of::<T>() as u32);
        let r = unsafe { DwmGetWindowAttribute(self.raw(), name as u32, to, size) };
        (r == 0).then_some(v)
    }

    /// Whether it is on the desktop, and more than a picture that lies over it.
    fn shown(self) -> bool {
        let there = unsafe { IsWindowVisible(self.raw()) != 0 && IsIconic(self.raw()) == 0 };
        // Those of another desktop and of sleeping apps are still there.
        there
            && self.style() & WS_EX_TRANSPARENT == 0
            && self.attribute::<u32>(DWMWA_CLOAKED).unwrap_or(0) == 0
    }

    /// Where it is, without its shadow.
    fn rect(self) -> Option<Rect> {
        let mut r = RECT::default();
        match self.attribute(DWMWA_EXTENDED_FRAME_BOUNDS) {
            Some(whole) => r = whole,
            None if unsafe { GetWindowRect(self.raw(), &mut r) } == 0 => return None,
            None => {}
        }
        Some(Rect {
            x: r.left,
            y: r.top,
            w: r.right - r.left,
            h: r.bottom - r.top,
        })
    }
}

#[derive(Default)]
pub(crate) struct System;

fn owner(w: HWND) -> Result<u32> {
    ensure!(!w.is_null(), "no window");
    let (thread, pid) = Hwnd(w as isize).thread();
    ensure!(thread != 0 && pid != 0, "unknown window owner");
    Ok(pid)
}

impl Windows for System {
    fn at(&self, (x, y): Way) -> Result<Vec<u32>> {
        let p = POINT { x, y };
        let w = unsafe { WindowFromPoint(p) };
        let pid = owner(w)?;
        if pid != std::process::id() {
            return Ok(vec![pid]);
        }
        // Look through our own layered overlay, even on another UI thread.
        let skip = CWP_SKIPINVISIBLE | CWP_SKIPDISABLED | CWP_SKIPTRANSPARENT;
        let below = unsafe { ChildWindowFromPointEx(GetDesktopWindow(), p, skip) };
        let pid = owner(below)?;
        ensure!(pid != std::process::id(), "overlay in the way");
        Ok(vec![pid])
    }

    fn focused(&self) -> Result<Vec<u32>> {
        let mut info = GUITHREADINFO {
            cbSize: size_of::<GUITHREADINFO>() as u32,
            ..GUITHREADINFO::default()
        };
        ensure!(
            unsafe { GetGUIThreadInfo(0, &mut info) } != 0,
            "no foreground thread"
        );
        let mut owners = vec![owner(info.hwndFocus)?];
        if !info.hwndMenuOwner.is_null() {
            owners.push(owner(info.hwndMenuOwner)?);
        }
        Ok(owners)
    }
}

/// The window that has the keyboard.
fn front() -> Option<Hwnd> {
    Hwnd::of(unsafe { GetForegroundWindow() })
}

/// What can be seen, from the front to the back.
fn shown() -> Vec<Hwnd> {
    unsafe extern "system" fn add(w: HWND, all: LPARAM) -> BOOL {
        let all = unsafe { &mut *(all as *mut Vec<Hwnd>) };
        all.push(Hwnd(w as isize));
        1
    }
    let mut all: Vec<Hwnd> = Vec::new();
    unsafe { EnumWindows(Some(add), &raw mut all as LPARAM) };
    all.retain(|w| w.shown());
    all
}

fn is_down(vk: VIRTUAL_KEY) -> bool {
    unsafe { GetAsyncKeyState(vk.into()) < 0 }
}

/// Does all of this in one piece.
fn send(all: &[INPUT]) -> Result<()> {
    if all.is_empty() {
        return Ok(());
    }
    let n = unsafe { SendInput(all.len() as u32, all.as_ptr(), size_of::<INPUT>() as i32) };
    ensure!(
        n as usize == all.len(),
        "Windows does not let us press anything here: {}",
        std::io::Error::last_os_error()
    );
    Ok(())
}

fn mouse(flags: MOUSE_EVENT_FLAGS, data: i32, (dx, dy): Way) -> INPUT {
    let mi = MOUSEINPUT {
        dx,
        dy,
        mouseData: data as u32,
        dwFlags: flags,
        time: 0,
        dwExtraInfo: OURS,
    };
    INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 { mi },
    }
}

fn stroke(vk: VIRTUAL_KEY, scan: u16, extended: bool, down: bool, who: usize) -> INPUT {
    let mut flags = 0;
    if !down {
        flags |= KEYEVENTF_KEYUP;
    }
    if extended {
        flags |= KEYEVENTF_EXTENDEDKEY;
    }
    // That one stands for a character.
    let vk = if vk == VK_PACKET { 0 } else { vk };
    if vk == 0 {
        flags |= KEYEVENTF_UNICODE;
    }
    let ki = KEYBDINPUT {
        wVk: vk,
        wScan: scan,
        dwFlags: flags,
        time: 0,
        dwExtraInfo: who,
    };
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 { ki },
    }
}

fn press(vk: VIRTUAL_KEY, down: bool) -> INPUT {
    let (scan, extended) = scan(vk);
    stroke(vk, scan, extended, down, OURS)
}

/// The cursor goes there. How far it goes would depend on how fast the user likes it, so it is
/// told the place, in parts of the whole desktop.
fn go((x, y): Way) -> INPUT {
    let size = |n| unsafe { GetSystemMetrics(n) };
    let part = |at: i32, from: i32, size: i32| {
        let size = i64::from(size.max(1));
        let n = i64::from(at - from).clamp(0, size - 1);
        // The system rounds down.
        ((n * 0x10000 + size - 1) / size) as i32
    };
    let to = (
        part(x, size(SM_XVIRTUALSCREEN), size(SM_CXVIRTUALSCREEN)),
        part(y, size(SM_YVIRTUALSCREEN), size(SM_CYVIRTUALSCREEN)),
    );
    let flags = MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK;
    mouse(flags, 0, to)
}

pub(crate) fn move_to(at: Way) -> Result<()> {
    send(&[go(at)])
}

fn button(b: MouseButton, down: bool) -> INPUT {
    // The system takes this for the button itself, and lefties have the two the other way round.
    let swapped = unsafe { GetSystemMetrics(SM_SWAPBUTTON) != 0 };
    let flags = match (b, swapped) {
        (MouseButton::Middle, _) => [MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP],
        (MouseButton::Left, false) | (MouseButton::Right, true) => {
            [MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP]
        }
        _ => [MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP],
    };
    mouse(flags[usize::from(!down)], 0, (0, 0))
}

impl Desk {
    pub fn open() -> Result<Self> {
        Ok(Self {
            keep_off: KeepOff::default(),
            guard: Guard::new(),
            front: None,
            before: Vec::new(),
            came: Vec::new(),
            known: shown().into_iter().map(|w| (w, None)).collect(),
            held: Vec::new(),
            due: None,
        })
    }

    /// The window that is about to be clicked gets the keyboard, and with it our modifiers.
    fn go_ahead(&mut self, what: &[Act]) -> Result<()> {
        let to = what.iter().find_map(|a| match a {
            Act::Go(to) => Some(*to),
            _ => None,
        });
        if !what.iter().any(|a| matches!(a, Act::Down(_))) {
            return Ok(());
        }
        let Some(w) = to.map_or(Ok(None), |to| self.under(to))? else {
            return Ok(());
        };
        if self.keep_off.enabled() {
            self.keep_off.owner(owner(w.raw())?)?;
        }
        if front() != Some(w) {
            self.activate(w, false)?;
            let start = Instant::now();
            while front() != Some(w) && start.elapsed() < SETTLE {
                sleep(Duration::from_millis(2));
            }
        }
        Ok(())
    }
}

impl Seat for Desk {
    type Window = Hwnd;
    type Key = Key;

    fn protect(&mut self, keep_off: KeepOff) {
        self.keep_off = keep_off;
    }

    fn cursor(&mut self) -> Result<Way> {
        let mut at = POINT::default();
        let ok = unsafe { GetCursorPos(&mut at) } != 0;
        ensure!(ok, "there is no cursor; is the screen locked?");
        Ok((at.x, at.y))
    }

    fn holding(&mut self) -> Result<bool> {
        Ok([VK_LBUTTON, VK_RBUTTON, VK_MBUTTON]
            .into_iter()
            .any(is_down))
    }

    fn bent(&mut self) -> Result<bool> {
        let all = [VK_SHIFT, VK_CONTROL, VK_MENU, VK_LWIN, VK_RWIN];
        Ok(all.into_iter().any(is_down))
    }

    fn act(&mut self, what: &[Act], with: &[Key]) -> Result<Way> {
        if !with.is_empty() {
            self.go_ahead(what)?;
        }
        if what.iter().any(|a| matches!(a, Act::Down(_))) {
            self.before = shown();
            self.came.clear();
        }
        let mut with = with;
        if !with.is_empty() {
            if let Err(e) = self.keep_off.keyboard() {
                if !matches!(what, [Act::Go(_), Act::Up(_)]) {
                    return Err(e);
                }
                with = &[];
            }
        }
        let keys = |down| {
            with.iter().filter_map(move |k| match k {
                Key::Code { vk, .. } => Some(press(*vk, down)),
                Key::Char(_) => None,
            })
        };
        let mut all: Vec<INPUT> = keys(true).collect();
        PLACED.store(false, SeqCst);
        let (mut at, mut way) = (self.cursor()?, (0, 0));
        for a in what {
            match *a {
                Act::Go(to) => {
                    way = plus(way, minus(to, at));
                    at = to;
                    all.push(go(at));
                }
                Act::Back(so_far) => {
                    at = minus(at, plus(so_far, way));
                    way = (0, 0);
                    all.push(go(at));
                }
                Act::Down(b) => all.push(button(b, true)),
                Act::Up(b) => all.push(button(b, false)),
                Act::Wheel(dx, dy) => {
                    // Up is where the finger goes, not the page.
                    for (n, flag) in [(-dy, MOUSEEVENTF_WHEEL), (dx, MOUSEEVENTF_HWHEEL)] {
                        for _ in 0..n.unsigned_abs() {
                            all.push(mouse(flag, n.signum() * WHEEL_DELTA as i32, (0, 0)));
                        }
                    }
                }
            }
        }
        all.extend(keys(false));
        super::check_mouse(what, &self.keep_off)?;
        send(&all)?;
        Ok(way)
    }

    fn placed(&mut self) -> Result<bool> {
        Ok(PLACED.load(SeqCst))
    }

    fn menu(&mut self) -> Result<bool> {
        // A dialog would have the keyboard itself.
        let front = front();
        let mut new = shown();
        new.retain(|w| Some(*w) != front && !self.before.contains(w));
        self.came.extend(&new);
        Ok(!new.is_empty())
    }

    fn chooses(&mut self, word: bool) -> Result<bool> {
        let (all, Some(front)) = (shown(), front()) else {
            return Ok(false);
        };
        // Not all input methods show what they offer in a window that we know.
        if all.iter().any(|w| ime::offers(*w)) || word && ime::is_on() {
            return Ok(true);
        }
        // What the model has opened is its own.
        if self.guard.guards(front) || self.came.iter().any(|w| all.contains(w)) {
            return Ok(false);
        }
        let menu = GUI_INMENUMODE | GUI_POPUPMENUMODE | GUI_SYSTEMMENUMODE;
        if front.busy().is_some_and(|i| i.flags & menu != 0) {
            return Ok(true);
        }
        // Many programs draw their own, and do not tell the system what it is.
        self.known.retain(|k| all.contains(&k.0));
        for w in &all {
            if !self.known.iter().any(|k| k.0 == *w) {
                self.known.push((*w, Some(Instant::now())));
            }
        }
        let new = self
            .known
            .iter()
            .filter(|k| k.1.is_some_and(|t| t.elapsed() < STAYS));
        Ok(new.into_iter().any(|k| k.0.pops_up(front)))
    }

    fn find(&mut self, key: &str) -> Result<Key> {
        if let Some(vk) = named(key) {
            return Ok(code(vk));
        }
        let mut all = key.chars();
        let (Some(c), None) = (all.next(), all.next()) else {
            anyhow::bail!("no key for {key:?}");
        };
        let unit = u16::try_from(u32::from(c)).ok();
        match writes(c) {
            Some((vk, shift)) => Ok(Key::Code {
                vk,
                shift,
                writes: unit,
            }),
            None => {
                let unit = unit.with_context(|| format!("no key for {key:?}"))?;
                Ok(Key::Char(unit))
            }
        }
    }

    fn spell(&mut self, text: &str, most: usize) -> Result<Vec<Strokes<Key>>> {
        let tap = |k: Key| [(k, true), (k, false)];
        let one = |c: char| match c {
            '\n' => tap(code(VK_RETURN)).to_vec(),
            '\t' => tap(code(VK_TAB)).to_vec(),
            c if c.is_control() => Vec::new(),
            c => {
                let mut units = [0; 2];
                let units = c.encode_utf16(&mut units);
                units.iter().flat_map(|u| tap(Key::Char(*u))).collect()
            }
        };
        Ok(text.chars().take(most).map(one).collect())
    }

    fn strike(&mut self, keys: &[(Key, bool)], first: bool) -> Result<bool> {
        let taps = keys.iter().any(|k| k.1);
        if taps && (self.guard.holds() && !first || front() != self.front) {
            return Ok(false);
        }
        let held = self.held.iter().map(|k| k.0);
        let all: Vec<Key> = keys.iter().map(|k| k.0).chain(held).collect();
        let with = |such| all.iter().any(|k| k.is(such));
        let (shift, chord) = (with(is_shift), with(is_chord));
        // Caps Lock turns letters round.
        let caps = !shift && !chord && unsafe { GetKeyState(VK_CAPITAL.into()) } & 1 != 0;
        // An input method makes words of keys, but not of characters.
        let writes = keys.iter().any(|k| k.1 && k.0.character().is_some());
        let words = writes && !chord && ime::is_on();
        if taps {
            self.keep_off.keyboard()?;
        }
        let mut out = Vec::new();
        for &(key, down) in keys {
            let mut now = key;
            let held = self.held.iter().position(|k| k.0 == key);
            match (key, held) {
                (_, Some(i)) if !down => now = self.held.remove(i).1,
                (Key::Code { vk, .. }, _) if words => {
                    let c = if shift { shifted(vk) } else { key.character() };
                    now = c.map_or(key, Key::Char);
                }
                _ => {}
            }
            if down {
                self.held.push((key, now));
            }
            match now {
                Key::Char(unit) => out.push(stroke(0, unit, false, down, OURS)),
                // It is in the characters already, and alone it may mean something else.
                _ if words && now.is(is_shift) => {}
                Key::Code { vk, shift, .. } => {
                    let letter = (VK_A..=VK_Z).contains(&vk);
                    let mut both = vec![press(vk, down)];
                    if shift != (caps && letter) {
                        // Shift goes first and is let go last.
                        both.insert(usize::from(!down), press(VK_SHIFT, down));
                    }
                    out.extend(both);
                }
            }
        }
        send(&out)?;
        let last = self.held.last().filter(|k| !k.0.is(is_modifier));
        self.due = last.map(|_| Instant::now() + REPEAT);
        Ok(true)
    }

    fn repeat(&mut self) -> Result<()> {
        let due = self.due.is_some_and(|t| t <= Instant::now());
        if let (true, Some((_, key))) = (due, self.held.last()) {
            self.keep_off.keyboard()?;
            send(&[match *key {
                Key::Char(unit) => stroke(0, unit, false, true, OURS),
                Key::Code { vk, .. } => press(vk, true),
            }])?;
            self.due = Some(Instant::now() + REPEATS);
        }
        Ok(())
    }

    fn pressed(&mut self) -> Result<Set> {
        // The first few are the buttons of the mouse.
        Ok((VK_BACK..=VK_OEM_102).filter(|k| is_down(*k)).collect())
    }

    fn focus(&mut self) -> Result<Option<Hwnd>> {
        self.front = front();
        Ok(self.front)
    }

    fn activate(&mut self, w: Hwnd, raise: bool) -> Result<()> {
        self.guard.about_to(w);
        // Only a program that was the last to move or press anything may do this. No movement at
        // all is enough.
        send(&[mouse(0, 0, (0, 0))])?;
        unsafe {
            if raise && IsIconic(w.raw()) != 0 {
                ShowWindowAsync(w.raw(), SW_RESTORE);
            }
            SetForegroundWindow(w.raw());
        }
        Ok(())
    }

    fn under(&mut self, (x, y): Way) -> Result<Option<Hwnd>> {
        let w = Hwnd::of(unsafe { WindowFromPoint(POINT { x, y }) });
        Ok(w.filter(|w| w.style() & WS_EX_NOACTIVATE == 0))
    }

    fn visible(&mut self, w: Hwnd) -> Result<bool> {
        let all = shown();
        let Some(i) = all.iter().position(|x| *x == w) else {
            return Ok(false);
        };
        let above: Vec<Rect> = all[..i].iter().filter_map(|x| x.rect()).collect();
        Ok(w.rect().is_some_and(|r| shows(r, &above)))
    }

    fn akin(&mut self, a: Hwnd, b: Hwnd) -> Result<bool> {
        // Its dialogs may be another one's. They say where they belong.
        let mut all = [Some(b), b.owner()].into_iter().flatten();
        Ok(all.any(|w| w.thread().1 == a.thread().1))
    }

    fn guard(&mut self, windows: &[Hwnd]) -> Result<bool> {
        self.guard.watch(windows).map(|()| true)
    }

    fn caught(&mut self) -> Result<Caught> {
        Ok(self.guard.caught())
    }

    fn forget(&mut self) -> Result<()> {
        self.guard.forget()
    }

    fn pass_on(&mut self) -> Result<()> {
        self.guard.pass_on()
    }

    fn tidy(&mut self) -> Result<bool> {
        Ok(self.guard.rest())
    }
}
