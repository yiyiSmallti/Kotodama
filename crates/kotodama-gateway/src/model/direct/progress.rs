//! Per-task counters and a local guard for repeated clicks. Only the counters
//! are sent to the provider. No screenshots, model prose or input values here.

use std::collections::BTreeMap;
use std::hash::{DefaultHasher, Hash, Hasher};

use kotodama_proto::{Action, ActionStatus, MouseButton, Point, VideoFrame};
use serde::Serialize;

use super::Dialogue;

#[derive(Default, Serialize)]
pub(super) struct Milestone {
    done: u32,
    unknown: u32,
    last_step: u32,
}

#[derive(Clone)]
struct Click {
    at: Point,
    button: MouseButton,
    count: u32,
    modifiers: Vec<String>,
}

impl Click {
    fn same_target(&self, other: &Self) -> bool {
        const JITTER_PX: u32 = 2;
        self.at.x.abs_diff(other.at.x) <= JITTER_PX
            && self.at.y.abs_diff(other.at.y) <= JITTER_PX
            && self.button == other.button
            && self.count == other.count
            && self.modifiers == other.modifiers
    }
}

struct Pending {
    kind: &'static str,
    label: &'static str,
    click: Option<Click>,
}

// The destination is the next entry's source, or the current screen for
// the newest entry. Keep at most two round trips, entirely local.
struct Transition {
    from: u64,
    click: Click,
}

#[derive(Default)]
pub(super) struct Progress {
    pub(super) milestones: BTreeMap<&'static str, Milestone>,
    step: u32,
    // Some review aliases share the generic "click" milestone. The
    // aggregate alone does not establish a history of ordinary clicks.
    pub(super) guarded_click: bool,
    // A prior approval still protects the whole history. A read-only focus
    // check compares only the most recent click with the next proposal.
    pub(super) last_click_guarded: bool,
    // Set only from the receipt of a locally bound first step. This is
    // not a click milestone or permission to launch again.
    confirmed_open: bool,
    screen: Option<u64>,
    unchanged: bool,
    pending: Option<Pending>,
    repeated: Option<(Click, u8)>,
    completed_click: Option<Click>,
    transitions: Vec<Transition>,
}

impl Progress {
    // Completed and interrupted actions advance step, even without a milestone.
    pub(super) fn has_action_attempt(&self) -> bool {
        self.pending.is_some() || self.step != 0
    }

    // Fingerprint the image selected for inference, not the latest frame at
    // dispatch. Frame sequence and timestamps can change on an idle desktop.
    pub(super) fn observe(&mut self, image: &VideoFrame) {
        let mut hasher = DefaultHasher::new();
        (image.width, image.height, &image.jpeg).hash(&mut hasher);
        let screen = hasher.finish();
        let previous = self.screen.replace(screen);
        self.unchanged = previous == Some(screen);
        let completed = self.completed_click.take();
        if previous == Some(screen) {
            // A retry of inference is not a step. A click that left this
            // screen unchanged belongs to the separate same-screen guard.
            if completed.is_some() {
                self.transitions.clear();
            }
            return;
        }
        self.repeated = None;
        if let (Some(from), Some(click)) = (previous, completed) {
            if self.transitions.len() == 4 {
                self.transitions.remove(0);
            }
            self.transitions.push(Transition { from, click });
        } else {
            // A frame change with no completed click breaks the chain.
            self.transitions.clear();
        }
    }

    pub(super) fn repeated_screen_cycles(&self) -> u8 {
        // A single review (A-B-A) is normal. Warn on A-B-A-B, then require
        // matching clicks in both directions for two complete round trips.
        let [prefix @ .., a, b, again] = self.transitions.as_slice() else {
            return 0;
        };
        if a.from != again.from || self.screen != Some(b.from) || !a.click.same_target(&again.click)
        {
            return 0;
        }
        match prefix {
            [start] if start.from == b.from && start.click.same_target(&b.click) => 2,
            _ => 1,
        }
    }

    pub(super) fn unchanged_clicks(&self) -> u8 {
        self.repeated.as_ref().map_or(0, |(_, count)| *count)
    }
}

impl Dialogue {
    // Milestones exclude waits and pointer motion. Interrupted attempts
    // remain separate from completed inputs, including across a pause.
    pub(in super::super) fn tally(&self) -> (u32, u32) {
        self.progress
            .milestones
            .values()
            .fold((0u32, 0u32), |(done, unknown), entry| {
                (
                    done.saturating_add(entry.done),
                    unknown.saturating_add(entry.unknown),
                )
            })
    }

    // A general format error is eligible for a fresh observation only on
    // a run of ordinary, acknowledged clicks. Unknown outcomes, a different
    // input kind or a classified submission all break this condition.
    pub fn only_completed_clicks(&self) -> bool {
        let progress = &self.progress;
        progress.step > 0
            && !progress.guarded_click
            && progress.pending.is_none()
            && progress
                .milestones
                .get("click")
                .is_some_and(|entry| entry.done == progress.step && entry.unknown == 0)
    }

    pub fn same_screen(&self) -> bool {
        self.progress.unchanged
    }

    /// A focus ring or caret can change the pixels after a click. The
    /// unchanged-image guard cannot distinguish that from a page change.
    pub fn repeated_after_change(&self, action: &Action) -> bool {
        let Action::Click {
            at: Some(at),
            button: MouseButton::Left,
            count: 1,
            modifiers,
        } = action
        else {
            return false;
        };
        let p = &self.progress;
        modifiers.is_empty()
            && !p.unchanged
            && !p.last_click_guarded
            && p.transitions.last().is_some_and(|last| {
                last.click.same_target(&Click {
                    at: *at,
                    button: MouseButton::Left,
                    count: 1,
                    modifiers: vec![],
                })
            })
    }

    pub fn navigation_receipt(&mut self, opening: bool, acknowledged: bool) {
        self.progress.confirmed_open = acknowledged && (self.progress.confirmed_open || opening);
    }

    // A local launch may precede an ordinary sequence of clicks. Only use
    // this for fresh observation, never for a selection or step extension.
    pub fn after_local_open(&self) -> bool {
        let p = &self.progress;
        p.confirmed_open
            && !p.guarded_click
            && p.pending.is_none()
            && p.milestones
                .get("launch_app")
                .is_some_and(|e| e.last_step == 1 && e.done == 1 && e.unknown == 0)
            && (p.step == 1
                || p.milestones
                    .get("click")
                    .is_some_and(|e| e.done == p.step - 1 && e.unknown == 0))
            && self.standalone_request()
            && self.checks_progressed()
            && p.repeated_screen_cycles() == 0
    }

    /// Policy can require a human review even for a benign-looking
    /// click, for example when it is inside a protected region.
    pub fn reviewed_click(&mut self) {
        self.progress.guarded_click = true;
        self.progress.last_click_guarded = true;
    }

    /// After validation, before emitting any part of an actionable reply.
    pub fn before_action(&mut self, action: &Action, intent: &str) -> Result<(), &'static str> {
        let click = match action {
            Action::Click {
                at: Some(at),
                button,
                count,
                modifiers,
            } => Some(Click {
                at: *at,
                button: *button,
                count: *count,
                modifiers: modifiers.clone(),
            }),
            _ => None,
        };
        if let (Some(next), Some((first, n))) = (&click, &self.progress.repeated) {
            if *n >= 2 && first.same_target(next) {
                return Err("画面未变，已停止重复点击。请检查目标或说明下一步。 Stopped repeated clicks on an unchanged screen.");
            }
        }
        if let (Some(next), Some(start)) = (&click, self.progress.transitions.first()) {
            if self.progress.repeated_screen_cycles() == 2 && start.click.same_target(next) {
                return Err("已在相同的两个页面间往返两次，已停止重复切页。请说明下一步。 Stopped repeated page switching. What should I do next?");
            }
        }
        // Model-supplied intent is untrusted. Aggregate only fixed categories,
        // never store arbitrary strings, key combos or the text being typed.
        let kind = action.kind();
        let label = match (action, intent) {
            (Action::Click { .. } | Action::Key { .. }, "send_message") => "send_message",
            (Action::Click { .. } | Action::Key { .. }, "permanent_delete") => "permanent_delete",
            (Action::Click { .. } | Action::Key { .. }, "purchase") => "purchase",
            (Action::Click { .. } | Action::Key { .. }, "submit_form") => "submit_form",
            (Action::Click { .. } | Action::Key { .. }, "share") => "share",
            _ => kind,
        };
        if matches!(action, Action::Click { .. }) {
            self.progress.last_click_guarded = crate::safety::review_intent(intent)
                || !matches!(&click, Some(c) if c.button == MouseButton::Left && c.count == 1 && c.modifiers.is_empty());
            self.progress.guarded_click |= self.progress.last_click_guarded;
        }
        self.progress.pending = Some(Pending { kind, label, click });
        Ok(())
    }

    /// Consume once, only for the matching dispatch. None means interrupted
    /// with an unknown outcome, not a successful input.
    pub fn action_result(&mut self, status: Option<ActionStatus>) {
        let progress = &mut self.progress;
        let Some(pending) = progress.pending.take() else {
            return;
        };
        progress.completed_click = pending
            .click
            .as_ref()
            .filter(|_| status == Some(ActionStatus::Done))
            .cloned();
        if progress.completed_click.is_none() {
            progress.transitions.clear();
        }
        if !matches!(status, Some(ActionStatus::Done) | None) {
            return;
        }
        progress.step = progress.step.saturating_add(1);
        if matches!(pending.kind, "wait" | "mouse_move") {
            return;
        }
        let entry = progress.milestones.entry(pending.label).or_default();
        entry.last_step = progress.step;
        if status.is_none() {
            entry.unknown = entry.unknown.saturating_add(1);
            return;
        }
        entry.done = entry.done.saturating_add(1);
        // Anchor the tolerance to the first completed click. Comparing only
        // adjacent points would let small offsets drift onto another control.
        progress.repeated = match (progress.repeated.take(), pending.click) {
            (Some((first, n)), Some(next)) if first.same_target(&next) => {
                Some((first, n.saturating_add(1)))
            }
            (_, Some(next)) => Some((next, 1)),
            (_, None) => None,
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tally_counts_completed_and_unknown_inputs_once_across_categories() {
        let mut dialogue = Dialogue::default();
        assert_eq!(dialogue.tally(), (0, 0));
        for (action, intent, status) in [
            (
                Action::Click {
                    at: Some(Point::new(5, 5)),
                    button: MouseButton::Left,
                    count: 1,
                    modifiers: vec![],
                },
                "select_item",
                Some(ActionStatus::Done),
            ),
            (
                Action::Key {
                    combo: "tab".into(),
                    repeat: 1,
                },
                "next_field",
                None,
            ),
            (
                Action::TypeText { text: "oak".into() },
                "fill_field",
                Some(ActionStatus::Done),
            ),
            (
                Action::Key {
                    combo: "return".into(),
                    repeat: 1,
                },
                "submit_form",
                None,
            ),
            (
                Action::Wait { duration_ms: 10 },
                "wait",
                Some(ActionStatus::Done),
            ),
            (
                Action::MouseMove {
                    to: Point::new(3, 4),
                },
                "mouse_move",
                None,
            ),
            (
                Action::Key {
                    combo: "tab".into(),
                    repeat: 1,
                },
                "next_field",
                Some(ActionStatus::Stale),
            ),
        ] {
            dialogue.before_action(&action, intent).unwrap();
            dialogue.action_result(status);
            dialogue.action_result(status);
        }
        assert_eq!(dialogue.tally(), (2, 2));
        dialogue.clear();
        assert_eq!(dialogue.tally(), (0, 0));
    }
}
