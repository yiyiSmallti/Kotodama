//! Media plumbing shared by the client and the gateway.

pub mod frame;
pub mod pacer;
pub mod vad;

use std::time::Instant;

pub use frame::{decode_jpeg, encode_jpeg, Change, ChangeDetector, DirtyRect, RawFrame};
pub use pacer::{FrameScheduler, LatestSlot};
pub use vad::{dbfs, Vad, VadConfig, VadEvent, SILENCE};

/// Monotonic microsecond clock anchored at session start.
#[derive(Clone, Copy, Debug)]
pub struct SessionClock {
    start: Instant,
}

impl SessionClock {
    pub fn start() -> Self {
        Self {
            start: Instant::now(),
        }
    }

    pub fn now_us(&self) -> u64 {
        self.start.elapsed().as_micros() as u64
    }
}

impl Default for SessionClock {
    fn default() -> Self {
        Self::start()
    }
}
