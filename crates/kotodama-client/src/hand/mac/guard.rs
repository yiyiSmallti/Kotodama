//! Takes from a window what the user types there.
//!
//! The system shows every key to a tap before any program gets to see it, and waits for the
//! answer. So the tap has a thread of its own that does nothing else. It is there only while the
//! model is at work.

use std::collections::VecDeque;
use std::ffi::c_void;
use std::ptr::{null_mut, NonNull};
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
use std::sync::mpsc::{sync_channel, SyncSender};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::{sleep, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use objc2_core_foundation::{kCFRunLoopDefaultMode, CFRetained, CFRunLoop};
use objc2_core_graphics::*;

use super::keys::ESCAPE;
use super::probe::heard;
use super::tap::{mark, stroke, Tap, KEYS};
use super::{Win, OURS, THEIRS};
use crate::hand::Caught;

/// If nobody asks for what was caught within this time, nobody will.
const FORGOTTEN: Duration = Duration::from_secs(1);
/// What we press has come past after this time, or something else keeps it.
const PASSES: Duration = Duration::from_millis(100);
/// Nobody types any more.
const QUIET: Duration = Duration::from_secs(1);

/// A key of the user's that goes down or up.
struct Key {
    code: u16,
    down: bool,
    event: CFRetained<CGEvent>,
}

// SAFETY: it is a copy that nobody else has, and belongs to no thread.
unsafe impl Send for Key {}

#[derive(Default)]
struct State {
    windows: Vec<Win>,
    /// The one that has the keyboard, or is about to get it.
    front: Option<Win>,
    /// What the user has typed since the first was caught, and when that was.
    waiting: VecDeque<Key>,
    since: Option<Instant>,
    /// They may still hold one that went nowhere.
    dropped: Option<u16>,
    /// How much of what we have pressed is still to come past.
    underway: usize,
    /// When the last one came past, whoever pressed it.
    last: Option<Instant>,
}

#[derive(Default)]
struct Shared {
    state: Mutex<State>,
    ends: AtomicBool,
    /// It does not come past at all.
    deaf: AtomicBool,
}

impl Shared {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Whether this one is caught.
    fn takes(&self, code: u16, down: bool, event: &CGEvent) -> bool {
        let mut s = self.state();
        if s.dropped == Some(code) {
            s.dropped = s.dropped.filter(|_| down);
            return true;
        }
        if s.since.is_none() {
            // One that goes up was pressed before.
            let guarded = !s.windows.is_empty() && s.front.is_none_or(|w| s.windows.contains(&w));
            if !down || !guarded {
                return false;
            }
        }
        let Some(event) = CGEvent::new_copy(Some(event)) else {
            return false;
        };
        s.since.get_or_insert_with(Instant::now);
        s.waiting.push_back(Key { code, down, event });
        true
    }

    fn post(&self, e: &CGEvent) {
        self.state().underway += 1;
        CGEvent::post(CGEventTapLocation::SessionEventTap, Some(e));
    }

    /// Waits until everything has come past. Then it is where it belongs.
    fn pass(&self) {
        let start = Instant::now();
        while self.state().underway > 0 && !self.deaf.load(SeqCst) {
            if start.elapsed() > PASSES {
                tracing::debug!("something keeps what we press");
                self.deaf.store(true, SeqCst);
            }
            sleep(Duration::from_micros(200));
        }
    }

    /// Presses one of the user's for them.
    fn give(&self, k: &Key) {
        let to = CGEventField::EventSourceUserData;
        CGEvent::set_integer_value_field(Some(&k.event), to, THEIRS);
        self.post(&k.event);
    }

    /// Presses what waits for the window that has the keyboard now. What the user types in the
    /// meantime waits behind it.
    fn pass_on(&self) {
        loop {
            let keys: Vec<Key> = {
                let mut s = self.state();
                if s.waiting.is_empty() {
                    s.since = None;
                    return;
                }
                s.waiting.drain(..).collect()
            };
            for k in &keys {
                self.give(k);
            }
            self.pass();
        }
    }
}

pub struct Guard {
    shared: Arc<Shared>,
    tap: Option<(Loop, JoinHandle<()>)>,
}

/// What the tap's thread waits in.
struct Loop(CFRetained<CFRunLoop>);

// SAFETY: it may be stopped from anywhere.
unsafe impl Send for Loop {}

impl Guard {
    pub fn new() -> Self {
        Self {
            shared: Arc::default(),
            tap: None,
        }
    }

    /// Guards these windows from now on, and no others.
    pub fn watch(&mut self, windows: &[Win]) -> Result<()> {
        if !windows.is_empty() && self.tap.is_none() {
            let (ready, begun) = sync_channel(0);
            let shared = self.shared.clone();
            shared.ends.store(false, SeqCst);
            shared.deaf.store(false, SeqCst);
            shared.state().underway = 0;
            let thread = std::thread::Builder::new()
                .name("guard".into())
                .spawn(move || listen(&shared, &ready))?;
            let here = begun.recv().context("the guard has died")??;
            self.tap = Some((here, thread));
        }
        self.shared.state().windows = windows.to_vec();
        Ok(())
    }

    /// The window that has the keyboard.
    pub fn front(&self, w: Option<Win>) {
        self.shared.state().front = w;
    }

    /// This one gets the keyboard at any moment.
    pub fn about_to(&self, w: Win) {
        let mut s = self.shared.state();
        if s.windows.contains(&w) {
            s.front = Some(w);
        }
    }

    /// Whether the user types, and waits for us to let it through.
    pub fn holds(&self) -> bool {
        self.shared.state().since.is_some()
    }

    pub fn caught(&self) -> Caught {
        let s = self.shared.state();
        match s.waiting.iter().find(|k| k.down) {
            None => Caught::Nothing,
            Some(k) if k.code == ESCAPE => Caught::Esc,
            Some(_) => Caught::Something,
        }
    }

    /// The first key goes nowhere.
    pub fn forget(&self) {
        let rest = {
            let mut s = self.shared.state();
            let Some(code) = s.waiting.iter().find(|k| k.down).map(|k| k.code) else {
                return;
            };
            let up = s.waiting.iter().position(|k| k.code == code && !k.down);
            if up.is_none() {
                s.dropped = Some(code);
            }
            let mut i = 0;
            s.waiting.retain(|k| {
                i += 1;
                k.code != code || up.is_some_and(|up| i > up + 1)
            });
            s.waiting.iter().any(|k| k.down)
        };
        if !rest {
            // At most they let go of some that they had pressed before.
            self.shared.pass_on();
        }
    }

    pub fn pass_on(&self) {
        self.shared.pass_on();
    }

    /// Presses a key of ours.
    pub fn post(&self, e: &CGEvent) {
        match self.tap {
            Some(_) => self.shared.post(e),
            None => CGEvent::post(CGEventTapLocation::SessionEventTap, Some(e)),
        }
    }

    /// Waits until the window that has the keyboard has got what we pressed.
    pub fn pass(&self) {
        if self.tap.is_some() {
            self.shared.pass();
        }
    }

    /// It costs every key a moment, so it does not stay for longer than it is needed. But while
    /// somebody types it does, for a key that comes just when it goes is at some risk. Returns
    /// whether it is gone.
    pub fn rest(&mut self) -> bool {
        let idle = {
            let s = self.shared.state();
            let quiet = s.last.is_none_or(|t| t.elapsed() > QUIET);
            s.windows.is_empty() && s.since.is_none() && quiet
        };
        if idle {
            self.end();
        }
        self.tap.is_none()
    }

    fn end(&mut self) {
        if let Some((there, thread)) = self.tap.take() {
            self.shared.ends.store(true, SeqCst);
            there.0.stop();
            let _ = thread.join();
        }
    }
}

impl Drop for Guard {
    fn drop(&mut self) {
        self.shared.state().windows.clear();
        self.shared.pass_on();
        self.end();
    }
}

/// How often it looks whether it is still needed.
const LOOK: f64 = 0.25;

fn listen(shared: &Arc<Shared>, ready: &SyncSender<Result<Loop>>) {
    let about: *const Shared = &raw const **shared;
    let open = || {
        let here = CFRunLoop::current().context("this thread has no run loop")?;
        let mode = unsafe { kCFRunLoopDefaultMode }.context("no way to run it")?;
        let how = CGEventTapOptions::Default;
        let tap = unsafe { Tap::open(how, &KEYS, hear, about.cast(), mode) }?;
        anyhow::Ok((tap, Loop(here)))
    };
    let (tap, here) = match open() {
        Ok(all) => all,
        Err(e) => {
            let _ = ready.send(Err(e));
            return;
        }
    };
    let _ = ready.send(Ok(here));
    while !shared.ends.load(SeqCst) {
        tap.listen(LOOK);
        let forgotten: Vec<Key> = {
            let mut s = shared.state();
            if s.since.is_none_or(|t| t.elapsed() < FORGOTTEN) {
                continue;
            }
            s.windows.clear();
            s.since = None;
            s.waiting.drain(..).collect()
        };
        // They come past here, so this cannot wait for them.
        for k in &forgotten {
            shared.give(k);
        }
    }
}

/// Hears of every key. What it returns nothing for never happened.
unsafe extern "C-unwind" fn hear(
    _: CGEventTapProxy,
    kind: CGEventType,
    event: NonNull<CGEvent>,
    shared: *mut c_void,
) -> *mut CGEvent {
    // SAFETY: the thread that listens holds on to it.
    let shared = unsafe { &*shared.cast_const().cast::<Shared>() };
    let e = unsafe { event.as_ref() };
    if !KEYS.contains(&kind) {
        return event.as_ptr();
    }
    shared.state().last = Some(Instant::now());
    if matches!(mark(e), OURS | THEIRS) {
        let mut s = shared.state();
        s.underway = s.underway.saturating_sub(1);
        return event.as_ptr();
    }
    let (code, down) = stroke(kind, e);
    if shared.takes(code, down, e) {
        heard(CGEvent::timestamp(Some(e)), code, down);
        return null_mut();
    }
    event.as_ptr()
}
