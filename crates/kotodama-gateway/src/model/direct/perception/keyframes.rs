//! Only the worker's current sample and a small set of departed views hold
//! JPEGs. Keep the original packets, never a re-encode or decoded RGB image.

use super::{tiles::Grid, Stamp, VideoFrame, BRIEF, RECALL};
use std::{collections::VecDeque, sync::Arc, time::Duration};

const MAX_FRAMES: usize = 6;
const MAX_BYTES: usize = 8 * 1024 * 1024;
const SLOW_PERIOD: Duration = Duration::from_millis(400);

pub(super) struct Sample {
    pub at: Stamp,
    pub grid: Arc<Grid>,
    pub frame: Arc<VideoFrame>,
    pub first_seq: u32,
}

impl Sample {
    fn repeated(&self) -> bool {
        self.first_seq != self.at.seq
    }

    fn eligible(&self, now: Stamp) -> bool {
        self.at.size == now.size
            && matches!(now.seq.wrapping_sub(self.at.seq), 1..=0x7fff_ffff)
            && self.at.ts_us <= now.ts_us
            && now.since(self.at) <= RECALL
            && self.at.arrived.elapsed() <= RECALL
    }

    // At low capture rates a single sample may span the entire appearance.
    // Never infer a slow capture rate from missing packets.
    fn slow(&self, now: Stamp) -> bool {
        now.seq == self.at.seq.wrapping_add(1) && now.since(self.at) >= SLOW_PERIOD
    }
}

struct Keyframe {
    sample: Sample,
    left: Stamp,
    transient: bool,
}

#[derive(Default)]
pub(super) struct Keyframes {
    entries: VecDeque<Keyframe>,
}

impl Keyframes {
    pub(super) fn expire(&mut self, now: Stamp) {
        self.entries.retain(|entry| entry.sample.eligible(now));
    }

    pub(super) fn depart(
        &mut self,
        previous: Sample,
        now: Stamp,
        brief: Option<Stamp>,
        current: &Grid,
    ) {
        // In A -> panel -> A -> panel, the intervening background is not
        // another pop-up. It can still qualify as an ordinary settled view.
        let brief = brief.filter(|opened| {
            !self
                .entries
                .iter()
                .any(|entry| entry.transient && entry.left.seq == opened.seq)
        });
        if !previous.repeated() {
            if let Some(opened) = brief {
                // Prefer a settled panel over a single frame of its closing
                // animation. Never reach back before this opening.
                if let Some(panel) = self.entries.iter_mut().rev().find(|entry| {
                    entry.sample.at.seq.wrapping_sub(opened.seq) < 0x8000_0000
                        && current
                            .change(&entry.sample.grid)
                            .is_some_and(|c| c.compact)
                }) {
                    panel.transient = true;
                    return;
                }
            } else if !previous.slow(now) {
                return;
            }
        }
        let transient = brief.is_some();
        if !current
            .change(&previous.grid)
            .is_some_and(|c| c.substantial || c.compact)
        {
            return;
        }
        self.entries
            .retain(|entry| !previous.grid.resembles(&entry.sample.grid));
        self.entries.push_back(Keyframe {
            sample: previous,
            left: now,
            transient,
        });

        // A small JPEG may still own a large allocation. Charge capacity,
        // including the new entry, and evict ordinary views before pop-ups.
        while self.entries.len() > MAX_FRAMES
            || self
                .entries
                .iter()
                .map(|entry| entry.sample.frame.jpeg.capacity())
                .sum::<usize>()
                > MAX_BYTES
        {
            let oldest = self
                .entries
                .iter()
                .position(|entry| !entry.transient)
                .unwrap_or(0);
            self.entries.remove(oldest);
        }
    }

    pub(super) fn recall(
        &self,
        now: Stamp,
        frame: &VideoFrame,
        last: &Sample,
    ) -> Option<Arc<VideoFrame>> {
        if now.discontinuity(last.at) {
            return None;
        }
        // The latest packet may still be in the mailbox. Only reuse a grid
        // for identical JPEG bytes. A new sequence number alone proves
        // neither that a panel closed nor that a screen actually changed.
        let mut fallback = None;
        let grid = if last.frame.jpeg == frame.jpeg {
            &last.grid
        } else {
            if !last.eligible(now) {
                return None;
            }
            let known = self.entries.iter().rev().find(|entry| {
                entry.sample.eligible(now) && entry.sample.frame.jpeg == frame.jpeg
            })?;
            if let Some(change) = known.sample.grid.change(&last.grid) {
                // Only infer a direct return while the worker is behind.
                // Unrelated intervening views can also end near this grid.
                if !known.transient
                    && known.left.seq == last.first_seq
                    && change.compact
                    && now.since(known.left) <= BRIEF
                {
                    return Some(last.frame.clone());
                }
                if change.substantial && (last.repeated() || last.slow(now)) {
                    fallback = Some(&last.frame);
                }
            }
            &known.sample.grid
        };

        for entry in self.entries.iter().rev() {
            if (!entry.transient && fallback.is_some()) || !entry.sample.eligible(now) {
                continue;
            }
            let Some(change) = grid.change(&entry.sample.grid) else {
                continue;
            };
            if entry.transient && (change.compact || change.substantial) {
                return Some(entry.sample.frame.clone());
            }
            if change.substantial {
                fallback = Some(&entry.sample.frame);
            }
        }
        fallback.cloned()
    }
}
