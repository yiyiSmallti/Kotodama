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
    down: Down,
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
            down: Down::default(),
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
    // Not what we do, and what we only pass on has been heard already.
    if let (Some((what, down)), false) = (stroke, [OURS, THEIRS].contains(&mark(e))) {
        all.borrow_mut().push(Stroke {
            time: CGEvent::timestamp(Some(e)),
            what,
            down,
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
        let mut tapped = Down::default();
        for s in all {
            let (now, once, n) = match s.what {
                What::Key(CAPS_LOCK) => continue,
                What::Key(n) => (&mut self.down.keys, &mut tapped.keys, n),
                What::Button(n) => (&mut self.down.buttons, &mut tapped.buttons, n),
            };
            now.put(n, s.down);
            if s.down {
                once.put(n, true);
            }
        }
        let keys = self.down.keys.or(tapped.keys);
        let held = Held {
            escape: keys.iter().any(|k| k == ESCAPE),
            key: !keys.is_empty(),
            letter: keys.iter().any(is_letter),
            chord: keys.iter().any(is_chord),
            button: !self.down.buttons.or(tapped.buttons).is_empty(),
        };
        Some(InputSample {
            cursor: cursor()?,
            theirs: held,
            any: held,
        })
    }
}
