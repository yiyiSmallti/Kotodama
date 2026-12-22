//! Hears of what the user does before any program gets to know it.

use std::ffi::c_void;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use objc2_core_foundation::{
    CFMachPort, CFRetained, CFRunLoop, CFRunLoopMode, CFRunLoopRunResult, CFRunLoopSource,
};
use objc2_core_graphics::*;

use super::keys::modifier;

/// Is called with each event. What it returns goes on; nothing if it returns none.
pub type Hear = unsafe extern "C-unwind" fn(
    CGEventTapProxy,
    CGEventType,
    std::ptr::NonNull<CGEvent>,
    *mut c_void,
) -> *mut CGEvent;

/// Belongs to the thread that has opened it.
pub struct Tap {
    port: CFRetained<CFMachPort>,
    source: CFRetained<CFRunLoopSource>,
    mode: &'static CFRunLoopMode,
}

pub const KEYS: [CGEventType; 3] = [
    CGEventType::KeyDown,
    CGEventType::KeyUp,
    CGEventType::FlagsChanged,
];

/// What it has been shown by the time that it is turned off has come by then.
const LEFT: Duration = Duration::from_millis(5);

impl Tap {
    /// `how`: whether it can hold something back. `about` must live as long as this.
    pub unsafe fn open(
        how: CGEventTapOptions,
        what: &[CGEventType],
        hear: Hear,
        about: *const c_void,
        mode: &'static CFRunLoopMode,
    ) -> Result<Self> {
        let mask = what.iter().fold(0, |all, t| all | 1 << t.0);
        let port = unsafe {
            CGEvent::tap_create(
                CGEventTapLocation::SessionEventTap,
                CGEventTapPlacement::HeadInsertEventTap,
                how,
                mask,
                Some(hear),
                about.cast_mut(),
            )
        };
        let port = port.context("macOS does not let us hear of keys")?;
        let source = CFMachPort::new_run_loop_source(None, Some(&port), 0);
        let source = source.context("no way to listen")?;
        let here = CFRunLoop::current().context("this thread has no run loop")?;
        here.add_source(Some(&source), Some(mode));
        CGEvent::tap_enable(&port, true);
        Ok(Self { port, source, mode })
    }

    /// Hears what there is, and waits for more until something has come or the time is over.
    pub fn listen(&self, seconds: f64) {
        // The system turns off one that takes too long to answer.
        if !CGEvent::tap_is_enabled(&self.port) {
            CGEvent::tap_enable(&self.port, true);
        }
        let mut wait = seconds;
        let more = CFRunLoopRunResult::HandledSource;
        while CFRunLoop::run_in_mode(Some(self.mode), wait, true) == more {
            wait = 0.0;
        }
    }
}

impl Drop for Tap {
    fn drop(&mut self) {
        CGEvent::tap_enable(&self.port, false);
        // A key that nobody answers for is lost with it.
        let start = Instant::now();
        while start.elapsed() < LEFT {
            CFRunLoop::run_in_mode(Some(self.mode), 0.001, true);
        }
        if let Some(here) = CFRunLoop::current() {
            here.remove_source(Some(&self.source), Some(self.mode));
        }
        self.port.invalidate();
    }
}

/// What we have written on it.
pub fn mark(e: &CGEvent) -> i64 {
    CGEvent::integer_value_field(Some(e), CGEventField::EventSourceUserData)
}

/// Which key it is about, and whether that goes down.
pub fn stroke(kind: CGEventType, e: &CGEvent) -> (u16, bool) {
    let code = CGEvent::integer_value_field(Some(e), CGEventField::KeyboardEventKeycode) as u16;
    let down = match kind {
        CGEventType::FlagsChanged => {
            let now = CGEvent::flags(Some(e));
            modifier(code).is_some_and(|(kind, side)| holds(now, kind, side))
        }
        kind => kind == CGEventType::KeyDown,
    };
    (code, down)
}

/// Whether a modifier is down. Only real keyboards say which of the two.
fn holds(now: CGEventFlags, kind: CGEventFlags, side: u64) -> bool {
    let both = match kind {
        CGEventFlags::MaskCommand => 0x18,
        CGEventFlags::MaskShift => 0x06,
        CGEventFlags::MaskAlternate => 0x60,
        CGEventFlags::MaskControl => 0x2001,
        _ => 0,
    };
    now.contains(kind) && (now.0 & both == 0 || now.0 & side != 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn modifiers() {
        let shift = CGEventFlags::MaskShift;
        let with = |bits| CGEventFlags(shift.0 | bits);
        assert!(holds(with(0x02), shift, 0x02));
        assert!(!holds(with(0x02), shift, 0x04));
        assert!(holds(with(0), shift, 0x04));
        assert!(!holds(CGEventFlags(0x02), shift, 0x02));
    }
}
