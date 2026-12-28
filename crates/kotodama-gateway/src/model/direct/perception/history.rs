//! Sampled appearances and unsent changes. The local JPEG history is
//! independent of the one-shot text hints and shares their reset boundary.

use super::{
    keyframes::{Keyframes, Sample},
    tiles::{Change, Extent, Grid},
    Stamp, VideoFrame, BRIEF, RECALL, STALE,
};
use std::{collections::VecDeque, sync::Arc, time::Duration};

const MAX_VIEWS: usize = 6;
const MAX_EVENTS: usize = 2;
const FRESH_MOTION: Duration = Duration::from_millis(400);
const MAX_MOTION_GUARD: Duration = Duration::from_millis(750);

struct Departed {
    grid: Arc<Grid>,
    left: Stamp,
    continuous: bool,
    anchor: bool,
    local: Option<&'static str>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Event {
    Changed(Change),
    Returned(Option<&'static str>),
    Transient(&'static str),
}

impl Event {
    // Only a closed vocabulary and a coarse grid location reach the model.
    fn append(self, text: &mut String) {
        match self {
            Self::Changed(change) => {
                match change.extent {
                    Extent::View => {
                        text.push_str(" The overall view changed.");
                        return;
                    }
                    Extent::Window => text.push_str(" A window-sized area changed at the "),
                    Extent::Local => text.push_str(" A region changed at the "),
                }
                text.push_str(change.location);
                text.push('.');
            }
            Self::Returned(location) => {
                text.push_str(" An earlier view reappeared");
                if let Some(at) = location {
                    text.push_str(" after a change at the ");
                    text.push_str(at);
                }
                text.push('.');
            }
            Self::Transient(location) => {
                text.push_str(" A brief change at the ");
                text.push_str(location);
                text.push_str(" reverted (possible pop-up).");
            }
        }
    }
}

#[derive(Default)]
enum State {
    #[default]
    Unknown,
    Changing,
    Similar,
    Stable,
}

#[derive(Default)]
pub(super) struct History {
    last: Option<(Stamp, Arc<Grid>)>,
    image: Option<Sample>,
    keyframes: Keyframes,
    views: VecDeque<Departed>,
    events: VecDeque<(Stamp, Event)>,
    missed: Option<Stamp>,
    state: State,
    motion_start: Option<Stamp>,
}

impl History {
    pub(super) fn observe(&mut self, now: Stamp, grid: Grid, frame: Option<Arc<VideoFrame>>) {
        if self.sample().is_some_and(|last| now.discontinuity(last)) {
            *self = Self::default();
        }
        let grid = Arc::new(grid);
        let image = frame.map(|frame| Sample {
            at: now,
            grid: grid.clone(),
            frame,
            first_seq: now.seq,
        });
        let previous = std::mem::replace(&mut self.image, image);
        let Some((last, anchor)) = self.last.replace((now, grid.clone())) else {
            return;
        };
        self.keyframes.expire(now);
        let gap = now.seq != last.seq.wrapping_add(1);
        if gap {
            // This covers transport drops, mailbox overwrites and CPU limits.
            // Endpoint differences remain useful, continuity is unknown.
            self.missed = Some(now);
            for view in &mut self.views {
                view.continuous = false;
            }
        }
        self.views.retain(|v| now.since(v.left) <= RECALL);
        let Some(change) = grid.change(&anchor) else {
            self.state = if gap {
                State::Unknown
            } else if matches!(self.state, State::Similar | State::Stable)
                || now.since(last) >= Duration::from_millis(180)
            {
                State::Stable
            } else {
                State::Similar
            };
            self.motion_start = None;
            // Keep comparing against the start of a quiet run for gradual
            // fades, while each optional JPEG has its own exact grid.
            self.last = Some((now, anchor));
            if let (Some(image), Some(previous)) = (&mut self.image, previous) {
                image.first_seq = previous.first_seq;
            }
            return;
        };

        // A panel may grow, animate or update before it vanishes. Only call
        // it a possible pop-up if every intervening change was confined to
        // the same area, with no missing samples.
        let local = change.compact.then_some(change.location);
        for view in &mut self.views {
            if view.local != local {
                view.local = None;
            }
        }
        let matched = self
            .views
            .iter()
            .rposition(|v| grid.resembles(&v.grid))
            .and_then(|index| self.views.remove(index));
        // A dropped sample invalidates the wording of a transient hint.
        // The actual intermediate JPEG can still be useful for a local return.
        let brief = matched
            .as_ref()
            .filter(|view| view.local.is_some() && now.since(view.left) <= BRIEF)
            .map(|view| view.left);
        let event = match matched {
            Some(view) if view.continuous && brief.is_some() => Event::Transient(change.location),
            Some(_) => Event::Returned((change.extent != Extent::View).then_some(change.location)),
            None => Event::Changed(change),
        };
        if let Some(previous) = previous {
            self.keyframes.depart(previous, now, brief, &grid);
        }
        self.record(now, event);
        // A burst of transition frames should not evict the initial view or
        // a settled screen that the user may be navigating back to.
        if self.views.len() == MAX_VIEWS {
            let oldest = self.views.iter().position(|v| !v.anchor).unwrap_or(0);
            self.views.remove(oldest);
        }
        self.views.push_back(Departed {
            grid: anchor,
            left: now,
            continuous: !gap,
            anchor: !matches!(self.state, State::Changing),
            local,
        });
        self.state = if gap { State::Unknown } else { State::Changing };
        if !gap && change.substantial {
            self.motion_start.get_or_insert(now);
        } else {
            self.motion_start = None;
        }
    }

    fn record(&mut self, now: Stamp, event: Event) {
        // Merge a pop-up with its opening change. Keep a transient or return
        // visible through a later burst of ordinary animation.
        if let Some((_, last)) = self.events.back() {
            if *last == event
                || matches!(
                    (last, event),
                    (Event::Changed(c), Event::Transient(at)) if c.location == at
                )
            {
                self.events.pop_back();
            }
        }
        if self.events.len() == MAX_EVENTS {
            let remove = self
                .events
                .iter()
                .position(|(_, e)| matches!(e, Event::Changed(_)))
                .unwrap_or(0);
            self.events.remove(remove);
        }
        self.events.push_back((now, event));
    }

    pub(super) fn sample(&self) -> Option<Stamp> {
        self.last.as_ref().map(|(stamp, _)| *stamp)
    }

    pub(super) fn recall(&self, now: Stamp, frame: &VideoFrame) -> Option<Arc<VideoFrame>> {
        self.keyframes.recall(now, frame, self.image.as_ref()?)
    }

    pub(super) fn unsettled(&self, current: Stamp) -> bool {
        self.sample().is_some_and(|sample| {
            sample.seq == current.seq
                && sample.ts_us == current.ts_us
                && sample.arrived.elapsed() <= FRESH_MOTION
                && self
                    .motion_start
                    .is_some_and(|start| current.since(start) <= MAX_MOTION_GUARD)
        })
    }

    pub(super) fn hint(&mut self, current: Stamp) -> Option<String> {
        let sample = self.sample()?;
        if current.discontinuity(sample) || sample.arrived.elapsed() > STALE {
            return None;
        }
        let exact = sample.seq == current.seq && sample.ts_us == current.ts_us;
        let mut text = String::new();
        for (at, event) in self.events.drain(..) {
            if current.since(at) <= RECALL {
                event.append(&mut text);
            }
        }
        if exact {
            match self.state {
                State::Changing if sample.arrived.elapsed() <= FRESH_MOTION => {
                    text.push_str(" The view may still be changing.");
                }
                State::Stable => text.push_str(" Recent samples look stable."),
                State::Similar => text.push_str(" The last two samples look similar."),
                _ => {}
            }
        }
        // A request often immediately follows arrival of a new frame. Report
        // quiet preceding samples without claiming that this image is stable.
        if !exact
            && current.seq == sample.seq.wrapping_add(1)
            && matches!(self.state, State::Similar | State::Stable)
        {
            text.push_str(" The preceding samples looked similar.");
        }
        if self
            .missed
            .take()
            .is_some_and(|at| current.since(at) <= RECALL)
        {
            text.push_str(" Some frames were skipped.");
        }
        if text.is_empty() {
            return None;
        }
        let prefix = if exact {
            "\nRecent screen observations."
        } else {
            "\nScreen samples before this image."
        };
        Some(format!(
            "{prefix}{text} Verify targets and outcomes on the current image."
        ))
    }
}
