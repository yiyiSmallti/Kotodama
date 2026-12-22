//! What the user does with keyboard and mouse. A tap hears of every key and click, wherever it
//! goes, and what we press ourselves is marked.

use std::cell::RefCell;
use std::ffi::c_void;
use std::ptr::NonNull;
use std::sync::Mutex;

use anyhow::{ensure, Result};
use objc2_core_foundation::{CFRetained, CFRunLoopMode, CFString};
use objc2_core_graphics::*;

use super::keys::{is_chord, is_letter, CAPS_LOCK, ESCAPE};
use super::tap::{mark, stroke, Tap, KEYS};
use super::{cursor, sys, OURS, THEIRS};
use crate::hand::set::Set;
use crate::takeover::{Held, InputProbe, InputSample};

/// A key or a button that goes down or up, and when.
#[derive(Clone, Copy)]
struct Stroke {
    time: u64,
    what: What,
    down: bool,
    ours: bool,
}

#[derive(Clone, Copy)]
enum What {
    Key(u16),
    Button(u16),
}

/// What the guard has caught. Nobody else hears of that.
static CAUGHT: Mutex<Vec<Stroke>> = Mutex::new(Vec::new());

pub fn heard(time: u64, code: u16, down: bool) {
    let mut all = CAUGHT.lock().unwrap_or_else(|e| e.into_inner());
    // There may be nobody who asks for them.
    if all.len() < 1000 {
        all.push(Stroke {
            time,
            what: What::Key(code),
            down,
            ours: false,
        });
    }
}

#[derive(Clone, Copy, Default)]
struct Down {
    keys: Set,
    buttons: Set,
}

type Heard = RefCell<Vec<Stroke>>;

pub struct Probe {
    tap: Tap,
    heard: Box<Heard>,
    theirs: Down,
    ours: Down,
}

const BUTTONS: [(CGEventType, bool); 6] = [
    (CGEventType::LeftMouseDown, true),
    (CGEventType::LeftMouseUp, false),
    (CGEventType::RightMouseDown, true),
    (CGEventType::RightMouseUp, false),
    (CGEventType::OtherMouseDown, true),
    (CGEventType::OtherMouseUp, false),
];

/// Nothing else on this thread is run when we ask for keys.
fn apart() -> &'static CFRunLoopMode {
    let name = CFString::from_static_str("kotodama");
    unsafe { &*CFRetained::into_raw(name).as_ptr() }
}

impl Probe {
    pub fn open() -> Result<Self> {
        ensure!(sys::trusted(), super::FORBIDDEN);
        let heard: Box<Heard> = Box::default();
        let what: Vec<_> = KEYS
            .into_iter()
            .chain(BUTTONS.map(|(kind, _)| kind))
            .collect();
        let about: *const Heard = &raw const *heard;
        let how = CGEventTapOptions::ListenOnly;
        let tap = unsafe { Tap::open(how, &what, hear, about.cast(), apart()) }?;
        Ok(Self {
            tap,
            heard,
            theirs: Down::default(),
            ours: Down::default(),
        })
    }
}

unsafe extern "C-unwind" fn hear(
    _: CGEventTapProxy,
    kind: CGEventType,
    event: NonNull<CGEvent>,
    all: *mut c_void,
) -> *mut CGEvent {
    // SAFETY: the probe holds on to it, and listens on one thread only.
    let all = unsafe { &*all.cast_const().cast::<Heard>() };
    let e = unsafe { event.as_ref() };
    let stroke = if KEYS.contains(&kind) {
        let (code, down) = stroke(kind, e);
        Some((What::Key(code), down))
    } else {
        let button = BUTTONS.into_iter().find(|b| b.0 == kind);
        button.map(|(_, down)| {
            let n = CGEvent::integer_value_field(Some(e), CGEventField::MouseEventButtonNumber);
            (What::Button(n as u16), down)
        })
    };
    // Those that we pass on have been heard already.
    if let (Some((what, down)), false) = (stroke, mark(e) == THEIRS) {
        all.borrow_mut().push(Stroke {
            time: CGEvent::timestamp(Some(e)),
            what,
            down,
            ours: mark(e) == OURS,
        });
    }
    event.as_ptr()
}

impl InputProbe for Probe {
    fn sample(&mut self) -> Option<InputSample> {
        self.tap.listen(0.0);
        let mut all = std::mem::take(&mut *CAUGHT.lock().unwrap_or_else(|e| e.into_inner()));
        all.append(&mut self.heard.borrow_mut());
        all.sort_by_key(|s| s.time);
        // It may be up again by now.
        let mut tapped = [Down::default(); 2];
        for s in all {
            let who = if s.ours {
                &mut self.ours
            } else {
                &mut self.theirs
            };
            let tapped = &mut tapped[usize::from(s.ours)];
            let (now, once, n) = match s.what {
                What::Key(CAPS_LOCK) => continue,
                What::Key(n) => (&mut who.keys, &mut tapped.keys, n),
                What::Button(n) => (&mut who.buttons, &mut tapped.buttons, n),
            };
            now.put(n, s.down);
            if s.down {
                once.put(n, true);
            }
        }
        let held = |d: Down| Held {
            escape: d.keys.iter().any(|k| k == ESCAPE),
            key: !d.keys.is_empty(),
            letter: d.keys.iter().any(is_letter),
            chord: d.keys.iter().any(is_chord),
            button: !d.buttons.is_empty(),
        };
        let or = |a: Down, b: Down| Down {
            keys: a.keys.or(b.keys),
            buttons: a.buttons.or(b.buttons),
        };
        let theirs = or(self.theirs, tapped[0]);
        let ours = or(self.ours, tapped[1]);
        Some(InputSample {
            cursor: cursor()?,
            theirs: held(theirs),
            any: held(or(theirs, ours)),
        })
    }
}
