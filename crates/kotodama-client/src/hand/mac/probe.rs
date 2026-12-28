//! What the user does with keyboard and mouse. A tap hears of every key and click, wherever it
//! goes, and what we press ourselves is marked.

use std::cell::RefCell;
use std::ffi::c_void;
use std::ptr::NonNull;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use anyhow::{ensure, Result};
use objc2_core_foundation::{CFRetained, CFRunLoopMode, CFString};
use objc2_core_graphics::*;

use super::keys::{is_chord, is_end, is_letter, ESCAPE, IDLE};
use super::tap::{mark, stroke, Tap, KEYS};
use super::{button_down, cursor, is_down, sys, OURS, THEIRS};
use crate::hand::set::Set;
use crate::takeover::{Held, InputProbe, InputSample, Takeover};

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
    Pointer(Motion),
}

#[derive(Clone, Copy, Default)]
struct Motion {
    at: (i32, i32),
    window: Option<u32>,
    // Only plain movement needs a threshold. A drag, click or wheel is
    // deliberate even if it does not change the cursor's location.
    delta: Option<(i32, i32)>,
}

#[derive(Default)]
struct Pointer {
    last: Option<Motion>,
    delta: (i32, i32),
    changed_us: u64,
}

impl Pointer {
    fn intentional(&mut self, m: Motion, now_us: u64, threshold: i32) -> bool {
        if now_us.saturating_sub(self.changed_us) > 500_000 {
            self.delta = (0, 0);
        }
        let last = self.last.replace(m);
        self.changed_us = now_us;
        if let Some(mut delta) = m.delta {
            // Absolute pointing devices can report zero relative deltas.
            if let (Some(prev), (0, 0)) = (last, delta) {
                delta = (
                    m.at.0.saturating_sub(prev.at.0),
                    m.at.1.saturating_sub(prev.at.1),
                );
            }
            let (x, y) = delta;
            self.delta.0 = self.delta.0.saturating_add(x);
            self.delta.1 = self.delta.1.saturating_add(y);
            let (dx, dy) = self.delta;
            if dx.unsigned_abs().max(dy.unsigned_abs()) < threshold.max(1) as u32 {
                return false;
            }
        }
        self.delta = (0, 0);
        true
    }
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
    checked: Instant,
    motion: Vec<Motion>,
    pointer: Pointer,
}

/// How often it looks whether what is down still is. If the computer is busy, the system may tell
/// a tap nothing for a while.
const CHECK: Duration = Duration::from_millis(250);

const BUTTONS: [(CGEventType, bool); 6] = [
    (CGEventType::LeftMouseDown, true),
    (CGEventType::LeftMouseUp, false),
    (CGEventType::RightMouseDown, true),
    (CGEventType::RightMouseUp, false),
    (CGEventType::OtherMouseDown, true),
    (CGEventType::OtherMouseUp, false),
];

const MOTION: [CGEventType; 5] = [
    CGEventType::MouseMoved,
    CGEventType::LeftMouseDragged,
    CGEventType::RightMouseDragged,
    CGEventType::OtherMouseDragged,
    CGEventType::ScrollWheel,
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
            .chain(MOTION)
            .collect();
        let about: *const Heard = &raw const *heard;
        let how = CGEventTapOptions::ListenOnly;
        let tap = unsafe { Tap::open(how, &what, hear, about.cast(), apart()) }?;
        Ok(Self {
            tap,
            heard,
            down: Down::default(),
            checked: Instant::now(),
            motion: Vec::new(),
            pointer: Pointer::default(),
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
    // Never count our own warp, click, return trip or guard replay.
    if matches!(mark(e), OURS | THEIRS) {
        return event.as_ptr();
    }
    let time = CGEvent::timestamp(Some(e));
    let stroke = if KEYS.contains(&kind) {
        let (code, down) = stroke(kind, e);
        Some((What::Key(code), down))
    } else {
        let button = BUTTONS.into_iter().find(|b| b.0 == kind);
        if button.is_some() || MOTION.contains(&kind) {
            let p = CGEvent::location(Some(e));
            let field = |key| CGEvent::integer_value_field(Some(e), key);
            let window = [
                CGEventField::MouseEventWindowUnderMousePointerThatCanHandleThisEvent,
                CGEventField::MouseEventWindowUnderMousePointer,
            ]
            .into_iter()
            .find_map(|key| u32::try_from(field(key)).ok().filter(|id| *id != 0));
            let motion = Motion {
                at: (p.x.round() as i32, p.y.round() as i32),
                window,
                delta: (kind == CGEventType::MouseMoved).then(|| {
                    (
                        field(CGEventField::MouseEventDeltaX) as i32,
                        field(CGEventField::MouseEventDeltaY) as i32,
                    )
                }),
            };
            all.borrow_mut().push(Stroke {
                time,
                what: What::Pointer(motion),
                down: false,
            });
        }
        button.map(|(_, down)| {
            let n = CGEvent::integer_value_field(Some(e), CGEventField::MouseEventButtonNumber);
            (What::Button(n as u16), down)
        })
    };
    if let Some((what, down)) = stroke {
        all.borrow_mut().push(Stroke { time, what, down });
    }
    event.as_ptr()
}

impl InputProbe for Probe {
    fn pointer_events(&mut self, model: &Takeover, now_us: u64, threshold: i32) -> bool {
        for m in self.motion.drain(..) {
            if self.pointer.intentional(m, now_us, threshold) {
                model.pointer_input(m.at, m.window, now_us);
            }
        }
        // A stationary drag is still owned by the user. A borrowed cursor
        // can be anywhere now, so always use the last physical position.
        if !self.down.buttons.is_empty() {
            if let Some(m) = self.pointer.last {
                model.pointer_input(m.at, m.window, now_us);
            }
        }
        true
    }

    fn sample(&mut self) -> Option<InputSample> {
        self.tap.listen(0.0);
        let mut all = std::mem::take(&mut *CAUGHT.lock().unwrap_or_else(|e| e.into_inner()));
        all.append(&mut self.heard.borrow_mut());
        all.sort_by_key(|s| s.time);
        // It may be up again by now.
        let mut tapped = Down::default();
        self.motion.clear();
        for s in all {
            let (now, once, n) = match s.what {
                What::Pointer(m) => {
                    self.motion.push(m);
                    continue;
                }
                What::Key(n) if IDLE.contains(&n) => continue,
                What::Key(n) => (&mut self.down.keys, &mut tapped.keys, n),
                What::Button(n) => (&mut self.down.buttons, &mut tapped.buttons, n),
            };
            now.put(n, s.down);
            if s.down {
                once.put(n, true);
            }
        }
        if self.checked.elapsed() >= CHECK {
            self.checked = Instant::now();
            let gone: Vec<u16> = self.down.keys.iter().filter(|k| !is_down(*k)).collect();
            gone.into_iter().for_each(|k| self.down.keys.put(k, false));
            if !button_down() {
                self.down.buttons = Set::default();
            }
        }
        let keys = self.down.keys.or(tapped.keys);
        let held = Held {
            escape: keys.iter().any(|k| k == ESCAPE),
            key: !keys.is_empty(),
            letter: keys.iter().any(is_letter),
            end: keys.iter().any(is_end),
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slow_physical_motion_counts_but_jitter_and_rest_do_not_accumulate() {
        let mut pointer = Pointer::default();
        let motion = |x| Motion {
            delta: Some((x, 0)),
            ..Default::default()
        };
        for (time, dx) in [(1, 4), (2, -4), (3, 5), (600_000, 4)] {
            assert!(!pointer.intentional(motion(dx), time, 8));
        }
        assert!(pointer.intentional(motion(4), 600_001, 8));
        assert!(!pointer.intentional(motion(1), 600_002, 8));
        assert!(
            pointer.intentional(Motion::default(), 600_003, 8),
            "drag, button or wheel"
        );
        assert!(pointer.intentional(
            Motion {
                at: (12, 5),
                ..motion(0)
            },
            600_004,
            8
        ));
    }
}
