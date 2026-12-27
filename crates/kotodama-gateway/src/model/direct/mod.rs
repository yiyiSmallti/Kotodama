//! Embedded, one-action-at-a-time vision loop. HTTP jobs never own the event
//! channel. Only the session can turn a current response into a desktop action.

mod audio;
mod checks;
mod context;
mod dialogue;
mod dictation;
mod preview;
mod provider;
#[cfg(target_os = "macos")]
mod readback;
mod sketch;
#[cfg(test)]
mod sketch_flow_tests;

use std::{
    sync::{Arc, Weak},
    time::Duration,
};

use kotodama_media::LatestSlot;
use kotodama_proto::{
    ActionResult, ActionStatus, ModelInput, ModelOutput, ModelSpeed, Size, VideoFrame, STOP_MUTED,
};
use tokio::{task::JoinSet, time::Instant};

use super::{BackendEnd, ModelEvent, ModelIn};
use audio::{Recording, Speech};
use context::InputSource;
use dialogue::{Dialogue, Reply};
pub use provider::Config;
use provider::{Provider, Request};

const FRAME_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_STEPS: u32 = 64;
/// Only the in-process direct backend assigns these ids. The separate
/// strict_frame capability is what asks the client for a freshness check.
pub(crate) const DIRECT_CHECK_PREFIX: &str = "direct-check-";
const STEP_LIMIT: &str =
    "Reached the direct model action limit. Review progress before continuing.";
pub(crate) const PROGRESS_PAUSE: &str =
    "任务已暂停。模型只报告了勾选进度。核对画面后，可以说或输入「继续」。";
pub(crate) const PAUSE_NOTICE: &str = "任务已暂停。检查当前画面后，可以说或输入「继续」。";
const MISSING_FRAME: &str = "No fresh screenshot available. Check screen capture.";

/// Shared read-only gate for typed requests and completed transcripts.
pub(crate) fn guidance_requested(text: &str) -> bool {
    let text = text.trim();
    let command = text
        .split([' ', '\t', '\n', '\r', '+'])
        .next()
        .unwrap_or_default();
    command.eq_ignore_ascii_case("/guide")
        || text.to_ascii_lowercase().contains("walk me through")
        || context::guidance(text)
}

/// A short continuation of a tutorial asks for the next explanation.
/// A new specific request can switch back to actions outside explicit teaching.
pub(crate) fn guidance_after(text: &str, previous: bool) -> bool {
    guidance_requested(text)
        || context::action_on_hold(text)
        || previous
            && matches!(
                text.trim()
                    .trim_end_matches(['。', '？', '?', '！', '!', '.'])
                    .to_ascii_lowercase()
                    .as_str(),
                "继续"
                    | "继续呢"
                    | "接着"
                    | "接下来"
                    | "下一步"
                    | "下一个"
                    | "再下一步"
                    | "还有呢"
                    | "这一步呢"
                    | "这里呢"
                    | "then what"
                    | "next"
                    | "next step"
                    | "go on"
                    | "continue"
                    | "and then"
            )
}

/// Within an active turn, identifying a target does not authorize input.
/// Use the same rule for typed corrections and final speech transcripts.
pub(crate) fn guidance_correction(text: &str, previous: bool) -> bool {
    if let Some(goal) = context::reset_command(text) {
        return guidance_after(goal, false);
    }
    guidance_after(text, previous) || (previous && !context::explicit_action_request(text))
}

type Outcome<T> = Result<T, &'static str>;
type Service = Arc<dyn Fn(Request, &Weak<()>, &mut dyn Charges) -> Outcome<String> + Send + Sync>;

// Compatibility retries are still HTTP requests. Settle a billed rejection
// before sending another image, using the same clearance as a fresh decision.
// Only the session owns the gateway event stream.
trait Charges {
    fn push(&mut self, tokens: u64);
    fn before_retry(&mut self) -> Outcome<()>;
}

struct RetryCheck {
    revision: u64,
    tokens: u64,
    permit: tokio::sync::oneshot::Sender<()>,
}

struct WorkerCharges {
    revision: u64,
    checks: tokio::sync::mpsc::Sender<RetryCheck>,
    remaining: Vec<u64>,
}

impl Charges for WorkerCharges {
    fn push(&mut self, tokens: u64) {
        self.remaining.push(tokens);
    }

    fn before_retry(&mut self) -> Outcome<()> {
        const CANCELLED: &str = "Request cancelled";
        let Some(&tokens) = self.remaining.last().filter(|&&n| n > 0) else {
            return Ok(());
        };
        let (permit, wait) = tokio::sync::oneshot::channel();
        self.checks
            .blocking_send(RetryCheck {
                revision: self.revision,
                tokens,
                permit,
            })
            .map_err(|_| CANCELLED)?;
        // Ownership of this charge passed to the session, even on interrupt.
        self.remaining.pop();
        wait.blocking_recv().map_err(|_| CANCELLED)
    }
}

#[cfg(test)]
impl Charges for Vec<u64> {
    fn push(&mut self, tokens: u64) {
        Vec::push(self, tokens);
    }

    fn before_retry(&mut self) -> Outcome<()> {
        Ok(())
    }
}

pub(super) fn spawn(
    cfg: &Config,
    start: ModelInput,
    end: BackendEnd,
    strict_frame: bool,
) -> anyhow::Result<()> {
    let provider = Provider::new(cfg)?;
    cfg.validate()?;
    let speech = Speech::configured(
        &cfg.speech_language,
        std::env::var("KOTODAMA_TRANSCRIPTION_MODEL").ok(),
    );
    let mut session = Session::new(start, speech)?;
    session.flash = provider::is_flash(&cfg.model);
    session.strict_frame = strict_frame;
    tokio::spawn(run(
        session,
        end,
        Arc::new(move |request, live, usage| provider.call(request, live, usage)),
    ));
    Ok(())
}

#[derive(Default)]
enum Phase {
    #[default]
    Idle,
    Listening,
    Audio(Recording),
    Transcribing,
    NeedFrame(Instant),
    Thinking(u32),
    Sketching,
    Acting {
        id: String,
        kind: &'static str,
        frame: u32,
        purpose: Option<String>,
    },
    Paused,
    // A charge reached the gateway while our completion was in transit.
    FinishedAtLimit,
}

#[derive(Default, PartialEq)]
enum Interruption {
    #[default]
    None,
    // A new utterance superseded a correction before its final arrived.
    MissingFinal,
    // A bare "continue" must not start a new desktop task after Stop.
    Stopped,
}

struct Session {
    dialogue: Dialogue,
    speech: Speech,
    // With gateway barge-in disabled, finish the pending action before
    // planning from a new utterance. Keep at most one such correction.
    deferred_speech: Option<Outcome<Option<Recording>>>,
    size: Size,
    phase: Phase,
    teaching: bool,
    speed: ModelSpeed,
    // The gateway epoch and our local revision are distinct. A correction or
    // preference change can supersede a reply without a gateway interrupt.
    interrupt: u64,
    revision: u64,
    next_id: u64,
    continuing: bool,
    interruption: Interruption,
    // A failed read or planning step never schedules a retry. Resume is
    // explicit and separate from both budget approval and an ordinary Stop.
    resumable: bool,
    flash: bool,
    strict_frame: bool,
    correcting_reply: bool,
    // Debounced continuation of a single locally identified checkbox list.
    // Never put deferred items in the gateway's approval or action queue.
    pending_checks: Option<checks::Pending>,
    skip_checks: bool,
    steps: u32,
    stale: u32,
    video: LatestSlot<VideoFrame>,
    latest: Option<(Arc<VideoFrame>, Instant)>,
    min_seq: Option<u32>,
}

fn at_least(seq: u32, minimum: u32) -> bool {
    seq.wrapping_sub(minimum) < (1 << 31)
}

pub(crate) use context::follow_up;
pub(crate) use kotodama_proto::{pause_request, resume_request, stop_request};

impl Session {
    fn new(start: ModelInput, speech: Speech) -> anyhow::Result<Self> {
        let ModelInput::SessionStart {
            stream,
            instructions,
            ..
        } = start
        else {
            anyhow::bail!("Direct sessions require session_start");
        };
        let mut dialogue = Dialogue::default();
        dialogue.instructions = instructions.unwrap_or_default();
        dialogue.platform = stream.platform;
        anyhow::ensure!(
            dialogue.instructions.len() <= 16384 && dialogue.platform.len() <= 1024,
            "Direct session instructions or platform are too long"
        );
        let size = stream.geometry.stream;
        anyhow::ensure!(
            (1..=65535).contains(&size.width) && (1..=65535).contains(&size.height),
            "Invalid direct stream size"
        );
        Ok(Self {
            dialogue,
            speech,
            deferred_speech: None,
            size,
            phase: Phase::Idle,
            teaching: false,
            speed: ModelSpeed::Balanced,
            interrupt: 0,
            revision: 0,
            next_id: 0,
            continuing: false,
            interruption: Interruption::None,
            resumable: false,
            flash: false,
            strict_frame: false,
            correcting_reply: false,
            pending_checks: None,
            skip_checks: false,
            steps: 0,
            stale: 0,
            video: LatestSlot::default(),
            latest: None,
            min_seq: None,
        })
    }

    fn frame(&mut self, frame: VideoFrame) {
        if self.min_seq.is_some_and(|min| !at_least(frame.seq, min))
            || self
                .latest
                .as_ref()
                .is_some_and(|(prev, _)| !at_least(frame.seq, prev.seq.wrapping_add(1)))
        {
            return;
        }
        if frame.jpeg.is_empty()
            || frame.jpeg.len() > 16 * 1024 * 1024
            || Size::new(frame.width.into(), frame.height.into()) != self.size
        {
            self.latest = None;
            self.pending_checks = None;
            return;
        }
        self.latest = Some((Arc::new(frame), Instant::now()));
    }

    fn take_latest(&mut self) {
        if let Some((frame, _)) = self.video.try_take() {
            self.frame(frame);
        }
    }

    fn need_frame(&mut self) {
        self.phase = Phase::NeedFrame(Instant::now() + FRAME_TIMEOUT);
    }

    fn fresh_only(&mut self) {
        if let Some((frame, _)) = self.latest.take() {
            self.require_frame(frame.seq.wrapping_add(1));
        }
    }

    fn require_frame_after_input(&mut self, source: InputSource) {
        // A queued frame may already be newer than the typed input. Without
        // a gateway boundary, include the queued image in what we discard.
        if let InputSource::Typed {
            last_frame_seq: Some(seq),
        } = source
        {
            self.require_frame(seq.wrapping_add(1));
        } else {
            self.take_latest();
            self.fresh_only();
        }
    }

    fn require_frame(&mut self, minimum: u32) {
        if self.min_seq.is_none_or(|old| at_least(minimum, old)) {
            self.min_seq = Some(minimum);
        }
    }

    fn request(&mut self) -> Option<Request> {
        match &self.phase {
            Phase::Audio(_) => {
                let Phase::Audio(audio) = std::mem::replace(&mut self.phase, Phase::Transcribing)
                else {
                    unreachable!()
                };
                Some(Request::Transcribe(audio))
            }
            Phase::NeedFrame(_) => {
                // A standalone drawing uses only the session geometry. No
                // screenshot needs to be ready or attached to the request.
                if self.flash && self.steps == 0 {
                    if let Some(request) = self.dialogue.sketch_request(self.speed) {
                        self.phase = Phase::Sketching;
                        return Some(request);
                    }
                }
                let (image, arrived) = self.latest.as_ref()?;
                if arrived.elapsed() > FRAME_TIMEOUT
                    || self.min_seq.is_some_and(|min| !at_least(image.seq, min))
                {
                    return None;
                }
                self.phase = Phase::Thinking(image.seq);
                let mut request = self.dialogue.request(
                    image.clone(),
                    self.teaching || self.dialogue.guidance,
                    self.speed,
                );
                if let Request::Vision { system, .. } = &mut request {
                    if self.flash {
                        dialogue::add_hint(system, "\nEven for 'only the code or receipt', return one JSON object. Put the answer in \"text\" as a JSON string, never bare text or a number. Keep all review and verification requirements.");
                    }
                    if self.flash && self.dialogue.count_question() {
                        dialogue::add_hint(
                            system,
                            r#"
Read only the current visible count. Return just {"text":"the count and its unit"} in the user's language. No bare number, marks or inputs. If unclear, say so in "text". Do not infer the count from actions."#,
                        );
                    }
                    if self.correcting_reply {
                        dialogue::add_hint(system, "\nYour previous proposal was discarded. Its intent was null, a mark was incomplete, the format was invalid or a selection label included an exclusion. No input was sent. Do not repeat exclusions or plans in action captions. Reassess this new image. Return one valid JSON object using only the specified fields. For an action, omit annotations and provide a specific non-null string intent.");
                    }
                }
                Some(request)
            }
            _ => None,
        }
    }

    fn clear_marks(&self, out: &mut Vec<ModelOutput>) {
        out.push(ModelOutput::Annotation {
            annotation: Default::default(),
            after_interrupt: self.interrupt,
        });
    }

    fn local_reply(&mut self, text: &str, out: &mut Vec<ModelOutput>) {
        out.push(ModelOutput::Text {
            text: text.into(),
            is_final: true,
        });
        self.finish(out);
    }

    fn disarm_task(&mut self, out: &mut Vec<ModelOutput>) {
        self.interruption = Interruption::Stopped;
        self.resumable = false;
        self.dialogue.clear();
        self.fresh_only();
        self.clear_marks(out);
    }

    fn stop(&mut self, reply: &str, out: &mut Vec<ModelOutput>) {
        self.disarm_task(out);
        self.local_reply(reply, out);
    }

    // The desktop uses the same recoverable status for step limits.
    fn pause_for_review(&mut self, out: &mut Vec<ModelOutput>, notice: &'static str) {
        debug_assert!(self.dialogue.can_resume());
        self.resumable = true;
        self.fresh_only();
        out.push(ModelOutput::Error {
            message: notice.into(),
        });
        self.finish(out);
    }

    fn pause(&mut self, out: &mut Vec<ModelOutput>, active: bool, idle: Option<&str>) {
        if active && self.dialogue.can_resume() {
            self.pause_for_review(out, PAUSE_NOTICE);
        } else if active {
            self.stop("已停手。本轮含敏感内容，如需继续请重新说明任务。", out);
        } else if let Some(reply) = idle {
            self.local_reply(reply, out);
        } else {
            self.finish(out);
        }
    }

    fn user(&mut self, text: &str, source: InputSource, out: &mut Vec<ModelOutput>) -> Outcome<()> {
        self.revision += 1;
        self.pending_checks = None;
        self.skip_checks = false;
        self.correcting_reply = false;
        self.deferred_speech = None;
        let mut text = text.trim();
        let resumable = std::mem::take(&mut self.resumable);
        let active = self.continuing || resumable;
        let spoken = matches!(source, InputSource::Spoken { .. });
        if spoken && self.interruption == Interruption::MissingFinal {
            self.stop(context::unclear_reply(text), out);
            return Ok(());
        }
        if spoken && !text.starts_with('/') {
            if kotodama_proto::clear_annotations_request(text) {
                self.clear_marks(out);
                self.pause(out, active, Some("已清除标注。"));
                return Ok(());
            }
            if kotodama_proto::captions::parse(text).is_some() {
                // The gateway changes the style and sends the acknowledgement.
                self.pause(out, active, None);
                return Ok(());
            }
        }
        if pause_request(text) {
            self.pause(out, active, Some("当前没有正在执行的任务。"));
            return Ok(());
        }
        if let Some(reply) = source.stop_reply(text, active) {
            self.stop(reply, out);
            return Ok(());
        }
        if self.interruption == Interruption::Stopped && resume_request(text) {
            self.local_reply("上一项任务已停止。请说明接下来要做什么。", out);
            return Ok(());
        }
        self.interruption = Interruption::None;
        if resumable && resume_request(text) {
            self.continuing = true;
            self.dialogue.guidance |= self.teaching;
            self.dialogue.remember("User requested continuation after a pause. Reassess the latest screen and remaining work. Do not repeat any completed or uncertain operation.".into());
            self.require_frame_after_input(source);
            self.steps = 0;
            self.stale = 0;
            self.need_frame();
            return Ok(());
        }
        if let Some(new) = context::reset_command(text) {
            self.dialogue.clear();
            self.continuing = false;
            text = new;
            if text.is_empty() {
                self.clear_marks(out);
                self.local_reply("已清空本次对话上下文。Conversation cleared.", out);
                return Ok(());
            }
        }
        let was_guiding = self.dialogue.guidance;
        self.dialogue.user(text, self.continuing)?;
        // Once a turn is read-only it stays so across preference changes
        // and budget approval. Only a new user request may start acting.
        self.dialogue.guidance |= self.teaching;
        if was_guiding && !self.dialogue.guidance {
            self.require_frame_after_input(source);
        }
        self.continuing = true;
        self.steps = 0;
        self.stale = 0;
        // Without barge-in a dispatched action may still run. Its matching
        // result must still arrive before we can act on a correction.
        if !matches!(self.phase, Phase::Acting { .. }) {
            self.need_frame();
        }
        Ok(())
    }

    fn note_superseded_speech(&mut self) {
        if (self.continuing || self.resumable)
            && (matches!(self.phase, Phase::Audio(_) | Phase::Transcribing)
                || self.deferred_speech.is_some())
        {
            self.interruption = Interruption::MissingFinal;
        }
    }

    fn interrupt(&mut self, reason: &str, interrupt_id: u64) {
        // Switching to typing between turns keeps the sanitized reference
        // left by answered(). Never retain an interrupted or resumable task.
        let between_turns = reason == STOP_MUTED
            && matches!(self.phase, Phase::Idle)
            && !self.continuing
            && !self.resumable;
        self.revision += 1;
        self.interrupt = interrupt_id;
        self.pending_checks = None;
        if reason == "barge_in" {
            self.note_superseded_speech();
        }
        self.deferred_speech = None;
        if reason != "barge_in" {
            self.speech.clear();
        }
        let working = matches!(
            self.phase,
            Phase::NeedFrame(_) | Phase::Thinking(_) | Phase::Sketching | Phase::Acting { .. }
        );
        if let Phase::Acting { kind, .. } = self.phase {
            self.dialogue.action_result(None);
            self.dialogue.remember(format!(
                "{kind} interrupted, outcome unknown. Check the screen before any further action."
            ));
        }
        self.fresh_only();
        if reason == "budget" && working {
            self.phase = Phase::Paused;
        } else {
            self.phase = if reason == "budget" {
                Phase::FinishedAtLimit
            } else {
                Phase::Idle
            };
            self.continuing &= matches!(reason, "new_user_text" | "barge_in" | "mode_change");
            if !matches!(
                reason,
                "new_user_text" | "barge_in" | "mode_change" | "budget"
            ) {
                if !between_turns {
                    self.dialogue.clear();
                    self.interruption = Interruption::Stopped;
                }
                self.resumable = false;
            }
        }
    }

    fn typed(
        &mut self,
        text: &str,
        last_frame_seq: Option<u32>,
        out: &mut Vec<ModelOutput>,
    ) -> Outcome<()> {
        if matches!(self.phase, Phase::Paused) {
            return Ok(());
        }
        self.speech.clear();
        self.user(text, InputSource::Typed { last_frame_seq }, out)
    }

    fn review(&mut self, action_id: &str) {
        if let Phase::Acting { id, purpose, .. } = &mut self.phase {
            if id == action_id {
                *purpose = None;
                self.pending_checks = None;
                self.dialogue.reviewed_click();
            }
        }
    }

    fn resume_budget(&mut self, last_frame_seq: Option<u32>, out: &mut Vec<ModelOutput>) {
        match self.phase {
            Phase::Paused => {
                self.revision += 1;
                self.require_frame_after_input(InputSource::Typed { last_frame_seq });
                self.dialogue.remember("Budget resumed. Reassess the current goal from the new screenshot. Do not replay interrupted actions.".into());
                self.need_frame();
            }
            // A budget charge can precede TurnDone at the gateway.
            Phase::FinishedAtLimit => self.finish(out),
            _ => (),
        }
    }

    fn control(&mut self, control: ModelInput, out: &mut Vec<ModelOutput>) -> Outcome<()> {
        match control {
            ModelInput::Interrupt {
                reason,
                interrupt_id,
                ..
            } => self.interrupt(&reason, interrupt_id),
            ModelInput::Preferences {
                teaching,
                model_speed,
            } => {
                if (self.teaching, self.speed) != (teaching, model_speed) {
                    self.pending_checks = None;
                    self.teaching = teaching;
                    self.speed = model_speed;
                    if self.continuing {
                        self.dialogue.guidance |= teaching;
                    }
                    if matches!(self.phase, Phase::Thinking(_) | Phase::Sketching) {
                        self.revision += 1;
                        self.need_frame();
                    }
                }
            }
            ModelInput::ResumeBudget => self.resume_budget(None, out),
            _ if matches!(self.phase, Phase::Paused) => (),
            ModelInput::UserText { text, .. } => {
                self.typed(&text, None, out)?;
            }
            ModelInput::SpeechStart { .. } => {
                self.pending_checks = None;
                self.note_superseded_speech();
                self.revision += 1;
                self.deferred_speech = None;
                self.speech.start();
                if !matches!(self.phase, Phase::Acting { .. }) {
                    self.phase = Phase::Listening;
                }
            }
            ModelInput::SpeechEnd { .. } if self.speech.speaking() => {
                let recording = self.speech.end();
                if matches!(self.phase, Phase::Acting { .. }) {
                    self.deferred_speech = Some(recording);
                } else {
                    self.begin_transcription(recording)?;
                }
            }
            ModelInput::ActionResult(result) => self.result(result, out)?,
            _ => (),
        }
        Ok(())
    }

    fn begin_transcription(&mut self, recording: Outcome<Option<Recording>>) -> Outcome<()> {
        // A deferred recording can fail just after an action finishes. Attribute
        // that failure to speech even when the previous phase was Acting.
        self.phase = Phase::Transcribing;
        if let Some(audio) = recording? {
            self.phase = Phase::Audio(audio);
        }
        Ok(())
    }

    fn result(&mut self, result: ActionResult, out: &mut Vec<ModelOutput>) -> Outcome<()> {
        let Phase::Acting {
            ref id,
            kind,
            frame,
            ref mut purpose,
        } = self.phase
        else {
            return Ok(());
        };
        if id != &result.action_id {
            return Ok(());
        }
        if result.status == ActionStatus::Done
            && result.error.is_none()
            && result
                .after_frame_seq
                .is_some_and(|seq| at_least(seq, frame.wrapping_add(1)))
        {
            if let Some(pending) = &mut self.pending_checks {
                pending.verified_receipt();
            }
        } else {
            self.pending_checks = None;
        }
        self.dialogue.action_result(Some(result.status));
        if let Some(label) = purpose
            .take()
            .filter(|_| result.status == ActionStatus::Done)
        {
            self.dialogue.remember_click(label);
        }
        // The gateway cancels held actions just before sending Interrupt.
        if result.status == ActionStatus::Cancelled
            && matches!(
                result.error.as_deref(),
                Some("budget" | "new_user_text" | "barge_in" | "mode_change")
            )
        {
            return Ok(());
        }
        self.dialogue
            .remember(format!("{kind} on frame {frame}: {:?}", result.status));
        match result.status {
            ActionStatus::Blocked | ActionStatus::Cancelled => {
                self.dialogue.clear();
                self.finish(out);
                return Ok(());
            }
            ActionStatus::Failed => {
                return Err("Desktop action failed. Check the screen before continuing.")
            }
            ActionStatus::Stale => {
                self.stale += 1;
                if self.stale >= 3 {
                    return Err("The screen keeps changing. Pause changes and try again.");
                }
            }
            ActionStatus::Done => self.stale = 0,
        }
        self.require_frame(frame.wrapping_add(1));
        if let Some(after) = result.after_frame_seq {
            self.require_frame(after);
        } else {
            self.fresh_only();
        }
        if self.speech.speaking() {
            self.phase = Phase::Listening;
        } else if let Some(recording) = self.deferred_speech.take() {
            self.begin_transcription(recording)?;
        } else {
            self.need_frame();
        }
        Ok(())
    }

    fn can_recheck(&self, error: &str) -> bool {
        self.flash
            && !self.correcting_reply
            && self.steps < MAX_STEPS
            && self.dialogue.can_resume()
            && match error {
                dialogue::NULL_INTENT | dialogue::PARTIAL_MARK => true,
                dialogue::BAD_REPLY => {
                    // An explicit resume resets the per-turn cap, not the
                    // acknowledged task history. A new task still has none.
                    (self.steps > 0 || self.list_task())
                        && self.stale == 0
                        && !self.teaching
                        && !self.dialogue.guidance
                        && self.dialogue.only_completed_clicks()
                }
                _ => false,
            }
    }

    fn transcript(
        &mut self,
        text: String,
        confidence: Option<f64>,
        out: &mut Vec<ModelOutput>,
    ) -> Outcome<()> {
        if text.trim().is_empty() {
            return Err("没听清，请再说一次。");
        }
        out.push(ModelOutput::UserTranscript {
            text: text.clone(),
            is_final: true,
        });
        self.user(&text, InputSource::Spoken { confidence }, out)
    }

    fn complete(
        &mut self,
        text: String,
        out: &mut Vec<ModelOutput>,
    ) -> Outcome<Option<ModelEvent>> {
        if matches!(self.phase, Phase::Transcribing) {
            self.transcript(text, None, out)?;
            return Ok(None);
        }
        if matches!(self.phase, Phase::Sketching) {
            // Never parse a drawing as a desktop action. The gateway decides
            // whether the whole drawing can be shown after counting usage.
            let annotations = sketch::parse(&text, self.size).ok_or(dialogue::BAD_REPLY)?;
            let english = self.dialogue.in_english();
            self.dialogue.answered("");
            self.finish(out);
            return Ok(Some(ModelEvent::DirectSketch {
                after_interrupt: self.interrupt,
                annotations,
                english,
            }));
        }
        self.complete_vision(&text, &[], out)
    }

    fn reject_proposal(&mut self, error: &'static str) -> Outcome<Option<ModelEvent>> {
        if !self.can_recheck(error) {
            return Err(error);
        }
        // Discard the entire proposal and anything queued before this
        // decision. Re-observe once, with no candidates or copied labels.
        self.correcting_reply = true;
        self.pending_checks = None;
        self.take_latest();
        self.fresh_only();
        self.need_frame();
        Ok(None)
    }

    fn complete_vision(
        &mut self,
        text: &str,
        offered: &[[u32; 3]],
        out: &mut Vec<ModelOutput>,
    ) -> Outcome<Option<ModelEvent>> {
        let Phase::Thinking(frame) = self.phase else {
            return Ok(None);
        };
        let reply = match Reply::parse(text, self.size, self.teaching || self.dialogue.guidance) {
            Err(dialogue::BAD_REPLY)
                if self.flash
                    && self.steps == 0
                    && !self.correcting_reply
                    && self.dialogue.guidance =>
            {
                self.dialogue.bare_answer(text).ok_or(dialogue::BAD_REPLY)?
            }
            Err(error) => return self.reject_proposal(error),
            Ok(reply) => reply,
        };
        if self.list_task() {
            if let Some(at) = self.dialogue.exclusion_click(&reply) {
                if self.correcting_reply
                    || offered
                        .iter()
                        .any(|&[_, x, y]| at == kotodama_proto::Point::new(x as i32, y as i32))
                {
                    return self.reject_proposal(dialogue::BAD_REPLY);
                }
            }
            if self.dialogue.only_completed_clicks() && self.dialogue.selection_progress(&reply) {
                // Progress alone does not authorize input. Preserve the task
                // and require an explicit user decision on a fresh frame.
                self.pause_for_review(out, PROGRESS_PAUSE);
                return Ok(None);
            }
        }
        self.correcting_reply = false;
        self.emit_reply(frame, reply, false, out)?;
        Ok(None)
    }

    fn complete_pick(
        &mut self,
        pick: checks::Pick,
        out: &mut Vec<ModelOutput>,
    ) -> Outcome<Option<ModelEvent>> {
        let Phase::Thinking(seq) = self.phase else {
            return Ok(None);
        };
        self.take_latest();
        if Instant::now() >= pick.expires
            || seq != pick.source.seq
            || !self.latest.as_ref().is_some_and(|(v, arrived)| {
                arrived.elapsed() < FRAME_TIMEOUT
                    && (Arc::ptr_eq(v, &pick.source) || v.jpeg == pick.source.jpeg)
            })
        {
            // Even a single changed row invalidates every ID. The next
            // decision uses the normal single-step prompt and a current image.
            self.skip_checks = true;
            self.need_frame();
            return Ok(None);
        };
        let label = if self.dialogue.in_english() {
            format!("Check item {}/{}", pick.number, pick.total)
        } else {
            format!("勾选本组第 {} 项，共 {} 项", pick.number, pick.total)
        };
        // Keep the original sequence. A later identical JPEG may have
        // been preceded by a transient dialog or a client-side change.
        self.emit_reply(seq, Reply::checkbox(pick.point, label), true, out)?;
        self.pending_checks = pick.pending;
        Ok(None)
    }

    fn emit_reply(
        &mut self,
        frame: u32,
        reply: Reply,
        checkbox: bool,
        out: &mut Vec<ModelOutput>,
    ) -> Outcome<()> {
        let intent = reply.intent.unwrap_or_default();
        if self.dialogue.quotes_instructions(&reply.text)
            || self.dialogue.quotes_instructions(&intent)
            || reply.annotations.iter().any(|mark| {
                self.dialogue.quotes_instructions(&mark.id)
                    || self.dialogue.quotes_instructions(&mark.text)
            })
            || matches!(&reply.action, Some(kotodama_proto::Action::TypeText { text }) if self.dialogue.quotes_instructions(text))
        {
            return Err("The direct model tried to repeat private standing instructions.");
        }
        if let Some(action) = &reply.action {
            if self.steps >= MAX_STEPS {
                return Err(STEP_LIMIT);
            }
            self.dialogue.before_action(action, &intent)?;
        }
        if reply.action.is_none() {
            self.dialogue.answered(&reply.text);
        } else if intent == "sensitive_input"
            || matches!(reply.action, Some(kotodama_proto::Action::TypeText { .. }))
            || context::private(&reply.text)
        {
            self.dialogue.sensitive_step();
        }
        let after_interrupt = self.interrupt;
        let purpose = (matches!(reply.action, Some(kotodama_proto::Action::Click { .. }))
            && self.dialogue.can_resume()
            && !crate::safety::review_intent(&intent)
            && !reply.text.trim().is_empty()
            && reply.text.len() <= 192)
            .then(|| reply.text.trim().to_owned());
        for annotation in reply.annotations {
            out.push(ModelOutput::Annotation {
                annotation,
                after_interrupt,
            });
        }
        if !reply.text.trim().is_empty() {
            out.push(ModelOutput::Text {
                text: reply.text,
                // A proposed step is replaceable progress, never a final
                // answer. In particular it must not survive a budget stop.
                is_final: reply.action.is_none(),
            });
        }
        if let Some(action) = reply.action {
            self.steps += 1;
            self.next_id += 1;
            let action_id = if checkbox {
                format!("{DIRECT_CHECK_PREFIX}{}", self.next_id)
            } else {
                format!("direct-{}", self.next_id)
            };
            self.phase = Phase::Acting {
                id: action_id.clone(),
                kind: action.kind(),
                frame,
                purpose,
            };
            out.push(ModelOutput::Intent {
                intent,
                after_interrupt,
            });
            out.push(ModelOutput::Action {
                action_id,
                action,
                frame_seq: Some(frame),
                crop: None,
                after_interrupt: Some(after_interrupt),
            });
        } else {
            self.finish(out);
        }
        Ok(())
    }

    fn fail(&mut self, message: &'static str, out: &mut Vec<ModelOutput>) {
        // The missing instruction may have been Stop. Keep the diagnostic
        // visible, but never let a bare retry start another desktop task.
        if (self.continuing || self.resumable)
            && matches!(
                self.phase,
                Phase::Listening | Phase::Audio(_) | Phase::Transcribing
            )
        {
            self.disarm_task(out);
            out.push(ModelOutput::Error {
                message: format!("已停手。{message}"),
            });
            self.finish(out);
            return;
        }
        self.resumable = self.continuing
            && self.dialogue.can_resume()
            && matches!(
                self.phase,
                Phase::Thinking(_) | Phase::Sketching | Phase::NeedFrame(_)
            )
            && (provider::recoverable(message)
                || matches!(
                    message,
                    MISSING_FRAME
                        | STEP_LIMIT
                        | dialogue::BAD_REPLY
                        | dialogue::NULL_INTENT
                        | dialogue::PARTIAL_MARK
                ));
        let message = if self.resumable {
            self.fresh_only();
            let cause = match message {
                MISSING_FRAME => "未获取到新画面",
                STEP_LIMIT => "已到单轮操作上限",
                _ => "模型没有返回完整可用的下一步",
            };
            format!(
                "{}{cause}，请检查当前画面后说或输入「继续」。\n{message}",
                kotodama_proto::DIRECT_TASK_PAUSED
            )
        } else {
            self.dialogue.clear();
            message.into()
        };
        out.push(ModelOutput::Error { message });
        self.finish(out);
    }

    fn finish(&mut self, out: &mut Vec<ModelOutput>) {
        self.pending_checks = None;
        self.phase = Phase::Idle;
        self.continuing = false;
        self.deferred_speech = None;
        if self.speech.speaking() || self.speech.has_stream() {
            self.speech.clear();
        }
        out.push(ModelOutput::TurnDone {
            after_interrupt: Some(self.interrupt),
        });
    }
}

async fn run(mut session: Session, end: BackendEnd, service: Service) {
    let BackendEnd {
        mut input,
        video,
        events,
    } = end;
    session.video = video;
    let mut jobs: JoinSet<(u64, Vec<u64>, Outcome<checks::Decision>)> = JoinSet::new();
    let mut live = Arc::new(());
    let mut preview = preview::Preview::default();
    let mut out = Vec::new();
    let mut waiting_for_budget = false;
    let (checks, mut retry_checks) = tokio::sync::mpsc::channel::<RetryCheck>(2);
    let mut retry_permit: Option<tokio::sync::oneshot::Sender<()>> = None;
    loop {
        let revision = session.revision;
        let mut check_budget = false;
        let deadline = match session.phase {
            Phase::NeedFrame(deadline) => Some(deadline),
            _ => None,
        };
        let allow_at = if deadline.is_some() {
            session.pending_checks.as_ref().and_then(|p| p.ready)
        } else {
            None
        };
        let result = tokio::select! {
            biased;
            _ = events.closed() => return,
            msg = input.recv() => match msg {
                None | Some(ModelIn::Control(ModelInput::SessionEnd)) => break,
                Some(ModelIn::Control(msg)) => session.control(msg, &mut out),
                Some(ModelIn::DirectText { text, last_frame_seq }) => {
                    session.typed(&text, last_frame_seq, &mut out)
                }
                Some(ModelIn::DirectResumeBudget { last_frame_seq }) => {
                    session.resume_budget(Some(last_frame_seq), &mut out);
                    Ok(())
                }
                Some(ModelIn::DirectReview(action_id)) => {
                    session.review(&action_id);
                    Ok(())
                }
                Some(ModelIn::ContinueDecision(id)) => {
                    if id == revision && waiting_for_budget {
                        waiting_for_budget = false;
                        if let Some(permit) = retry_permit.take() {
                            let _ = permit.send(());
                        }
                    }
                    Ok(())
                }
                Some(ModelIn::Audio(audio)) => {
                    session.speech.push(audio);
                    #[cfg(target_os = "macos")]
                    if session.speech.has_local_lead_in() {
                        preview::warm_up();
                    }
                    Ok(())
                }
                Some(ModelIn::Crop(_)) => Ok(()),
            },
            update = session.speech.next(), if session.speech.has_stream() && matches!(session.phase, Phase::Listening | Phase::Transcribing) => {
                match update {
                    Ok(dictation::Update::Partial(text)) => {
                        preview.partial(&session, &text, &mut out);
                        out.push(ModelOutput::UserTranscript { text, is_final: false });
                        Ok(())
                    }
                    Ok(dictation::Update::Final { text, confidence }) if matches!(session.phase, Phase::Transcribing) => {
                        session.speech.clear();
                        session.transcript(text, confidence, &mut out)
                    }
                    _ => Err(update.err().unwrap_or("本机听写提前结束，请重说一次。")),
                }
            },
            Some(mark) = preview.jobs.join_next(), if !preview.jobs.is_empty() => {
                if let Ok(Some(mark)) = mark {
                    preview.ready(&session, mark, &mut out);
                }
                Ok(())
            }
            Some(check) = retry_checks.recv() => {
                let cost = ModelOutput::TokenUsage { tokens: check.tokens };
                if events.send(ModelEvent::Output(cost)).await.is_err() {
                    return;
                }
                if check.revision == revision {
                    retry_permit = Some(check.permit);
                    check_budget = true;
                }
                Ok(())
            }
            Some(done) = jobs.join_next(), if !jobs.is_empty() => match done {
                Ok((id, usage, reply)) => {
                    let accepted = id == revision;
                    let transcribing = accepted && matches!(session.phase, Phase::Transcribing);
                    let result = if accepted {
                        reply.and_then(|response| match response {
                            checks::Decision::Text(text) => session.complete(text, &mut out),
                            checks::Decision::Fallback(text, boxes) => session.complete_vision(&text, &boxes, &mut out),
                            checks::Decision::Check(pick) => session.complete_pick(pick, &mut out),
                        })
                    } else {
                        Ok(None)
                    };
                    // Register the final spoken goal (and its review rules)
                    // before its cost can suspend the turn. No desktop output
                    // is sent until the gateway has counted all charges.
                    if transcribing && matches!(out.first(), Some(ModelOutput::UserTranscript {is_final:true,..}))
                        && events.send(ModelEvent::Output(out.remove(0))).await.is_err() {
                        return;
                    }
                    check_budget = accepted && result.is_ok()
                        && matches!(session.phase, Phase::NeedFrame(_))
                        && usage.iter().any(|&tokens| tokens != 0);
                    // Charges belong to HTTP requests, including superseded
                    // and unusable replies, not to accepted desktop actions.
                    for tokens in usage {
                        if events.send(ModelEvent::Output(ModelOutput::TokenUsage { tokens })).await.is_err() {
                            return;
                        }
                    }
                    match result {
                        Ok(Some(event)) => {
                            if events.send(event).await.is_err() {
                                return;
                            }
                            Ok(())
                        }
                        Ok(None) => Ok(()),
                        Err(e) => Err(e),
                    }
                }
                Err(e) if e.is_panic() => Err("Direct model worker stopped"),
                _ => Ok(()),
            },
            _ = tokio::time::sleep_until(deadline.unwrap_or_else(Instant::now)), if deadline.is_some() => Err(MISSING_FRAME),
            _ = tokio::time::sleep_until(allow_at.unwrap_or_else(Instant::now)), if allow_at.is_some() => {
                if let Some(list) = &mut session.pending_checks {
                    list.ready = None;
                }
                Ok(())
            },
            frame = session.video.take() => match frame {
                Some((frame, _)) => {session.frame(frame); Ok(())},
                None => break,
            },
        };
        if session.revision != revision {
            waiting_for_budget = false;
            retry_permit = None;
            live = Arc::new(());
            preview.clear(&session, &mut out);
            preview.request(&session);
        }
        if let Err(message) = result {
            session.fail(message, &mut out);
        }
        preview.refresh(&session, &mut out);
        for output in out.drain(..) {
            let event = match output {
                ModelOutput::Error { message } => ModelEvent::DirectError {
                    after_interrupt: session.interrupt,
                    message,
                },
                other => ModelEvent::Output(other),
            };
            if events.send(event).await.is_err() {
                return;
            }
        }
        if check_budget {
            waiting_for_budget = true;
            let check = ModelEvent::CheckBudget {
                revision: session.revision,
                after_interrupt: session.interrupt,
            };
            if events.send(check).await.is_err() {
                return;
            }
        }
        // A running blocking HTTP call cannot be preempted. Allow a new
        // correction to overtake it, cap resource use, discard old revisions.
        let pacing = matches!(session.phase, Phase::NeedFrame(_))
            && session
                .pending_checks
                .as_ref()
                .is_some_and(|p| p.ready.is_some());
        if !pacing && !waiting_for_budget && input.is_empty() && jobs.len() < 2 {
            session.take_latest();
            if let Some(request) = session.request() {
                let work = session.selection_work();
                let service = service.clone();
                let revision = session.revision;
                let live = Arc::downgrade(&live);
                let mut usage = WorkerCharges {
                    revision,
                    checks: checks.clone(),
                    remaining: Vec::new(),
                };
                jobs.spawn_blocking(move || {
                    let reply = work.decide(request, &service, &live, &mut usage);
                    (revision, usage.remaining, reply)
                });
            }
        }
    }
    let _ = events.send(ModelEvent::Closed(None)).await;
}

#[cfg(test)]
mod tests;
