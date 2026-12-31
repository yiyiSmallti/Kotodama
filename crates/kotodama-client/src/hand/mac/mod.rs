//! macOS: input through Quartz events.
//!
//! Every event of the mouse says where it happens, so a click of ours gets where it should,
//! whatever the user does in between. A window that is not in use takes the first click for a wish
//! to be used, and nothing else. So the clicked window gets the keyboard first.
//!
//! What we press bears a mark. So a tap can tell the user's keys from ours: the system asks it
//! about every one before any program gets to see it (see [`guard`]). What the user types for a
//! guarded window is taken from it there, and pressed once more when their own window has the
//! keyboard.

use std::thread::sleep;
use std::time::{Duration, Instant};

use anyhow::{ensure, Context, Result};
use kotodama_proto::{MacApp, MouseButton};
use objc2_core_foundation::{
    CFArray, CFDictionary, CFNumber, CFRetained, CFString, CFType, CGPoint, CGRect,
};
use objc2_core_graphics::{CGEventFlags as Flags, *};
use tracing::debug;

use super::set::Set;
use super::{minus, off, plus, shows, Act, Caught, Rect, Seat, Strokes, Way, SETTLE};
use crate::executor::{interrupted, Refused};
use crate::input::ActionTiming;
use crate::keep_off::{KeepOff, Windows};
use crate::takeover::InputTarget;
use guard::Guard;
use keys::{kind, layout, modifier, named, shifted, IDLE, RETURN, TAB};

pub(crate) mod document;
mod guard;
mod keys;
mod launch;
mod probe;
mod sys;
mod tap;
mod target;

pub use keys::learn;
pub(crate) use launch::launch_app;
pub use probe::Probe;
pub(crate) use sys::focus_role;

const OURS: i64 = super::OURS as i64;
const THEIRS: i64 = super::THEIRS as i64;

const FORBIDDEN: &str = "macOS does not let Kotodama use the mouse and the keyboard; allow it in \
    System Settings > Privacy & Security > Accessibility, and start it again";

/// How long the system takes at most to move the cursor.
const MOVES: Duration = Duration::from_millis(50);
/// Two clicks within this time at one place are a double click.
const DOUBLE: Duration = Duration::from_millis(500);
/// A key that is held repeats itself after a while.
const REPEAT: Duration = Duration::from_millis(500);
const REPEATS: Duration = Duration::from_millis(33);
/// All that changes what a key does.
const ALL: Flags = Flags(
    Flags::MaskShift.0 | Flags::MaskControl.0 | Flags::MaskAlternate.0 | Flags::MaskCommand.0,
);
/// A notch of the wheel is worth so many lines elsewhere.
const LINES: i32 = 3;

/// The levels that windows lie at: dialogs that keep the rest of their program waiting, the first
/// that belongs to the system, the menu bar and what is in it, open menus.
const DIALOG: i32 = 8;
const SYSTEM: i32 = 20;
const MENU_BAR: [i32; 2] = [24, 25];
const MENU: i32 = 101;

/// A window that a program has opened, or a program that has none.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Win {
    pid: i32,
    id: u32,
}

/// One that can be seen.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Seen {
    win: Win,
    level: i32,
    rect: Rect,
}

#[derive(Clone, Copy, PartialEq)]
pub struct Key {
    code: u16,
    /// What has to be held to write what it should,
    with: Flags,
    /// and what that is. An input method makes words of keys, but not of those that say it.
    text: Option<char>,
}

struct Source(CFRetained<CGEventSource>);

// SAFETY: it belongs to no thread, and only the desk has it.
unsafe impl Send for Source {}

// Activation may reorder controls inside the very same window between
// capture ticks. Refuse before moving the pointer. The stale receipt also
// requires a capture that started after this action finished.
fn check_press(timing: &ActionTiming, activated: bool, user_down: bool) -> Result<()> {
    timing.check_user()?;
    if user_down {
        if timing.sharing.is_some() {
            // Activation itself might have changed the layout.
            return Err(Refused::stale("user pressed during window activation").into());
        }
        return Err(interrupted("user took the mouse during activation"));
    }
    ensure!(!timing.cancelled(), "cancelled");
    if let (true, Some((hint, _))) = (activated, &timing.strict_frame) {
        hint.invalidate_strict();
        return Err(Refused::stale("window activated before strict click").into());
    }
    timing.check_strict_frame()?;
    Ok(())
}

// The cursor move and event construction can outlive the last frame check.
// Once a button is down its release and the return trip must always run.
fn post_mouse(timing: &ActionTiming, what: CGEventType, post: impl FnOnce()) -> Result<()> {
    if matches!(
        what,
        CGEventType::LeftMouseDown | CGEventType::RightMouseDown | CGEventType::OtherMouseDown
    ) {
        ensure!(!timing.cancelled(), "cancelled");
        timing.check_user()?;
        timing.check_strict_frame()?;
        post();
        timing.sent_input();
        return Ok(());
    }
    post();
    Ok(())
}

pub struct Desk {
    keep_off: KeepOff,
    timing: ActionTiming,
    source: Source,
    guard: Guard,
    /// Last observation and the original target across yields in one action.
    front: Option<Win>,
    target: Option<Win>,
    plan: target::Plan,
    frames: target::History,
    /// Focus borrowed for a press that might still be refused.
    activation: Option<Win>,
    looked: Instant,
    /// The menus that were open before the last click, and those that came up after it.
    before: Vec<u32>,
    came: Vec<u32>,
    /// The last click, and how many it was in a row.
    last: Option<(Instant, MouseButton, Way, i64)>,
    /// What we hold: a button, modifiers, and keys, and when the last of these is due once more.
    button: Option<MouseButton>,
    flags: Flags,
    held: Vec<Key>,
    due: Option<Instant>,
}

/// Where the cursor is. It has no place while somebody else uses the computer.
fn cursor() -> Option<Way> {
    let e = CGEvent::new(None)?;
    let at = CGEvent::location(Some(&e));
    Some((at.x.round() as i32, at.y.round() as i32))
}

/// Whether a key is down, whoever holds it. What the guard has caught is so only for the devices.
fn is_down(key: u16) -> bool {
    [
        CGEventSourceStateID::HIDSystemState,
        CGEventSourceStateID::CombinedSessionState,
    ]
    .into_iter()
    .any(|s| CGEventSource::key_state(s, key))
}

/// Whether a button of the mouse is.
fn button_down() -> bool {
    [
        CGMouseButton::Left,
        CGMouseButton::Right,
        CGMouseButton::Center,
    ]
    .into_iter()
    .any(|b| CGEventSource::button_state(CGEventSourceStateID::CombinedSessionState, b))
}

type Entry = CFDictionary<CFString, CFType>;

fn entries(which: CGWindowListOption) -> Option<CFRetained<CFArray<Entry>>> {
    let all = CGWindowListCopyWindowInfo(which, kCGNullWindowID)?;
    Some(unsafe { CFRetained::cast_unchecked(all) })
}

fn entry(w: CFRetained<Entry>) -> Option<(Seen, f64)> {
    let number = |name: &CFString| w.get(name)?.downcast::<CFNumber>().ok()?.as_f64();
    let (pid, id, level, alpha, bounds) = unsafe {
        (
            number(kCGWindowOwnerPID)? as i32,
            number(kCGWindowNumber)? as u32,
            number(kCGWindowLayer)? as i32,
            number(kCGWindowAlpha)?,
            w.get(kCGWindowBounds)?.downcast::<CFDictionary>().ok()?,
        )
    };
    let mut r = CGRect::default();
    let known = unsafe { CGRectMakeWithDictionaryRepresentation(Some(&bounds), &mut r) };
    known.then_some((
        Seen {
            win: Win { pid, id },
            level,
            rect: Rect {
                x: r.origin.x as i32,
                y: r.origin.y as i32,
                w: r.size.width as i32,
                h: r.size.height as i32,
            },
        },
        alpha,
    ))
}

/// What can be seen, from the front to the back. Our own windows are only pictures.
fn shown() -> Vec<Seen> {
    let which = CGWindowListOption::OptionOnScreenOnly | CGWindowListOption::ExcludeDesktopElements;
    let Some(all) = entries(which) else {
        return Vec::new();
    };
    let me = std::process::id() as i32;
    all.iter()
        .filter_map(entry)
        .filter_map(|(w, alpha)| (alpha > 0.0 && w.win.pid != me).then_some(w))
        .collect()
}

#[derive(Default)]
pub(crate) struct System;

/// Everybody from the front to the first ordinary window. Those above it may let the mouse through,
/// and nothing here says so: the Dock always covers the whole screen, and some programs draw on it.
fn targets(all: impl Iterator<Item = Option<(Seen, f64)>>, (x, y): Way) -> Result<Vec<u32>> {
    let me = std::process::id() as i32;
    let mut pids = Vec::new();
    for item in all {
        let (w, alpha) = item.context("incomplete window information")?;
        let r = w.rect;
        if w.win.pid != me
            && alpha > 0.0
            && (r.x..r.x + r.w).contains(&x)
            && (r.y..r.y + r.h).contains(&y)
        {
            pids.push(w.win.pid.try_into()?);
            if w.level == 0 {
                break;
            }
        }
    }
    Ok(pids)
}

impl Windows for System {
    fn at(&self, at: Way) -> Result<Vec<u32>> {
        let all = entries(CGWindowListOption::OptionOnScreenOnly).context("no window list")?;
        targets(all.iter().map(entry), at)
    }

    fn focused(&self) -> Result<Vec<u32>> {
        let (app, element) = sys::keyboard().context("no focused application")?;
        let mut pids = vec![app];
        match element {
            Some(pid) => pids.push(pid),
            // Many programs do not tell. Then a panel may have the keyboard, and those float.
            None => pids.extend(
                shown()
                    .iter()
                    .filter(|w| w.level > 0 && !MENU_BAR.contains(&w.level))
                    .map(|w| w.win.pid as u32),
            ),
        }
        Ok(pids)
    }
}

/// The window that has the keyboard.
fn front() -> Option<Win> {
    front_in(sys::front()?, shown())
}

fn front_in(pid: i32, mut own: Vec<Seen>) -> Option<Win> {
    own.retain(|w| w.win.pid == pid && (0..=DIALOG).contains(&w.level));
    let dialog = own.iter().find(|w| w.level == DIALOG);
    let mut plain = own.iter().filter(|w| w.level == 0);
    let id = match (dialog, plain.next(), plain.next()) {
        (Some(w), ..) | (None, Some(w), None) => w.win.id,
        // Only the program knows.
        (None, Some(first), Some(_)) => {
            let told = sys::focused(pid).filter(|id| own.iter().any(|w| w.win.id == *id));
            told.unwrap_or(first.win.id)
        }
        (None, None, _) => own.first().map_or(0, |w| w.win.id),
    };
    Some(Win { pid, id })
}

fn menus() -> Vec<u32> {
    let open = shown().into_iter().filter(|w| w.level == MENU);
    open.map(|w| w.win.id).collect()
}

impl Desk {
    pub fn open() -> Result<Self> {
        ensure!(sys::trusted(), FORBIDDEN);
        sys::be_impatient();
        debug!(
            letters = layout().len(),
            discreet = sys::discreet(),
            "the keyboard is known"
        );
        // What the user holds does not count for what we press,
        let source = CGEventSource::new(CGEventSourceStateID::Private);
        let source = source.context("macOS does not make events for us")?;
        CGEventSource::set_user_data(Some(&source), OURS);
        // and does not have to wait for it either.
        CGEventSource::set_local_events_suppression_interval(Some(&source), 0.0);
        for state in [0, 1].map(CGEventSuppressionState) {
            let all = CGEventFilterMask::all();
            CGEventSource::set_local_events_filter_during_suppression_state(
                Some(&source),
                all,
                state,
            );
        }
        Ok(Self {
            keep_off: KeepOff::default(),
            timing: ActionTiming::default(),
            source: Source(source),
            guard: Guard::new(),
            front: None,
            target: None,
            plan: target::Plan::default(),
            frames: target::History::default(),
            activation: None,
            looked: Instant::now(),
            before: Vec::new(),
            came: Vec::new(),
            last: None,
            button: None,
            flags: Flags::empty(),
            held: Vec::new(),
            due: None,
        })
    }

    fn mouse(
        &self,
        what: CGEventType,
        b: MouseButton,
        at: Way,
        with: Flags,
        clicks: Option<i64>,
    ) -> Result<()> {
        let b = match b {
            MouseButton::Left => CGMouseButton::Left,
            MouseButton::Right => CGMouseButton::Right,
            MouseButton::Middle => CGMouseButton::Center,
        };
        let e = CGEvent::new_mouse_event(Some(&self.source.0), what, place(at), b);
        let e = e.context("no event")?;
        CGEvent::set_flags(Some(&e), with);
        let presses = !matches!(what, CGEventType::MouseMoved);
        if let Some(n) = clicks.filter(|_| presses) {
            // Programs count clicks by what the event says.
            let field = CGEventField::MouseEventClickState;
            CGEvent::set_integer_value_field(Some(&e), field, n);
        }
        post_mouse(&self.timing, what, || {
            CGEvent::post(CGEventTapLocation::SessionEventTap, Some(&e));
        })
    }

    fn go(&self, at: Way, with: Flags) -> Result<()> {
        let what = match self.button {
            None => CGEventType::MouseMoved,
            Some(MouseButton::Left) => CGEventType::LeftMouseDragged,
            Some(MouseButton::Right) => CGEventType::RightMouseDragged,
            Some(MouseButton::Middle) => CGEventType::OtherMouseDragged,
        };
        self.mouse(
            what,
            self.button.unwrap_or(MouseButton::Left),
            at,
            with,
            self.last.map(|l| l.3),
        )
    }

    fn click(&mut self, b: MouseButton, down: bool, at: Way, with: Flags) -> Result<()> {
        let what = match (b, down) {
            (MouseButton::Left, true) => CGEventType::LeftMouseDown,
            (MouseButton::Left, false) => CGEventType::LeftMouseUp,
            (MouseButton::Right, true) => CGEventType::RightMouseDown,
            (MouseButton::Right, false) => CGEventType::RightMouseUp,
            (MouseButton::Middle, true) => CGEventType::OtherMouseDown,
            (MouseButton::Middle, false) => CGEventType::OtherMouseUp,
        };
        let last = if down {
            let again = self.last.filter(|(t, button, place, _)| {
                t.elapsed() < DOUBLE && *button == b && !off(*place, at)
            });
            Some((Instant::now(), b, at, again.map_or(1, |l| l.3 + 1)))
        } else {
            self.last
        };
        self.mouse(what, b, at, with, last.map(|l| l.3))?;
        // A refused press must not start a drag or count toward a double click.
        self.last = last;
        self.button = down.then_some(b);
        Ok(())
    }

    fn wheel(&self, dx: i32, dy: i32, at: Way, with: Flags) -> Result<()> {
        for i in 0..dx.unsigned_abs().max(dy.unsigned_abs()) as i32 {
            let step = |n: i32| if i < n.abs() { n.signum() * LINES } else { 0 };
            // Up is where the finger goes, not the page, and left as well.
            let (y, x) = (-step(dy), -step(dx));
            let unit = CGScrollEventUnit::Line;
            let e = CGEvent::new_scroll_wheel_event2(Some(&self.source.0), unit, 2, y, x, 0);
            let e = e.context("no event")?;
            CGEvent::set_location(Some(&e), place(at));
            CGEvent::set_flags(Some(&e), with);
            ensure!(!self.timing.cancelled(), "cancelled");
            self.timing.check_user()?;
            CGEvent::post(CGEventTapLocation::SessionEventTap, Some(&e));
            self.timing.sent_input();
        }
        Ok(())
    }

    /// The window that is about to be clicked gets the keyboard.
    fn go_ahead(&mut self, to: Way) -> Result<()> {
        let Some(w) = self.check_pointer(to)? else {
            return Ok(());
        };
        self.keep_off.owner(w.pid as u32)?;
        if self.focus()? != Some(w) {
            ensure!(!self.timing.cancelled(), "cancelled");
            self.check_user()?;
            self.activate(w, false)?;
            self.activation = Some(w);
            let start = Instant::now();
            while self.focus()? != Some(w) && start.elapsed() < SETTLE {
                ensure!(!self.timing.cancelled(), "cancelled");
                self.check_user()?;
                sleep(Duration::from_millis(2));
            }
            if self.check_pointer(to)? != Some(w) {
                return Err(interrupted("click target changed during activation"));
            }
            // Ordinary windows can consume a first click just to activate.
            // Floating palettes, menus and the Dock need not take focus.
            if self.front != Some(w) && shown().iter().any(|s| s.win == w && s.level == 0) {
                return Err(interrupted("click target did not take focus"));
            }
        }
        Ok(())
    }

    fn check_pointer(&self, to: Way) -> Result<Option<Win>> {
        let hit = target::at(&shown(), to);
        self.plan.verify(to, hit)?;
        Ok(hit.filter(|s| s.level < SYSTEM).map(|s| s.win))
    }

    fn check_user(&self) -> Result<()> {
        if self.guard.caught() == Caught::Something {
            self.timing.guarded_key()?;
        }
        self.timing.check_user()?;
        Ok(())
    }

    fn check_key_target(&mut self) -> Result<()> {
        self.check_user()?;
        check_focus(self.target, self.focus()?)?;
        ensure!(!self.timing.cancelled(), "cancelled");
        self.check_user()?;
        Ok(())
    }

    fn press(&mut self, k: Key, down: bool, again: bool) -> Result<()> {
        let e = CGEvent::new_keyboard_event(Some(&self.source.0), k.code, down);
        let e = e.context("no event")?;
        // What the last event says is held, the system takes for held until the next one comes. So
        // whatever was only for this key is over when it goes up.
        let mut only = Flags::empty();
        let mut flags = self.flags;
        if let Some((flag, side)) = modifier(k.code) {
            let side = Flags::from_bits_retain(side);
            flags.set(flag | side, down);
            CGEvent::set_type(Some(&e), CGEventType::FlagsChanged);
        } else if down {
            only = k.with | kind(k.code);
        }
        CGEvent::set_flags(Some(&e), flags | only);
        let text = match flags.0 & ALL.0 {
            0 => k.text,
            only if only == Flags::MaskShift.0 => k.text.and_then(|_| shifted(k.code)),
            // Shortcuts write nothing.
            _ => None,
        };
        if let Some(c) = text {
            let mut units = [0; 2];
            let units = c.encode_utf16(&mut units);
            let n = units.len() as _;
            unsafe { CGEvent::keyboard_set_unicode_string(Some(&e), n, units.as_ptr()) };
        }
        if again {
            let field = CGEventField::KeyboardEventAutorepeat;
            CGEvent::set_integer_value_field(Some(&e), field, 1);
        }
        if down {
            ensure!(!self.timing.cancelled(), "cancelled");
            self.check_user()?;
        }
        self.guard.post(&e);
        self.flags = flags;
        Ok(())
    }
}

fn place((x, y): Way) -> CGPoint {
    CGPoint::new(x.into(), y.into())
}

fn check_focus(target: Option<Win>, now: Option<Win>) -> Result<()> {
    if target.is_none() || now != target {
        return Err(interrupted("keyboard focus changed during input"));
    }
    Ok(())
}

fn check_button(held: Option<MouseButton>, what: &[Act]) -> Result<()> {
    // A late mouse_up after we have yielded must never release a physical
    // button or move the user's cursor to the old point.
    if let [Act::Go(_), Act::Up(b)] = what {
        if held != Some(*b) {
            return Err(interrupted("no matching virtual button press"));
        }
    }
    if held.is_some() && what.iter().any(|a| matches!(a, Act::Down(_))) {
        return Err(interrupted("already holding a virtual button"));
    }
    Ok(())
}

impl Seat for Desk {
    type Window = Win;
    type Key = Key;

    fn watch_frames(&self, hint: &crate::executor::FrameHint) {
        let frames = self.frames.clone();
        let _ = hint
            .observe_windows
            .set(Box::new(move |seq| frames.record(seq, shown())));
    }

    fn input_target(
        &mut self,
        points: &[Way],
        ours: Option<Win>,
        borrowed_from: Option<Win>,
        frame: Option<u32>,
    ) -> Result<Option<InputTarget>> {
        let all = shown();
        if let Some(seq) = frame.filter(|_| !points.is_empty()) {
            self.frames.verify(seq, points, &all)?;
        }
        let user = sys::front().and_then(|pid| front_in(pid, all.clone()));
        let (plan, shares) = target::Plan::new(all, points, user, ours, borrowed_from);
        self.plan = plan;
        Ok(Some(shares))
    }

    fn start_action(&mut self, timing: &ActionTiming) {
        if self.timing.yielded() {
            self.last = None;
        }
        self.timing = timing.clone();
        if timing.sharing.is_none() {
            self.plan = target::Plan::default();
        }
        self.target = None;
        self.activation = None;
    }

    fn launch_app(&mut self, app: MacApp) -> Result<()> {
        launch_app(&self.timing, app)
    }

    fn take_activation(&mut self) -> Option<Win> {
        self.activation.take()
    }

    fn protect(&mut self, keep_off: KeepOff) {
        self.keep_off = keep_off;
    }

    fn cursor(&mut self) -> Result<Way> {
        cursor().context("there is no cursor; is the screen locked?")
    }

    fn holding(&mut self) -> Result<bool> {
        Ok(button_down())
    }

    fn act(&mut self, what: &[Act], with: &[Key]) -> Result<Way> {
        check_button(self.button, what)?;
        let flags = with.iter().filter_map(|k| modifier(k.code));
        let flags = flags.fold(self.flags, |all, (f, side)| {
            all | f | Flags::from_bits_retain(side)
        });
        let mut at = self.cursor()?;
        let presses = what.iter().any(|a| matches!(a, Act::Down(_)));
        let cleanup = matches!(what, [Act::Back(_)] | [Act::Go(_), Act::Up(_)]);
        if !cleanup {
            self.check_user()?;
        }
        if presses {
            let to = what.iter().find_map(|a| match a {
                Act::Go(to) => Some(*to),
                _ => None,
            });
            self.before = menus();
            self.came.clear();
            self.keep_off.mouse(to.unwrap_or(at))?;
            self.go_ahead(to.unwrap_or(at))?;
            // That took a moment.
            at = self.cursor()?;
        }
        // Activation can take a while and may itself uncover a different window.
        super::check_mouse(what, &self.keep_off)?;
        if !cleanup {
            if let Some(&Act::Go(to)) = what.first() {
                if self.button.is_none() {
                    self.check_pointer(to)?;
                }
            }
            self.check_user()?;
        }
        if presses {
            let user_down = self.button.is_none() && button_down();
            if user_down {
                if let Some(share) = &self.timing.sharing {
                    share.takeover.pointer_input(at, None, share.clock.now_us());
                }
            }
            check_press(&self.timing, self.activation.is_some(), user_down)?;
        }
        let mut way = (0, 0);
        for a in what {
            match *a {
                Act::Go(to) => {
                    way = plus(way, minus(to, at));
                    at = to;
                    // MouseUp carries its own coordinates. Never add another
                    // MouseDragged event on the way out of a handoff.
                    if !cleanup || !self.timing.yielded() {
                        self.go(at, flags)?;
                    }
                }
                Act::Back(so_far) => {
                    at = minus(at, plus(so_far, way));
                    way = (0, 0);
                    self.go(at, Flags::empty())?;
                }
                Act::Down(b) => {
                    if let Err(err) = self
                        .check_user()
                        .and_then(|_| self.click(b, true, at, flags))
                    {
                        // The batch will miss its Back and the caller hasn't
                        // recorded a loan yet. Undo only our own movement.
                        if way != (0, 0) {
                            let _ = self.go(minus(at, way), Flags::empty());
                        }
                        return Err(err);
                    }
                    self.activation = None;
                }
                Act::Up(b) => self.click(b, false, at, flags)?,
                Act::Wheel(dx, dy) => {
                    if let Err(e) = self.wheel(dx, dy, at, flags) {
                        if way != (0, 0) {
                            let _ = self.go(minus(at, way), Flags::empty());
                        }
                        return Err(e);
                    }
                }
            }
        }
        // All that is on its way there.
        let start = Instant::now();
        while start.elapsed() < MOVES && off(at, self.cursor()?) {
            sleep(Duration::from_micros(500));
        }
        Ok(way)
    }

    fn menu(&mut self) -> Result<bool> {
        let mut new = menus();
        new.retain(|w| !self.before.contains(w));
        self.came.extend(&new);
        Ok(!new.is_empty())
    }

    fn chooses(&mut self, word: bool) -> Result<bool> {
        let (all, front) = (shown(), sys::front());
        let ours = all.iter().any(|w| self.came.contains(&w.win.id));
        // The words that an input method offers are at the level of the Dock, in a window of the
        // program that they are for.
        let open =
            |w: &Seen| w.level == MENU && !ours || w.level == SYSTEM && Some(w.win.pid) == front;
        // Not all input methods do that.
        Ok(all.iter().any(open) || word && sys::composes())
    }

    fn plain(&mut self, on: bool) -> Result<()> {
        // Pin before the first stroke, including when it yields to the user.
        // Only start_action, not a pause between chunks, clears this target.
        if on && self.target.is_none() {
            self.plan.verify_keyboard(self.front)?;
            self.target = self.front;
        }
        Ok(())
    }

    fn find(&mut self, key: &str) -> Result<Key> {
        let mut all = key.chars();
        let text = all.next().filter(|_| all.next().is_none());
        let found = named(key).map(|code| (code, Flags::empty()));
        let found = found.or_else(|| layout().get(&text?).copied());
        let (code, with) = found.with_context(|| format!("no key for {key:?}"))?;
        Ok(Key { code, with, text })
    }

    fn spell(&mut self, text: &str, most: usize) -> Result<Vec<Strokes<Key>>> {
        let one = |c: char| {
            let (key, text) = match c {
                '\n' => (Some(&(RETURN, Flags::empty())), None),
                '\t' => (Some(&(TAB, Flags::empty())), None),
                c if c.is_control() => return Vec::new(),
                c => (layout().get(&c), Some(c)),
            };
            let (code, with) = key.copied().unwrap_or((0, Flags::empty()));
            let key = Key { code, with, text };
            vec![(key, true), (key, false)]
        };
        Ok(text.chars().take(most).map(one).collect())
    }

    fn strike(&mut self, keys: &[(Key, bool)], first: bool) -> Result<bool> {
        if keys.iter().any(|k| k.1) {
            self.check_user()?;
            if self.guard.holds() && !first {
                return Ok(false);
            }
        }
        let held = self.held.len();
        for &(key, down) in keys {
            let ready = if down {
                self.keep_off
                    .keyboard()
                    .and_then(|_| self.check_key_target())
            } else {
                Ok(())
            };
            if let Err(e) = ready.and_then(|_| self.press(key, down, false)) {
                // Part of a chord may already be down, including if the
                // hand intervened between event creation and dispatch.
                while self.held.len() > held {
                    let k = self.held.pop().unwrap();
                    let _ = self.press(k, false, false);
                }
                self.guard.pass();
                return Err(e);
            }
            if down {
                self.timing.sent_input();
            }
            self.held.retain(|k| *k != key);
            if down {
                self.held.push(key);
            }
        }
        let last = self.held.last().filter(|k| modifier(k.code).is_none());
        self.due = last.map(|_| Instant::now() + REPEAT);
        self.guard.pass();
        Ok(true)
    }

    fn repeat(&mut self) -> Result<()> {
        let due = self.due.is_some_and(|t| t <= Instant::now());
        if let (true, Some(key)) = (due, self.held.last().copied()) {
            self.keep_off.keyboard()?;
            self.check_key_target()?;
            self.press(key, true, true)?;
            self.due = Some(Instant::now() + REPEATS);
        } else if self.looked.elapsed() >= super::GLANCE {
            self.check_key_target()?;
        }
        Ok(())
    }

    fn pressed(&mut self) -> Result<Set> {
        let keys = (0..0x7f).filter(|k| !IDLE.contains(k));
        Ok(keys.filter(|k| is_down(*k)).collect())
    }

    fn focus(&mut self) -> Result<Option<Win>> {
        (self.front, self.looked) = (front(), Instant::now());
        self.guard.front(self.front);
        Ok(self.front)
    }

    fn activate(&mut self, w: Win, raise: bool) -> Result<()> {
        let was = front();
        // From now on what the user types may get there.
        self.guard.about_to(w);
        sys::activate(w.pid, w.id, was.map(|w| (w.pid, w.id)), raise);
        Ok(())
    }

    fn under(&mut self, at: Way) -> Result<Option<Win>> {
        Ok(target::at(&shown(), at)
            .filter(|s| s.level < SYSTEM)
            .map(|s| s.win))
    }

    fn visible(&mut self, w: Win) -> Result<bool> {
        let mut all = shown();
        all.retain(|w| w.level < SYSTEM);
        let Some(i) = all.iter().position(|x| x.win == w) else {
            // A program without windows is not covered by any.
            return Ok(w.id == 0);
        };
        let above: Vec<Rect> = all[..i].iter().map(|x| x.rect).collect();
        Ok(shows(all[i].rect, &above))
    }

    fn akin(&mut self, a: Win, b: Win) -> Result<bool> {
        Ok(a.pid == b.pid)
    }

    fn guard(&mut self, windows: &[Win]) -> Result<bool> {
        if !windows.is_empty() && sys::secret() {
            self.guard.watch(&[])?;
            return Ok(false);
        }
        self.guard.watch(windows).map(|()| true)
    }

    fn caught(&mut self) -> Result<Caught> {
        Ok(self.guard.caught())
    }

    fn forget(&mut self) -> Result<()> {
        self.guard.forget();
        Ok(())
    }

    fn pass_on(&mut self) -> Result<()> {
        self.guard.pass_on();
        Ok(())
    }

    fn tidy(&mut self) -> Result<bool> {
        Ok(self.guard.rest())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{atomic::Ordering, Arc};

    #[test]
    fn a_late_up_never_releases_a_users_button() {
        let go = Act::Go((50, 30));
        let up = [go, Act::Up(MouseButton::Left)];
        assert!(check_button(None, &up).is_err());
        assert!(check_button(Some(MouseButton::Right), &up).is_err());
        check_button(Some(MouseButton::Left), &up).unwrap();
        let click = [go, Act::Down(MouseButton::Left), Act::Up(MouseButton::Left)];
        check_button(None, &click).unwrap();
        assert!(check_button(Some(MouseButton::Left), &click).is_err());
    }

    #[test]
    fn manual_intervention_after_aiming_blocks_down_but_allows_return_and_release() {
        use crate::input::Sharing;
        use crate::takeover::Takeover;
        let takeover = Arc::new(Takeover::new(true));
        let timing = ActionTiming {
            sharing: Some(Arc::new(Sharing {
                target: Box::new(|_| true),
                takeover: takeover.clone(),
                clock: Default::default(),
                source_us: 1,
                yielded: Default::default(),
                sent: Default::default(),
            })),
            ..Default::default()
        };
        check_press(&timing, false, false).unwrap();
        let mut sent = Vec::new();
        post_mouse(&timing, CGEventType::MouseMoved, || {
            sent.push("move");
            takeover.pointer_input((20, 20), None, 2);
        })
        .unwrap();
        for kind in [
            CGEventType::LeftMouseDown,
            CGEventType::RightMouseDown,
            CGEventType::OtherMouseDown,
        ] {
            assert!(post_mouse(&timing, kind, || sent.push("down")).is_err());
        }
        assert!(timing.yielded());
        post_mouse(&timing, CGEventType::LeftMouseUp, || sent.push("up")).unwrap();
        post_mouse(&timing, CGEventType::MouseMoved, || sent.push("back")).unwrap();
        assert_eq!(sent, ["move", "up", "back"]);
    }

    #[test]
    fn strict_activation_without_a_capture_requires_a_new_frame() {
        let hint = Arc::new(crate::executor::FrameHint::default());
        hint.next_seq.store(8, Ordering::SeqCst);
        let timing = ActionTiming {
            strict_frame: Some((hint.clone(), 7)),
            ..Default::default()
        };
        check_press(&timing, false, false).unwrap();
        check_press(&ActionTiming::default(), true, false).unwrap();
        assert!(!hint.force.load(Ordering::SeqCst));

        // The same window gained focus, but no capture tick has run.
        let mut sent = false;
        let err = check_press(&timing, true, false)
            .and_then(|()| post_mouse(&timing, CGEventType::LeftMouseDown, || sent = true))
            .unwrap_err();
        assert!(err.is::<Refused>());
        assert!(!sent);
        assert!(hint.force.load(Ordering::SeqCst));
        // A queued click cannot reuse the previous image now that we have focus.
        assert!(check_press(&timing, false, false).is_err());
        assert!(hint.check_frame(7, false).is_ok());
        hint.next_seq.store(9, Ordering::SeqCst);
        let fresh = ActionTiming {
            strict_frame: Some((hint, 8)),
            ..Default::default()
        };
        check_press(&fresh, false, false).unwrap();
        post_mouse(&fresh, CGEventType::LeftMouseDown, || sent = true).unwrap();
        assert!(sent);
    }

    #[test]
    fn takeover_and_cancellation_precede_stale_and_allow_cleanup() {
        let hint = Arc::new(crate::executor::FrameHint::default());
        hint.next_seq.store(8, Ordering::SeqCst);
        hint.mark_any_change();
        let timing = ActionTiming {
            strict_frame: Some((hint, 7)),
            ..Default::default()
        };
        let err = check_press(&timing, true, true).unwrap_err();
        assert!(err.to_string().contains("user took the mouse"));
        timing.epoch.fetch_add(1, Ordering::SeqCst);
        assert_eq!(
            check_press(&timing, true, false).unwrap_err().to_string(),
            "cancelled"
        );
        let mut sent = Vec::new();
        for down in [
            CGEventType::LeftMouseDown,
            CGEventType::RightMouseDown,
            CGEventType::OtherMouseDown,
        ] {
            let err = post_mouse(&timing, down, || sent.push("down")).unwrap_err();
            assert_eq!(err.to_string(), "cancelled");
        }
        for up in [
            CGEventType::LeftMouseUp,
            CGEventType::RightMouseUp,
            CGEventType::OtherMouseUp,
        ] {
            post_mouse(&timing, up, || sent.push("up")).unwrap();
        }
        post_mouse(&timing, CGEventType::MouseMoved, || sent.push("back")).unwrap();
        assert_eq!(sent, ["up", "up", "up", "back"]);
    }

    #[test]
    fn activation_change_refuses_a_strict_down_without_affecting_ordinary_clicks() {
        let hint = Arc::new(crate::executor::FrameHint::default());
        let timing = ActionTiming {
            strict_frame: Some((hint.clone(), 7)),
            ..Default::default()
        };
        let mut sent = 0;
        let down = CGEventType::LeftMouseDown;
        post_mouse(&timing, down, || sent += 1).unwrap();
        hint.next_seq.store(8, Ordering::SeqCst);
        hint.mark_large_change();
        let err = post_mouse(&timing, down, || sent += 1).unwrap_err();
        assert!(err.is::<crate::executor::Refused>());
        assert_eq!(sent, 1);
        post_mouse(&ActionTiming::default(), down, || sent += 1).unwrap();
        assert_eq!(sent, 2);
    }

    #[test]
    fn strict_frame_is_checked_at_post_only_for_down_events() {
        let hint = Arc::new(crate::executor::FrameHint::default());
        let timing = ActionTiming {
            strict_frame: Some((hint.clone(), 7)),
            ..Default::default()
        };
        let mut posted = Vec::new();
        post_mouse(&timing, CGEventType::MouseMoved, || {
            posted.push("move");
            // Simulate a list refresh after activation, while aiming.
            hint.next_seq.store(8, Ordering::SeqCst);
            hint.mark_any_change();
        })
        .unwrap();
        for down in [
            CGEventType::LeftMouseDown,
            CGEventType::RightMouseDown,
            CGEventType::OtherMouseDown,
        ] {
            let err = post_mouse(&timing, down, || posted.push("down")).unwrap_err();
            assert!(err.is::<crate::executor::Refused>());
        }
        post_mouse(&timing, CGEventType::LeftMouseUp, || posted.push("up")).unwrap();
        post_mouse(&timing, CGEventType::MouseMoved, || posted.push("back")).unwrap();
        assert_eq!(posted, ["move", "up", "back"]);
    }

    #[test]
    fn a_second_window_in_the_same_app_is_not_the_key_target() {
        let target = Some(Win { pid: 5, id: 17 });
        assert!(check_focus(target, target).is_ok());
        assert!(check_focus(target, Some(Win { pid: 5, id: 18 })).is_err());
        assert!(check_focus(target, Some(Win { pid: 6, id: 17 })).is_err());
        assert!(check_focus(target, None).is_err());
        assert!(check_focus(None, None).is_err());
    }

    #[test]
    fn whatever_floats_may_let_the_mouse_through() {
        let me = std::process::id() as i32;
        let window = |pid, level, alpha| {
            let rect = Rect {
                x: -20,
                y: 0,
                w: 40,
                h: 30,
            };
            let win = Win { pid, id: 1 };
            Some((Seen { win, level, rect }, alpha))
        };
        let (dock, app, other) = (me + 1, me + 2, me + 3);
        let at = |all: &[Option<(Seen, f64)>], at| {
            targets(
                all.iter()
                    .map(|w| w.as_ref().map(|(w, a)| (Seen { ..*w }, *a))),
                at,
            )
        };
        let all = [
            window(me, 200, 1.0),
            window(other, 120, 0.0),
            window(dock, SYSTEM, 1.0),
            window(app, 0, 1.0),
            window(other, 0, 1.0),
        ];
        assert_eq!(at(&all, (-10, 10)).unwrap(), [dock as u32, app as u32]);
        assert!(at(&all, (30, 10)).unwrap().is_empty());
        // An ordinary window does cover what is behind it.
        let all = [
            window(dock, SYSTEM, 1.0),
            window(other, 0, 1.0),
            window(app, 0, 1.0),
        ];
        assert_eq!(at(&all, (0, 0)).unwrap(), [dock as u32, other as u32]);
        assert!(at(&[None], (0, 0)).is_err());
    }

    #[test]
    fn reading_the_window_list_needs_no_desktop() {
        if let Ok(pids) = System.at((0, 0)) {
            assert!(!pids.contains(&std::process::id()));
        }
    }
}
