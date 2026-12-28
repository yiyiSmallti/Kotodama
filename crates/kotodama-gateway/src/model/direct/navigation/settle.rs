//! Share the receipt and stability rules between navigation and selection.
//! The client sends a forced image after an action, but may suppress identical
//! images for a full second. Wait for a quiet interval on the changed image or
//! a confirming capture, while keeping the session free to handle barge-in.
use super::{at_least, ActionResult, ActionStatus, Duration, Instant, VideoFrame};
use std::hash::{DefaultHasher, Hash, Hasher};

// Speech onset needs 60 ms, plus two 20 ms input packets. It runs concurrently
// with capture, settling and optional page recognition.
const INTERRUPT_FLOOR: Duration = Duration::from_millis(100);
const QUIET: Duration = Duration::from_millis(110);
const CONFIRM: Duration = Duration::from_millis(40);
const MAX_CHANGES: usize = 24;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Stamp {
    pub seq: u32,
    pub ts_us: u64,
    pub id: u64,
    size: (u16, u16),
}

impl Stamp {
    pub fn of(frame: &VideoFrame) -> Self {
        let mut hash = DefaultHasher::new();
        frame.jpeg.hash(&mut hash);
        Self {
            seq: frame.seq,
            ts_us: frame.ts_us,
            id: hash.finish(),
            size: (frame.width, frame.height),
        }
    }

    fn newer(self, frame: &VideoFrame) -> bool {
        self.size == (frame.width, frame.height)
            && frame.seq != self.seq
            && at_least(frame.seq, self.seq)
            && frame.ts_us > self.ts_us
    }
}

#[derive(Clone)]
pub struct Receipt {
    pub seq: u32,
    ts_us: u64,
    pub ready: Instant,
    earliest: Instant,
    sample: Option<(Stamp, Instant)>,
    changes: Vec<u64>,
    invalid: bool,
}

impl Receipt {
    pub fn new(before: Stamp, result: &ActionResult, expires: Instant) -> Option<Self> {
        let seq = result.after_frame_seq?;
        if result.action_id.trim().is_empty()
            || result.status != ActionStatus::Done
            || result.error.is_some()
            || seq == before.seq
            || !at_least(seq, before.seq)
            || result.ts_us <= before.ts_us
        {
            return None;
        }
        let earliest = Instant::now() + INTERRUPT_FLOOR;
        (earliest < expires).then_some(Self {
            seq,
            ts_us: result.ts_us,
            earliest,
            ready: expires,
            sample: None,
            changes: Vec::new(),
            invalid: false,
        })
    }

    pub fn restart_observation(&mut self, expires: Instant) {
        // A correction invalidates the sample, not the receipt or step clock.
        self.sample = None;
        self.ready = expires;
        self.changes.clear();
    }

    pub fn observe(
        &mut self,
        before: Stamp,
        frame: &VideoFrame,
        arrived: Instant,
        expires: Instant,
    ) {
        if self.invalid || Instant::now() >= expires || !at_least(frame.seq, self.seq) {
            return;
        }
        if self.sample.is_some_and(|(last, _)| last.seq == frame.seq) {
            return;
        }
        if !before.newer(frame)
            || frame.ts_us <= self.ts_us
            || self.sample.is_some_and(|(last, _)| !last.newer(frame))
        {
            self.reject();
            return;
        }
        let next = Stamp::of(frame);
        if next.id == before.id && self.changes.is_empty() {
            // The forced refresh can precede the application update. This
            // does not consume a step, renew the deadline or start a timer.
            self.sample = Some((next, arrived));
            return;
        }
        if let Some((last, since)) = self.sample {
            if last.id == next.id {
                self.sample = Some((next, since));
                if arrived.saturating_duration_since(since) >= CONFIRM {
                    self.ready = self.ready.min(self.earliest.max(arrived + CONFIRM));
                }
                return;
            }
        }
        if next.id == before.id
            || self.changes.contains(&next.id)
            || self.changes.len() >= MAX_CHANGES
        {
            self.reject();
            return;
        }
        self.changes.push(next.id);
        self.sample = Some((next, arrived));
        self.ready = self.earliest.max(arrived + QUIET).min(expires);
    }

    fn reject(&mut self) {
        self.invalid = true;
        self.ready = Instant::now();
    }

    pub fn valid(&self) -> bool {
        !self.invalid
    }

    // Recheck the exact settled content on the worker. In particular, a new
    // image may have overtaken the quiet timer in the latest-only mailbox.
    pub fn accepts(&self, before: Stamp, frame: &VideoFrame) -> bool {
        if self.invalid
            || Instant::now() < self.ready
            || !before.newer(frame)
            || !at_least(frame.seq, self.seq)
            || frame.ts_us <= self.ts_us
        {
            return false;
        }
        let next = Stamp::of(frame);
        next.id != before.id
            && self
                .sample
                .is_some_and(|(last, _)| last.id == next.id && (last == next || last.newer(frame)))
    }
}
