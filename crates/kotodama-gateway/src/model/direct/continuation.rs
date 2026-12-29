//! A completed window can earn one more window, never a stockpile.
//! Mixed tasks and rolling renewals also require local visual evidence.
//! The session owns the action count, pauses and explicit user resumes.
//! This module cannot reset that count, resume a task or emit an action.

mod browsing;
#[cfg(test)]
mod browsing_tests;
mod evidence;
mod mixed;

use std::{
    collections::HashSet,
    hash::{DefaultHasher, Hash, Hasher},
};

use kotodama_proto::{Action, ModelSpeed, MouseButton, Point};

use super::{
    at_least, context, ActionResult, ActionStatus, Interruption, Outcome, Phase, Session,
    VideoFrame, FRAME_TIMEOUT, MAX_STEPS, STEP_LIMIT,
};

// The original, finite list policy can still operate when optional local
// analysis is unavailable. It cannot grant any rolling renewals.
const BASIC_EXTENSIONS: u32 = 2;

#[derive(Default)]
pub(super) struct Continuation {
    revision: u64,
    stage: Stage,
    // Preserve exact cycle detection across every renewal.
    // Do not put images, labels, input values or model counters in the ledger.
    sources: HashSet<u64>,
    trail: Option<browsing::Trail>,
    windows: u32,
    task: Task,
    // Resetting in-flight work (including a review) invalidates automatic
    // extension for this task even across a manual pause. No action or
    // allowance survives. A new goal starts with an empty ledger.
    revoked: Option<u64>,
}

// Pick one policy on the first observation. In particular, a failed or
// incomplete checkbox verification cannot fall back to the browsing policy.
enum Task {
    List(List),
    Browse(mixed::Workflow),
}

impl Default for Task {
    fn default() -> Self {
        Self::List(List::default())
    }
}

#[derive(Default)]
struct List {
    selected: bool,
    last_pick: Option<Point>,
    first_target: Option<Point>,
    varied_targets: bool,
    saved_draft: bool,
}

#[derive(Default)]
enum Stage {
    #[default]
    Off,
    Ready {
        frame: u32,
        screen: u64,
        needs_pick: bool,
    },
    Acting {
        frame: u32,
        kind: &'static str,
        last_seen: u32,
    },
    Receipt {
        after: u32,
        needs_pick: bool,
    },
}

fn fingerprint(value: impl Hash) -> u64 {
    let mut hash = DefaultHasher::new();
    value.hash(&mut hash);
    hash.finish()
}

fn screen_id(image: &VideoFrame) -> u64 {
    fingerprint((image.width, image.height, &image.jpeg))
}

impl Session {
    pub(super) fn reset_continuation(&mut self) {
        let revoked = if !(self.continuing || self.resumable) || !self.dialogue.can_resume() {
            None
        } else if matches!(self.phase, Phase::Acting { .. }) {
            Some(fingerprint(self.dialogue.latest_request()))
        } else {
            self.continuation.revoked
        };
        self.continuation = Continuation {
            revoked,
            ..Default::default()
        };
    }

    pub(super) fn step_limit(&self) -> u32 {
        MAX_STEPS.saturating_mul(self.continuation.windows.saturating_add(1))
    }

    // Call only between check_step_limit and dispatch. A successful input
    // requires a quoted literal, a matched field and a fresh focus change
    // on the very image used for this decision.
    pub(super) fn verified_literal(&self, action: &Action) -> bool {
        let run = &self.continuation;
        self.eligible_browse()
            && self.revision == run.revision
            && run.sources.len() == self.steps as usize + 1
            && matches!((&self.phase, &run.stage),
                (Phase::Thinking(seq), Stage::Acting { frame, kind: "type_text", .. }) if seq == frame)
            && matches!(&run.task, Task::Browse(work) if work.literal_matches(self.dialogue.latest_request(), action))
    }

    // Keep the strict client-side freshness check through actual dispatch.
    pub(super) fn strict_continuation_step(&self) -> bool {
        let run = &self.continuation;
        self.strict_frame
            && self.revision == run.revision
            && matches!(run.stage, Stage::Acting { .. })
            && (run.windows > 0 || matches!(&run.task, Task::Browse(work) if work.mixed))
    }

    // Call after Reply::parse for a non-null action. Reply already validates
    // the envelope and values. The shared wire Action and Point types ignore
    // unknown members, so the original JSON is needed for this last check.
    pub(super) fn check_continuation_fields(&mut self, raw: &str) -> Outcome<()> {
        if !matches!(self.continuation.task, Task::Browse(_)) && self.steps < MAX_STEPS {
            return Ok(());
        }
        let reply = Self::checked_fields(raw)?;
        // Reply::parse supplies a missing intent from the action kind.
        // A default label or an attached mark cannot authorize typing or
        // a shortcut. Leave the ordinary first window's policy intact.
        if matches!(reply["action"]["type"].as_str(), Some("key" | "type_text"))
            && (reply["intent"].as_str().is_none_or(str::is_empty)
                || !reply["annotation"].is_null()
                || reply["annotations"]
                    .as_array()
                    .is_some_and(|a| !a.is_empty()))
        {
            self.reset_continuation();
        }
        Ok(())
    }

    pub(super) fn check_navigation_fields(raw: &str) -> Outcome<()> {
        Self::checked_fields(raw).map(|_| ())
    }

    fn checked_fields(raw: &str) -> Outcome<serde_json::Value> {
        use super::dialogue::{json_body, BAD_REPLY};
        let reply: serde_json::Value =
            serde_json::from_str(json_body(raw)?).map_err(|_| BAD_REPLY)?;
        let action = reply["action"].as_object().ok_or(BAD_REPLY)?;
        let keys: &[&str] = match action.get("type").and_then(|kind| kind.as_str()) {
            Some("click") => &["type", "at", "button", "count", "modifiers"],
            Some("scroll") => &["type", "at", "direction", "amount"],
            Some("key") => &["type", "combo", "repeat"],
            Some("type_text") => &["type", "text"],
            // Other action kinds can never earn or spend an extension.
            _ => return Ok(reply),
        };
        if action.keys().any(|k| !keys.contains(&k.as_str())) {
            return Err(BAD_REPLY);
        }
        if let Some(at) = action.get("at").filter(|v| !v.is_null()) {
            let point = at.as_object().ok_or(BAD_REPLY)?;
            if point.len() != 2 || !point.contains_key("x") || !point.contains_key("y") {
                return Err(BAD_REPLY);
            }
        }
        Ok(reply)
    }

    // A provider may put a caption into the intent, or return the caption
    // alone. Ask for a fresh decision, never authorize the old action or name.
    pub(super) fn malformed_view(&self, reply: &super::Reply) -> bool {
        let intent = reply.intent.as_deref().unwrap_or_default();
        matches!(self.continuation.task, Task::Browse(_))
            && matches!(
                self.continuation.stage,
                Stage::Ready {
                    needs_pick: false,
                    ..
                }
            )
            && self.continuation.revision == self.revision
            && self.steps < u32::MAX
            && self.eligible_browse()
            && !reply.silent
            && reply.annotations.is_empty()
            && !browsing::consequential(&reply.text)
            && match &reply.action {
                Some(action) => {
                    browsing::ordinary_input(action, "click")
                        && !browsing::ordinary_input(action, intent)
                        && !crate::safety::review_intent(intent)
                        && !browsing::consequential(intent)
                        && browsing::descriptive_view(intent)
                }
                None => {
                    self.steps >= 2
                        && self.continuation.sources.len() == self.steps as usize
                        && (intent.is_empty() || intent == "navigate")
                        && browsing::bare_view_caption(&reply.text)
                }
            }
    }

    fn active_continuation(&self) -> bool {
        self.continuing
            && !self.resumable
            && self.interruption == Interruption::None
            && self.deferred_speech.is_none()
            && !self.speech.speaking()
    }

    // The caller still owns all pause, failure, approval and budget gates.
    // This is only a veto. No rejected proposal survives a pause.
    pub(super) fn can_resume_step_limit(&self) -> bool {
        self.active_continuation()
            && !self.teaching
            && !self.dialogue.guidance
            && self.stale == 0
            && !self.revoked_continuation()
            && self.dialogue.can_resume()
            && !crate::safety::review_goal(&self.dialogue.latest_request().to_ascii_lowercase())
    }

    fn revoked_continuation(&self) -> bool {
        self.continuation
            .revoked
            .is_some_and(|key| key == fingerprint(self.dialogue.latest_request()))
    }

    fn eligible_list(&self) -> bool {
        self.active_continuation()
            && self.list_task()
            && (self.steps == 0 || self.dialogue.only_completed_clicks())
    }

    fn eligible_browse(&self) -> bool {
        self.flash
            && self.strict_frame
            && self.speed != ModelSpeed::Thorough
            && self.pending_checks.is_none()
            && self.dialogue.platform.eq_ignore_ascii_case("macos")
            && self.dialogue.standalone_request()
            && self.can_resume_step_limit()
            // A user input changes revision and revokes the ledger. Inspect
            // the original goal once, independently of its topic or length.
            && (self.steps != 0
                || (!self.single_click()
                    && !context::multiple_checks(self.dialogue.latest_request())
                    && !browsing::consequential(self.dialogue.latest_request())
                    && !browsing::fixed_coordinates(self.dialogue.latest_request())))
    }

    // Only a cost/latency hint. This does not opt the model into automatic
    // continuation, proactive input, or a different approval policy.
    pub(super) fn routine_navigation(&self) -> bool {
        self.strict_frame
            && !self.teaching
            && !self.correcting_reply
            && self.stale == 0
            && self.dialogue.navigation_request()
            && self.dialogue.can_recheck_format()
            && self.dialogue.checks_progressed()
            && !browsing::consequential(self.dialogue.latest_request())
    }

    // Only an image actually selected for inference can resolve a receipt.
    // A queued frame, a new timestamp or a model's progress report cannot.
    pub(super) fn observe_continuation(&mut self, image: &VideoFrame) {
        if self.revoked_continuation() {
            return;
        }
        let mut run = std::mem::take(&mut self.continuation);
        if self.steps != 0 && matches!(run.stage, Stage::Off) {
            return;
        }
        // request() has selected the fresh frame but has not yet called
        // Dialogue::request. Its unchanged-click counter still describes
        // the previous screen. Recheck list eligibility at dispatch, after
        // Progress::observe has consumed the new image.
        if !matches!(self.phase, Phase::NeedFrame(_))
            && !matches!(self.phase, Phase::Thinking(seq) if seq == image.seq)
        {
            return;
        }
        let needs_pick = if self.steps == 0 {
            let task = if self.eligible_list() {
                Task::List(List::default())
            } else if self.eligible_browse() {
                Task::Browse(Default::default())
            } else {
                return;
            };
            run = Continuation {
                revision: self.revision,
                task,
                trail: Some(Default::default()),
                ..Default::default()
            };
            false
        } else {
            if self.revision != run.revision || run.sources.len() != self.steps as usize {
                return;
            }
            match run.stage {
                Stage::Receipt { after, needs_pick } if at_least(image.seq, after) => needs_pick,
                // A rejected proposal may get one new inference, never another
                // credit. A discarded pending checkbox is still unresolved.
                Stage::Ready {
                    screen,
                    needs_pick: false,
                    ..
                } if self.correcting_reply && screen == screen_id(image) => false,
                _ => return,
            }
        };
        // A preference change or discarded frame can clear the pending
        // selection before the worker runs. A fresh group is not its proof.
        if needs_pick
            && !self
                .pending_checks
                .as_ref()
                .is_some_and(|p| p.has_more_checks())
        {
            return;
        }
        let screen = screen_id(image);
        if run.sources.contains(&screen) {
            // Includes no change and cycles of any length, across windows.
            return;
        }
        if let Some(trail) = &mut run.trail {
            let Some((source, arrived)) = &self.latest else {
                return;
            };
            if source.as_ref() != image
                || (self.steps != 0
                    && matches!(run.task, Task::Browse(_))
                    && !self.eligible_browse())
            {
                return;
            }
            trail.observe(source, *arrived);
        }
        run.stage = Stage::Ready {
            frame: image.seq,
            screen,
            needs_pick,
        };
        self.continuation = run;
    }

    // Called by Session::frame for accepted frames during inference. An
    // identical capture can keep the original decision fresh, but cannot
    // change the action's source sequence, add a step or prove progress.
    pub(super) fn refresh_continuation(&mut self, image: &VideoFrame) {
        let run = &mut self.continuation;
        let Stage::Ready { frame, screen, .. } = &run.stage else {
            return;
        };
        if !matches!(self.phase, Phase::Thinking(seq) if seq == *frame) {
            return;
        }
        if self.revision != run.revision || self.latest.is_none() || screen_id(image) != *screen {
            // Including A -> B -> A before the proposal was returned. The
            // legacy list still checks the final image and any pending row.
            if matches!(run.task, Task::List(_)) && run.windows <= BASIC_EXTENSIONS {
                run.trail = None;
            } else {
                self.reset_continuation();
            }
            return;
        }
        if let Some(trail) = &mut run.trail {
            trail.refresh(image, tokio::time::Instant::now());
        }
    }

    pub(super) fn record_continuation_result(&mut self, result: &ActionResult, frame: u32) {
        let run = &mut self.continuation;
        if matches!(run.stage, Stage::Off) {
            return;
        }
        let matched = matches!((&self.phase, &run.stage),
            (Phase::Acting { id, frame: seq, kind, .. }, Stage::Acting { frame: source, kind: expected, .. })
            if id == &result.action_id && *seq == frame && *source == frame && kind == expected)
            && run.revision == self.revision
            && run.sources.len() == self.steps as usize;
        if !matched {
            self.reset_continuation();
            return;
        }
        if result.status == ActionStatus::Stale
            && result.error.as_deref() == Some(kotodama_proto::ACTION_TARGET_BUSY)
        {
            // The executor explicitly reported no input. Lose the window,
            // never the spent step or the goal. A user can opt back in on a
            // new frame. A partial takeover, review or other stale result
            // must never take this path.
            *run = Continuation::default();
            return;
        }
        let after = result.after_frame_seq.filter(|&seq| {
            matches!(run.stage, Stage::Acting { last_seen, .. }
                if seq != last_seen && at_least(seq, last_seen))
                && seq != frame
                && at_least(seq, frame)
                && result.status == ActionStatus::Done
                && result.error.is_none()
                && match &run.task {
                    Task::List(_) => self.dialogue.only_completed_clicks(),
                    Task::Browse(_) => self.pending_checks.is_none() && self.dialogue.can_resume(),
                }
        });
        let Some(after) = after else {
            self.reset_continuation();
            return;
        };
        run.stage = Stage::Receipt {
            after,
            // The selection worker validates the final row or page turn
            // separately. Only remaining rows require another local pick.
            needs_pick: self
                .pending_checks
                .as_ref()
                .is_some_and(|p| p.has_more_checks()),
        };
    }

    // Called ahead of dialogue validation and any output. The first window is always
    // governed by the original policy. Extra windows remain conditional on
    // every action, even immediately after a boundary has been crossed.
    pub(super) fn check_step_limit(
        &mut self,
        frame: u32,
        action: &Action,
        intent: &str,
        text: &str,
        checkbox: bool,
    ) -> Outcome<()> {
        if !matches!(self.continuation.stage, Stage::Off)
            && (self.steps >= MAX_STEPS || matches!(self.continuation.task, Task::Browse(_)))
        {
            self.take_latest();
        }
        let browsing = matches!(self.continuation.task, Task::Browse(_));
        if !self.track_step(frame, action, intent, text, checkbox) {
            self.reset_continuation();
        }
        if self.steps >= self.step_limit() {
            // emit_reply returns before its normal privacy check on an error.
            // A sensitive or consequential rejected proposal must not turn
            // into a plain "continue" prompt via fail(STEP_LIMIT).
            if context::private(text)
                || context::private(intent)
                || matches!(action, Action::TypeText { .. })
                || crate::safety::review_intent(intent)
                || crate::safety::review_goal(&text.to_ascii_lowercase())
                || browsing
                    && (!browsing::ordinary_input(action, intent) || browsing::consequential(text))
            {
                self.dialogue.sensitive_step();
            }
            return Err(STEP_LIMIT);
        }
        Ok(())
    }

    fn track_step(
        &mut self,
        frame: u32,
        action: &Action,
        intent: &str,
        text: &str,
        checkbox: bool,
    ) -> bool {
        let Stage::Ready {
            frame: source,
            screen,
            needs_pick,
        } = self.continuation.stage
        else {
            return false;
        };
        if frame != source
            || !matches!(self.phase, Phase::Thinking(seq) if seq == frame)
            || self.continuation.revision != self.revision
            || self.continuation.sources.len() != self.steps as usize
            // With remaining candidates, checks::Pending::next must have
            // verified the pixel transition. A single-step fallback cannot
            // take the place of that verification.
            || needs_pick && !checkbox
            || (context::private(intent) && !mixed::typing(action, intent))
            || crate::safety::review_intent(intent)
            || context::private(text)
            || crate::safety::review_goal(&text.to_ascii_lowercase())
            || !self.latest.as_ref().is_some_and(|(latest, arrived)| {
                arrived.elapsed() < FRAME_TIMEOUT
                    && (latest.seq == frame || screen_id(latest) == screen)
            })
        {
            return false;
        }
        let limit = self.step_limit();
        let renew = self.steps == limit;
        if self.steps > limit || self.steps == u32::MAX {
            return false;
        }
        let eligible = match self.continuation.task {
            Task::List(_) => self.eligible_list(),
            Task::Browse(_) => !checkbox && !needs_pick && self.eligible_browse(),
        };
        if !eligible {
            return false;
        }
        let run = &mut self.continuation;
        let rolling = run.windows > BASIC_EXTENSIONS || renew && run.windows == BASIC_EXTENSIONS;
        let (target, may_change_page) = match &run.task {
            Task::List(list) => (list.last_pick, list.last_pick.is_none()),
            Task::Browse(work) => (work.target(), work.may_change_page()),
        };
        let last_seen = self.latest.as_ref().map_or(frame, |(last, _)| last.seq);
        let mixed = matches!(&run.task, Task::Browse(work) if work.mixed || !browsing::ordinary_input(action, intent));
        let change = run.trail.as_mut().and_then(|trail| {
            trail.advance(
                self.steps,
                target,
                may_change_page,
                last_seen,
                renew,
                rolling || mixed,
            )
        });
        let valid = match &mut run.task {
            Task::List(list) => {
                // A selection needs a change at the selected row. Losing
                // this evidence permanently removes the rolling path, even
                // if a later page is easy to recognize.
                if !change.is_some_and(|delta| target.is_none() || delta.on_target) {
                    run.trail = None;
                }
                (!rolling || run.trail.is_some())
                    && list.track(action, intent, self.dialogue.latest_request(), renew)
            }
            Task::Browse(work) => {
                !browsing::consequential(text)
                    && (!mixed || !mixed::sensitive_target(text))
                    && change.is_some_and(|delta| {
                        (!mixed || self.steps == 0 || delta.substantial)
                            && work.track(delta, action, intent, self.dialogue.latest_request())
                    })
            }
        };
        if !valid {
            return false;
        }
        if renew {
            run.windows += 1;
        }
        run.sources.insert(screen);
        run.stage = Stage::Acting {
            frame,
            kind: action.kind(),
            last_seen,
        };
        true
    }
}

impl List {
    fn track(&mut self, action: &Action, intent: &str, goal: &str, renew: bool) -> bool {
        let Action::Click {
            at: Some(at),
            button: MouseButton::Left,
            count: 1,
            modifiers,
        } = action
        else {
            return false;
        };
        if !modifiers.is_empty() || self.saved_draft {
            return false;
        }
        // Navigation alone is never enough to extend a checkbox task.
        let selection = matches!(
            intent,
            "select"
                | "select_item"
                | "select_option"
                | "select_checkbox"
                | "select_check_box"
                | "select_row"
                | "select_photo"
                | "select_image"
                | "check_item"
                | "check_box"
                | "check_checkbox"
                | "check_option"
                | "check_photo"
                | "tick_box"
                | "tick_checkbox"
        );
        let save = matches!(
            intent,
            "save_draft" | "save_local_draft" | "save_as_draft" | "save_as_local_draft"
        );
        if save {
            // Never extend a bare selection task to save something. A save
            // may be followed by a final readback, but no more automatic input.
            let goal = goal.to_ascii_lowercase();
            let mut words = goal.split(|c: char| !c.is_ascii_alphabetic());
            let save_draft = words.any(|word| word == "save") && words.any(|word| word == "draft");
            if !save_draft
                && !goal
                    .split_once("保存")
                    .is_some_and(|(_, tail)| tail.contains("草稿"))
            {
                return false;
            }
        } else if !selection && !page_navigation(intent) {
            return false;
        }
        if renew {
            if !self.selected || !self.varied_targets {
                return false;
            }
            *self = Self::default();
        }
        self.saved_draft = save;
        self.last_pick = selection.then_some(*at);
        let first = self.first_target.get_or_insert(*at);
        self.varied_targets |= first.x.abs_diff(at.x) > 2 || first.y.abs_diff(at.y) > 2;
        self.selected |= selection;
        true
    }
}

// Exact UI intents only. Never accept e.g. go_to_next_page_and_submit.
fn page_navigation(intent: &str) -> bool {
    matches!(
        intent,
        "navigate"
            | "next_page"
            | "go_next_page"
            | "go_to_next_page"
            | "navigate_next_page"
            | "navigate_to_next_page"
            | "navigate_next"
            | "click_next_page"
            | "open_next_page"
            | "advance_page"
            | "advance_to_next_page"
            | "move_to_next_page"
            | "turn_page"
            | "open_review"
            | "open_review_page"
            | "go_to_review"
            | "go_review"
            | "go_to_review_page"
            | "navigate_to_review"
            | "navigate_to_review_page"
            | "review"
            | "review_selection"
            | "review_album"
            | "check_album"
    )
}

#[cfg(test)]
mod tests {
    use super::super::{
        tests::{frame, session},
        ModelOutput, ModelSpeed, Request,
    };
    use super::*;
    use serde_json::Value;

    const GOAL: &str = "请帮我逐页勾选所有横版照片，竖版的都不要选，选完保存为本地草稿。";
    const PICK: &str = r#"{"intent":"select_item","action":{"type":"click","at":{"x":48,"y":52}}}"#;
    const NEXT: &str =
        r#"{"intent":"navigate","text":"下一步","action":{"type":"click","at":{"x":600,"y":400}}}"#;

    // Advance only a virtual clock while the model is in flight. Preserve
    // the actual source sequence even if later captures are byte-identical.
    pub(super) fn while_thinking<T>(f: impl AsyncFnOnce() -> T) -> T {
        tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .start_paused(true)
            .build()
            .unwrap()
            .block_on(f())
    }

    pub(super) fn vision(s: &mut Session, image: VideoFrame) -> String {
        s.frame(image);
        let Some(Request::Vision { user, .. }) = s.request() else {
            panic!("missing vision request after {} actions", s.steps);
        };
        user
    }

    fn start() -> Session {
        start_with(GOAL)
    }

    fn start_with(goal: &str) -> Session {
        let mut s = session();
        s.dialogue.instructions.clear();
        s.flash = true;
        s.strict_frame = true;
        s.typed(goal, None, &mut vec![]).unwrap();
        vision(&mut s, frame(1));
        assert!(s.list_task());
        s
    }

    pub(super) fn click(s: &mut Session, raw: &str) -> ActionResult {
        let mut out = vec![];
        s.complete(raw.into(), &mut out).unwrap();
        let Some(ModelOutput::Action {
            action_id,
            frame_seq: Some(seq),
            ..
        }) = out.pop()
        else {
            panic!("no action at step {}", s.steps);
        };
        assert!(!out
            .iter()
            .any(|o| matches!(o, ModelOutput::TurnDone { .. })));
        ActionResult {
            action_id,
            status: ActionStatus::Done,
            error: None,
            ts_us: u64::from(seq),
            after_frame_seq: Some(seq.wrapping_add(1)),
        }
    }

    fn step(s: &mut Session, raw: &str) -> String {
        let done = click(s, raw);
        let seq = done.after_frame_seq.unwrap();
        s.result(done, &mut vec![]).unwrap();
        vision(s, frame(seq))
    }

    fn advance(s: &mut Session, total: u32) {
        while s.steps < total {
            let raw = match s.steps % 5 {
                0 => PICK,
                1 => {
                    r#"{"intent":"select_option","action":{"type":"click","at":{"x":48,"y":120}}}"#
                }
                2 => r#"{"intent":"check_item","action":{"type":"click","at":{"x":48,"y":188}}}"#,
                3 => r#"{"intent":"select_item","action":{"type":"click","at":{"x":48,"y":256}}}"#,
                _ => NEXT,
            };
            step(s, raw);
        }
    }

    pub(super) fn blocked(s: &mut Session, raw: &str) {
        let steps = s.steps;
        let mut out = vec![];
        assert_eq!(s.complete(raw.into(), &mut out).err(), Some(STEP_LIMIT));
        assert_eq!(s.steps, steps);
        assert!(out.is_empty(), "a rejected step leaked output");
    }

    #[test]
    fn album_replay_crosses_on_navigation_then_selection_and_saves_once() {
        // 26-page synthetic album. The previous fixed replay used 104
        // select_item clicks, 25 page changes, review and one save_draft.
        const SAVE: &str = r#"{"intent":"save_draft","text":"保存本地草稿","action":{"type":"click","at":{"x":600,"y":400}}}"#;
        for goal in [
            "请逐页勾选所有横版照片，检查相册，然后保存本地草稿。",
            "请帮我整理这 26页相册竹页勾选所有横板照片竖版的都不要选全部选完把相册保存为本地草稿 ，然后读出照片章数和回值号码。",
        ] {
            let mut s = start_with(goal);
            for page in 0..26 {
                let rows = match page {
                    2 | 14 | 21 => 3,
                    3 | 15 | 22 => 5,
                    _ => 4,
                };
                for row in 0..rows {
                    let pick = serde_json::json!({
                        "intent":"select_item",
                        "action":{"type":"click","at":{"x":48,"y":52 + 68 * row}}
                    });
                    step(&mut s, &pick.to_string());
                }
                // Step 65 changes pages. Step 129 checks the final item.
                if page == 12 {
                    assert_eq!(s.steps, 64);
                }
                step(&mut s, NEXT);
            }
            assert_eq!(s.steps, 130);
            let user = step(&mut s, SAVE);
            let data: Value = serde_json::from_str(&user).unwrap();
            assert_eq!(data["goal"], goal);
            assert_eq!(data["milestones"]["click"]["done"], 131);
            blocked(&mut s, SAVE);
        }
        for goal in ["请逐页勾选所有横版照片", "Tick every unsaved draft"] {
            let mut s = start_with(goal);
            advance(&mut s, 64);
            blocked(&mut s, SAVE);
        }
    }

    #[test]
    fn flash_page_aliases_before_and_after_the_first_boundary_keep_progress() {
        let mut s = start();
        let proposal = |intent: &str| {
            serde_json::json!({
                "intent":intent, "action":{"type":"click","at":{"x":600,"y":400}}
            })
            .to_string()
        };
        // Recorded 26-page run: the two unexpected tags were steps 35 and
        // 45. The first proposed action over the cap used select_option.
        for (step_number, intent) in [
            (35, "go_next_page"),
            (45, "go_to_next_page"),
            (50, "next_page"),
            (65, "select_option"),
            (70, "navigate_to_next_page"),
            (75, "go_next_page"),
            (80, "go_to_next_page"),
            (85, "navigate_next_page"),
            (90, "advance_to_next_page"),
            (95, "click_next_page"),
            (100, "select_checkbox"),
            (105, "select"),
            (110, "select_photo"),
            (115, "check_checkbox"),
            (120, "tick_checkbox"),
            (125, "navigate_to_review"),
            (129, "go_to_review_page"),
            (130, "review_album"),
            (131, "save_local_draft"),
        ] {
            advance(&mut s, step_number - 1);
            step(&mut s, &proposal(intent));
            assert_eq!(s.steps, step_number, "{intent}");
        }
        blocked(&mut s, &proposal("save_as_local_draft"));
    }

    #[test]
    fn list_aliases_never_cover_compound_actions_or_other_side_effects() {
        for intent in [
            "go_next_page_and_pay",
            "go_to_next_page_and_submit",
            "review_and_confirm",
            "select_all",
            "select_permission",
            "save",
            "save_local_draft_and_publish",
            "save_cloud_draft",
        ] {
            let mut s = start();
            advance(&mut s, 64);
            let raw = serde_json::json!({
                "intent":intent, "action":{"type":"click","at":{"x":600,"y":400}}
            });
            blocked(&mut s, &raw.to_string());
        }
    }

    #[test]
    fn two_earned_windows_keep_the_same_goal_progress_and_action_ids() {
        let mut s = start();
        for n in [64, 65, 128, 129, 130] {
            advance(&mut s, n);
            assert_eq!(s.steps, n);
            assert_eq!(s.step_limit(), n.div_ceil(MAX_STEPS) * MAX_STEPS);
            assert_eq!(s.next_id, u64::from(n));
            assert_eq!(s.revision, 1);
        }
        step(
            &mut s,
            r#"{"intent":"open_review","action":{"type":"click","at":{"x":450,"y":400}}}"#,
        );
        let user = step(
            &mut s,
            r#"{"intent":"save_local_draft","action":{"type":"click","at":{"x":500,"y":400}}}"#,
        );
        let data: Value = serde_json::from_str(&user).unwrap();
        assert_eq!(data["goal"], GOAL);
        assert_eq!(data["milestones"]["click"]["done"], 132);
        assert_eq!(data["milestones"]["click"]["unknown"], 0);
        let mut out = vec![];
        s.complete(r#"{"text":"已保存本地草稿。"}"#.into(), &mut out)
            .unwrap();
        assert!(matches!(
            out.as_slice(),
            [
                ModelOutput::Text { is_final: true, .. },
                ModelOutput::TurnDone { .. }
            ]
        ));
    }

    #[test]
    fn list_without_pixel_evidence_pauses_before_output_and_only_manual_resume_resets_steps() {
        let mut s = start();
        advance(&mut s, 192);
        blocked(&mut s, NEXT);
        assert!(s.can_resume_step_limit());
        s.fail(STEP_LIMIT, &mut vec![]);
        assert!(s.resumable && s.request().is_none());
        s.typed("继续执行", Some(193), &mut vec![]).unwrap();
        assert_eq!((s.steps, s.step_limit()), (0, MAX_STEPS));
        assert!(s.request().is_none());
        let data: Value = serde_json::from_str(&vision(&mut s, frame(194))).unwrap();
        assert_eq!(data["goal"], GOAL);
        assert_eq!(data["milestones"]["click"]["done"], 192);
    }

    #[test]
    fn slow_list_decision_uses_the_latest_identical_capture_and_keeps_the_original_source() {
        for changed in [false, true] {
            let mut s = start();
            advance(&mut s, 64);
            let receipt = while_thinking(async || {
                for seq in 66..=154 {
                    tokio::time::advance(std::time::Duration::from_secs(1)).await;
                    let mut current = frame(seq);
                    if seq != 154 || !changed {
                        current.jpeg = frame(65).jpeg;
                    }
                    s.frame(current);
                }
                assert_eq!(s.steps, 64);
                assert!(matches!(s.phase, Phase::Thinking(65)));
                if changed {
                    blocked(&mut s, NEXT);
                    None
                } else {
                    Some(click(&mut s, NEXT))
                }
            });
            if let Some(mut receipt) = receipt {
                assert_eq!(receipt.after_frame_seq, Some(66));
                receipt.after_frame_seq = Some(155);
                s.result(receipt, &mut vec![]).unwrap();
                vision(&mut s, frame(155));
                advance(&mut s, 129);
                assert_eq!(s.step_limit(), 192);
            }
        }
    }

    #[test]
    fn a_last_selection_followed_by_a_single_step_reassessment_can_turn_the_page() {
        let mut s = start();
        advance(&mut s, 63);
        let done = click(&mut s, PICK);
        s.result(done, &mut vec![]).unwrap();
        assert!(matches!(
            s.continuation.stage,
            Stage::Receipt {
                needs_pick: false,
                ..
            }
        ));
        vision(&mut s, frame(65));
        step(&mut s, &NEXT.replace("navigate", "next_page"));
        assert_eq!((s.steps, s.step_limit()), (65, 128));
        advance(&mut s, 129);
        assert_eq!(s.next_id, 129);
    }

    #[test]
    fn unresolved_or_incomplete_receipts_never_buy_an_extension() {
        for fault in ["missing", "equal", "old", "error", "stale", "review"] {
            let mut s = start();
            advance(&mut s, 63);
            let mut result = click(&mut s, PICK);
            match fault {
                "missing" => result.after_frame_seq = None,
                "equal" => result.after_frame_seq = Some(64),
                "old" => result.after_frame_seq = Some(63),
                "error" => result.error = Some("uncertain".into()),
                "stale" => result.status = ActionStatus::Stale,
                "review" => s.review(&result.action_id),
                _ => unreachable!(),
            }
            s.result(result, &mut vec![]).unwrap();
            vision(&mut s, frame(65));
            blocked(&mut s, PICK);
        }

        let mut s = start();
        advance(&mut s, 63);
        let mut result = click(&mut s, PICK);
        result.action_id = "other".into();
        s.result(result, &mut vec![]).unwrap();
        s.frame(frame(65));
        assert!(s.request().is_none() && matches!(s.phase, Phase::Acting { .. }));
        assert_eq!(s.step_limit(), MAX_STEPS);
    }

    #[test]
    fn receipts_need_new_distinct_observations_even_mid_window() {
        for repeat in [1, 35, 65] {
            let mut s = start();
            advance(&mut s, 64);
            let mut result = click(&mut s, PICK);
            result.after_frame_seq = Some(68);
            s.result(result, &mut vec![]).unwrap();
            s.frame(frame(67));
            assert!(s.request().is_none());
            let mut old = frame(68);
            old.jpeg = frame(repeat).jpeg;
            vision(&mut s, old);
            blocked(&mut s, NEXT);
        }
        let mut s = start();
        advance(&mut s, 64);
        s.video.put(frame(66));
        blocked(&mut s, PICK);

        let mut s = start();
        advance(&mut s, 64);
        s.latest.as_mut().unwrap().1 -= FRAME_TIMEOUT;
        blocked(&mut s, PICK);
    }

    #[test]
    fn an_early_gap_pure_navigation_or_one_repeated_target_prevents_renewal() {
        let mut s = start();
        let mut result = click(&mut s, PICK);
        result.after_frame_seq = None;
        s.result(result, &mut vec![]).unwrap();
        vision(&mut s, frame(2));
        advance(&mut s, 64);
        blocked(&mut s, PICK);

        let mut s = start();
        for _ in 0..MAX_STEPS {
            step(&mut s, PICK);
        }
        blocked(&mut s, NEXT);

        let mut s = start();
        advance(&mut s, 64);
        for _ in 0..MAX_STEPS / 2 {
            step(&mut s, NEXT);
            step(
                &mut s,
                r#"{"intent":"navigate","action":{"type":"click","at":{"x":200,"y":300}}}"#,
            );
        }
        blocked(&mut s, PICK);
    }

    #[test]
    fn extra_actions_stay_limited_to_ordinary_list_clicks() {
        for raw in [
            r#"{"intent":"grant_access","action":{"type":"click","at":{"x":48,"y":52}}}"#,
            r#"{"intent":"submit_form","action":{"type":"click","at":{"x":48,"y":52}}}"#,
            r#"{"intent":"select_item","text":"输入密码","action":{"type":"click","at":{"x":48,"y":52}}}"#,
            r#"{"intent":"navigate","text":"Send message","action":{"type":"click","at":{"x":48,"y":52}}}"#,
            r#"{"intent":"navigate","action":{"type":"click","at":{"x":48,"y":52},"count":2}}"#,
            r#"{"intent":"navigate","action":{"type":"key","combo":"tab"}}"#,
        ] {
            let mut s = start();
            advance(&mut s, 65);
            blocked(&mut s, raw);
        }
        for change in [
            "private",
            "flash",
            "strict",
            "mode",
            "platform",
            "instructions",
        ] {
            let mut s = start();
            advance(&mut s, 64);
            match change {
                "private" => s.dialogue.sensitive_step(),
                "flash" => s.flash = false,
                "strict" => s.strict_frame = false,
                "mode" => s.speed = ModelSpeed::Thorough,
                "platform" => s.dialogue.platform = "windows".into(),
                "instructions" => s.dialogue.instructions = "Ask each time".into(),
                _ => unreachable!(),
            }
            blocked(&mut s, PICK);
        }
    }

    #[test]
    fn no_automatic_resume_after_a_progress_report_or_missing_frame() {
        let mut s = start();
        advance(&mut s, 65);
        let mut out = vec![];
        s.complete(
            r#"{"text":"本页 081 已勾选，继续勾选横版照片","action":null,"intent":null}"#.into(),
            &mut out,
        )
        .unwrap();
        assert!(matches!(out.as_slice(), [
            ModelOutput::Error { message }, ModelOutput::TurnDone { .. }
        ] if message == super::super::PROGRESS_PAUSE));
        assert!(s.resumable && s.step_limit() == MAX_STEPS);
        s.frame(frame(67));
        assert!(s.request().is_none());

        let mut s = start();
        advance(&mut s, 65);
        let done = click(&mut s, PICK);
        s.result(done, &mut vec![]).unwrap();
        assert!(s.request().is_none());
        s.fail(super::super::MISSING_FRAME, &mut vec![]);
        s.frame(frame(67));
        assert!(s.resumable && s.request().is_none());
        assert_eq!(s.step_limit(), MAX_STEPS);
    }

    #[test]
    fn user_stop_pause_replacement_and_budget_interrupt_revoke_the_window() {
        for text in ["停手", "暂停", "只处理第三页", "/new 勾选所有项目"] {
            let mut s = start();
            advance(&mut s, 65);
            s.typed(text, Some(66), &mut vec![]).unwrap();
            assert_eq!(s.step_limit(), MAX_STEPS);
            if matches!(text, "停手" | "暂停") {
                s.frame(frame(67));
                assert!(s.request().is_none());
                assert_eq!(s.resumable, text == "暂停");
            } else {
                assert_eq!(s.steps, 0);
                assert!(s.continuation.sources.is_empty());
            }
        }

        let mut s = start();
        advance(&mut s, 65);
        s.interrupt("budget", 1);
        s.frame(frame(67));
        assert!(matches!(s.phase, Phase::Paused) && s.request().is_none());
        s.typed("继续", Some(67), &mut vec![]).unwrap();
        assert!(s.request().is_none());
        s.resume_budget(Some(67), &mut vec![]);
        assert!(s.request().is_none());
        vision(&mut s, frame(68));
        blocked(&mut s, PICK);
    }

    #[test]
    fn a_pending_group_crosses_64_only_on_the_verified_row() {
        use super::super::{checks::Decision, Service};
        use kotodama_media::{encode_jpeg, RawFrame};
        use std::sync::{Arc, Weak};

        fn boxes(seq: u32, tick: u32) -> VideoFrame {
            let mut raw = RawFrame::solid(800, 600, [255; 3]);
            let mut fill = |x: u32, y: u32, w: u32, h: u32, shade: u8| {
                for row in y..y + h {
                    for col in x..x + w {
                        let pos = ((row * 800 + col) * 4) as usize;
                        raw.rgba[pos..pos + 3].fill(shade);
                    }
                }
            };
            for y in [52, 120, 188] {
                fill(34, y - 14, 28, 28, 45);
                fill(83, y - 6, 15, 12, 40);
                if y != tick {
                    fill(36, y - 12, 24, 24, 255);
                } else {
                    for i in 0i32..=12 {
                        let dy = if i <= 4 { i } else { 4 - (i - 4) * 4 / 3 };
                        fill(41 + i as u32, (y as i32 + dy) as u32, 3, 3, 255);
                    }
                }
            }
            VideoFrame {
                jpeg: encode_jpeg(&raw.to_rgb_scaled(raw.size()), 85),
                ts_us: u64::from(seq) * 1000,
                ..frame(seq)
            }
        }

        for tick in [52, 120] {
            let mut s = start();
            advance(&mut s, 62);
            let done = click(&mut s, NEXT);
            s.result(done, &mut vec![]).unwrap();
            s.frame(boxes(64, 0));
            let request = s.request().unwrap();
            let choose: Service = Arc::new(|_, _, _| Ok(r#"{"check":[1,3]}"#.to_owned()));
            let Decision::Check(first) = s
                .selection_work()
                .decide(request, &choose, &Weak::new(), &mut vec![])
                .unwrap()
            else {
                panic!("missing test list")
            };
            let mut out = vec![];
            s.complete_pick(first, &mut out).unwrap();
            let Some(ModelOutput::Action { action_id, .. }) = out.pop() else {
                panic!()
            };
            assert!(s
                .pending_checks
                .as_ref()
                .is_some_and(|p| p.has_more_checks()));
            s.result(
                ActionResult {
                    action_id,
                    status: ActionStatus::Done,
                    error: None,
                    ts_us: 64_500,
                    after_frame_seq: Some(65),
                },
                &mut vec![],
            )
            .unwrap();

            assert!(matches!(
                s.continuation.stage,
                Stage::Receipt {
                    needs_pick: true,
                    ..
                }
            ));
            let decision = while_thinking(async || {
                s.frame(boxes(65, tick));
                s.prepare_page();
                let ready = s.pending_checks.as_ref().unwrap().ready.unwrap();
                assert!(ready > tokio::time::Instant::now());
                tokio::time::sleep_until(ready).await;
                let request = s.request().unwrap();
                let fallback: Service =
                    Arc::new(|_, _, _| panic!("no fallback for an unresolved row"));
                s.selection_work()
                    .decide(request, &fallback, &Weak::new(), &mut vec![])
                    .unwrap()
            });
            match decision {
                Decision::Check(next) if tick == 52 => {
                    assert_eq!(next.number, 2);
                    s.complete_pick(next, &mut vec![]).unwrap();
                    assert_eq!(s.steps, 65);
                }
                Decision::Unverified if tick == 120 => {
                    assert!(matches!(s.continuation.task, Task::List(_)));
                    assert!(!s.verified_literal(&Action::TypeText {
                        text: "青松".into()
                    }));
                    blocked(&mut s, NEXT);
                    let mut out = vec![];
                    s.route_pause(&mut out).unwrap();
                    assert!(s.resumable && s.request().is_none());
                    assert!(out.iter().all(|o| !matches!(o, ModelOutput::Action { .. })));
                }
                _ => panic!("unexpected decision after tick at {tick}"),
            }
        }
    }
}
