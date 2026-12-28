//! Bounded, read-only navigation. Only a complete user command supplies steps.
//! A normal parsed Reply can witness the first one, never add another one.
//!
//! The session owns dispatch, strict frame/revision checks and cancellation.
//! Only offer a standalone, non-list, non-teaching goal without standing rules.
//! Run start/next on a blocking worker. Before *every* dispatch, including the
//! first, recheck the exact source, expiry and interrupt and use strict_frame.
//! Drop pending work on review, barge-in, timeout or any failed check. Only a
//! complete, stable correction may edit an acknowledged suffix. Never restart
//! a plan after fallback. Done also requires observing the final transition.

mod command;
mod screen;
mod settle;
#[cfg(test)]
mod tests;

use std::{collections::VecDeque, sync::Arc, time::Duration};

use kotodama_proto::{
    Action, ActionResult, ActionStatus, MouseButton, ScrollDirection, VideoFrame,
};
use tokio::time::Instant;

use super::{at_least, context, Reply};
use screen::Screen;
pub(super) use settle::{Receipt, Stamp};

// Bound the parser and local history independently of the session's action
// budget. Only check_step_limit can grant a continuation window.
const MAX_STEPS: usize = 192;
const MAX_LIFETIME: Duration = Duration::from_secs(600);
const STEP_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Turn {
    Forward,
    Back,
}

impl Turn {
    fn label(text: &str) -> Option<Self> {
        match text {
            "下一页" | "下一頁" | "next page" => Some(Self::Forward),
            "上一页" | "上一頁" | "previous page" | "prev page" => Some(Self::Back),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum Step {
    Scroll(ScrollDirection),
    // An explicit name always requires that literal label, even for pagination.
    Click(String),
    // "Turn three pages" grants only an unambiguous directional page control.
    Page(Turn),
}

impl Step {
    fn turn(&self) -> Option<Turn> {
        match self {
            Self::Page(turn) => Some(*turn),
            Self::Click(label) => Turn::label(label),
            Self::Scroll(_) => None,
        }
    }

    fn matches_label(&self, text: &str) -> bool {
        match self {
            Self::Page(turn) => Turn::label(text) == Some(*turn),
            Self::Click(name) => name == text,
            Self::Scroll(_) => false,
        }
    }
}

pub(super) struct Plan {
    steps: VecDeque<Step>,
}

#[derive(Clone)]
pub(super) struct Pending {
    last: Step,
    rest: VecDeque<Step>,
    before: Arc<Screen>,
    // Keep only bounded fingerprints and user labels beyond the last frame.
    seen: Vec<(u64, u64)>,
    clicked: Vec<String>,
    amount: u32,
    deadline: Instant,
    expires: Instant,
    ack: Option<Receipt>,
}

// The session already boxes the entire verified result for transport.
// Keeping the two values together also prevents orphaned pending steps.
#[allow(clippy::large_enum_variant)]
pub(super) enum Next {
    Step { reply: Reply, pending: Pending },
    Done,
}

impl Plan {
    pub fn parse(goal: &str) -> Option<Self> {
        let steps = command::steps(goal)?;
        (steps.len() >= 2).then_some(Self { steps })
    }

    // Start cold Vision while the model is looking at the very same image.
    // This worker only recognizes text. It holds the shared permit until the
    // native call returns, even if the model fails or the plan is cancelled.
    pub fn prepare(self, source: Arc<VideoFrame>) -> impl FnOnce(&Reply) -> Option<Pending> {
        let scan = Screen::scan(&source);
        move |reply| {
            // A preview may have owned the slot, so try once more if needed.
            // Both paths have the same timeout and neither waits on shutdown.
            self.start_with(reply, &source, |_| {
                scan.or_else(|| Screen::scan(&source))?
                    .recv_timeout(STEP_TIMEOUT)
                    .ok()?
            })
        }
    }

    fn start_with(
        mut self,
        reply: &Reply,
        source: &VideoFrame,
        read: impl FnOnce(&VideoFrame) -> Option<Screen>,
    ) -> Option<Pending> {
        let now = Instant::now();
        let first = self.steps.pop_front()?;
        let intent = reply.intent.as_deref()?;
        if reply.silent
            || !reply.annotations.is_empty()
            || crate::safety::review_intent(intent)
            || !command::caption(&first, &reply.text)
        {
            return None;
        }
        let action = reply.action.as_ref()?;
        let amount = match (&first, action) {
            (
                Step::Scroll(dir),
                Action::Scroll {
                    direction, amount, ..
                },
            ) if direction == dir
                && (1..=8).contains(amount)
                && (matches!(intent, "scroll" | "navigate" | "scroll_page")
                    || matches!(
                        (intent, dir),
                        ("scroll_down", ScrollDirection::Down) | ("scroll_up", ScrollDirection::Up)
                    )) =>
            {
                *amount
            }
            (
                Step::Click(_) | Step::Page(_),
                Action::Click {
                    at: Some(_),
                    button: MouseButton::Left,
                    count: 1,
                    modifiers,
                },
            ) if modifiers.is_empty() && command::click_intent(&first, intent) => 3,
            _ => return None,
        };
        let before = read(source)?;
        if !before.witness(&first, action) || now.elapsed() >= STEP_TIMEOUT {
            return None;
        }
        let started = Instant::now();
        let lifetime = (STEP_TIMEOUT * (1 + self.steps.len() as u32)).min(MAX_LIFETIME);
        Some(Pending {
            deadline: started + lifetime,
            expires: started + STEP_TIMEOUT,
            last: first,
            rest: self.steps,
            seen: vec![(before.stamp.id, before.view_id())],
            clicked: Vec::new(),
            before: Arc::new(before),
            amount,
            ack: None,
        })
    }
}

impl Pending {
    pub fn edit_attempt(text: &str) -> bool {
        command::edit_attempt(text)
    }

    pub fn ready(&self) -> Option<Instant> {
        self.ack.as_ref().map(|ack| ack.ready)
    }

    pub fn expires(&self) -> Instant {
        self.expires
    }

    pub fn receipt(mut self, expected_id: &str, result: &ActionResult) -> Option<Self> {
        if self.ack.is_some() || result.action_id != expected_id {
            return None;
        }
        self.ack = Some(Receipt::new(self.before.stamp, result, self.expires)?);
        Some(self)
    }

    pub fn observe(&mut self, frame: &VideoFrame, arrived: Instant) {
        if let Some(ack) = &mut self.ack {
            ack.observe(self.before.stamp, frame, arrived, self.expires);
        }
    }

    pub fn editable(&self) -> bool {
        self.ack.as_ref().is_some_and(Receipt::valid)
            && Instant::now() < self.expires
            && !self.rest.is_empty()
    }

    /// Before recording a correction, disambiguate the privacy-sensitive
    /// “跳过” only for a unique, already authorized target. All other inputs
    /// remain subject to the original dialogue classification, verbatim.
    pub fn skip_correction(&self, text: &str) -> Option<String> {
        if !self.editable() {
            return None;
        }
        command::skip_correction(&self.rest, text)
    }

    pub fn revise(mut self, text: &str) -> Option<Self> {
        // Keep the receipt, deadlines and evidence. Even deleting the entire
        // suffix cannot turn an unverified last input into success.
        if !self.editable() {
            return None;
        }
        command::revise(&mut self.rest, text)?;
        if self.rest.iter().any(|step| {
            matches!(step, Step::Click(label) if step.turn().is_none()
                && (self.clicked.contains(label) || *step == self.last))
        }) {
            return None;
        }
        self.ack.as_mut()?.restart_observation(self.expires);
        Some(self)
    }

    pub fn next(self, fresh: &Arc<VideoFrame>) -> Option<Next> {
        let expires = self.expires;
        self.next_with(fresh, |_| {
            Screen::scan(fresh)?
                .recv_timeout(expires.saturating_duration_since(Instant::now()))
                .ok()?
        })
    }

    fn next_with(
        mut self,
        fresh: &VideoFrame,
        read: impl FnOnce(&VideoFrame) -> Option<Screen>,
    ) -> Option<Next> {
        let ack = self.ack.take()?;
        if Instant::now() >= self.expires || !ack.accepts(self.before.stamp, fresh) {
            return None;
        }
        let current = read(fresh)?;
        let view = current.view_id();
        if self
            .seen
            .iter()
            .any(|&(id, prior)| id == current.stamp.id || prior == view)
        {
            return None;
        }
        let progress = self.before.progress(&self.last, &current)?;
        if Instant::now() >= self.expires {
            return None;
        }
        let Some(step) = self.rest.pop_front() else {
            return Some(Next::Done);
        };
        let reply = current.propose(&step, &self.before, self.amount, progress)?;
        if self.last.turn().is_none() {
            if let Step::Click(label) = self.last {
                self.clicked.push(label);
            }
        }
        self.seen.push((current.stamp.id, view));
        self.before = Arc::new(current);
        self.last = step;
        self.expires = self.deadline.min(Instant::now() + STEP_TIMEOUT);
        Some(Next::Step {
            reply,
            pending: self,
        })
    }
}
