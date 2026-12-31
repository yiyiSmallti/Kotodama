//! Embedded, one-action-at-a-time vision loop. HTTP jobs never own the event
//! channel. Only the session can turn a current response into a desktop action.

mod anticipation;
pub(crate) mod apps;
mod aside;
pub(crate) fn progress_request(text: &str) -> bool {
    aside::progress(text)
}
mod audio;
mod continuation;
mod conversation;
pub(crate) use anticipation::complete_phrase;
mod checks;
mod context;
mod dialogue;
mod dictation;
mod during_speech;
mod early;
pub(crate) mod early_nav;
mod recall;
pub(crate) use during_speech::{NAV_ID, SCROLL_ID};
pub(crate) use early::SpokenScroll;
mod harness;
mod navigation;
mod paging;
mod perception;
mod preview;
mod provider;
#[cfg(target_os = "macos")]
mod readback;
mod scene;
mod sequence;
mod sketch;
#[cfg(test)]
mod sketch_flow_tests;
mod steering;
mod streaming;
mod tools;
mod tracking;
mod vision;
pub(crate) mod voice;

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
    side_question(text)
        || command.eq_ignore_ascii_case("/guide")
        || text.to_ascii_lowercase().contains("walk me through")
        || context::guidance(text)
        || anticipation::explanatory(text)
}

pub(crate) fn side_question(text: &str) -> bool {
    recall::requested(text) || aside::question(text).is_some()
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
    // Only a current, explicitly spoken Flash question may request SSE.
    // Ordinary calls and clients that only collect charges stay on JSON.
    fn wants_stream(&self) -> bool {
        false
    }
    fn delta(&mut self, _text: &str) {}
    fn rate_limit(&mut self, _seconds: u32) {}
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
    retry_after: Option<u32>,
    feed: Option<streaming::Feed>,
}

impl Charges for WorkerCharges {
    fn wants_stream(&self) -> bool {
        self.feed.is_some()
    }
    fn delta(&mut self, text: &str) {
        if let Some(feed) = &mut self.feed {
            feed.push(text);
        }
    }

    fn rate_limit(&mut self, seconds: u32) {
        self.retry_after = Some(seconds);
    }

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
    options: super::DirectOptions,
) -> anyhow::Result<()> {
    let super::DirectOptions {
        app_lookup,
        strict_frame,
        voice_replies,
        speech_prefetch,
        early_scroll,
        early_navigation,
        visual_recall,
    } = options;
    let provider = Provider::new(cfg)?;
    cfg.validate()?;
    let speech = Speech::configured(
        &cfg.speech_language,
        std::env::var("KOTODAMA_TRANSCRIPTION_MODEL").ok(),
    );
    let mut session = Session::new(start, speech)?;
    session.flash = provider::is_flash(&cfg.model);
    session.strict_frame = strict_frame;
    session.app_lookup = app_lookup && strict_frame;
    // Begin loading local labels while the person is still getting ready.
    // Warm-up sees only a generated blank image, never a desktop frame.
    #[cfg(target_os = "macos")]
    if session.flash && strict_frame && session.dialogue.platform.eq_ignore_ascii_case("macos") {
        preview::warm_up();
    }
    session.speech_prefetch = cfg!(target_os = "macos") && speech_prefetch && session.flash;
    session.early_scroll =
        cfg!(target_os = "macos") && session.flash && strict_frame && early_scroll;
    session.early_navigation =
        cfg!(target_os = "macos") && session.flash && strict_frame && early_navigation;
    session.visual_recall =
        cfg!(target_os = "macos") && session.flash && strict_frame && visual_recall;
    session.voice_replies =
        cfg!(target_os = "macos") && voice_replies && cfg.speech_language != "off";
    tokio::spawn(run(
        session,
        end,
        Arc::new(move |request, live, usage| {
            if let Request::Vision {
                previous: Some(ref frame),
                ..
            } = request
            {
                if !conversation::allow_history(frame) {
                    return Ok(r#"{"text":"无法安全核对刚才的画面，没有发送历史截图。"}"#.into());
                }
                if live.strong_count() == 0 {
                    return Err("Request superseded.");
                }
            }
            provider.call(request, live, usage)
        }),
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
    Tool {
        id: String,
        name: String,
        input: serde_json::Value,
        until: Instant,
    },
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
    // Once a task pauses, resuming it is explicit and separate from
    // both budget approval and an ordinary Stop.
    resumable: bool,
    flash: bool,
    strict_frame: bool,
    app_lookup: bool,
    opening: Option<apps::Command>,
    tools: tools::Tools,
    search: apps::search::Search,
    correcting_reply: bool,
    voice_replies: bool,
    speech_prefetch: bool,
    early_scroll: bool,
    early_navigation: bool,
    visual_recall: bool,
    recall_frame: Option<Arc<VideoFrame>>,
    // The live task never becomes an attachment to a temporary question.
    aside: Option<Box<Dialogue>>,
    read_scroll: during_speech::Scroll,
    spoken: bool,
    // Taken exactly once at the corresponding TurnDone, never on failure.
    narration: Option<String>,
    progress_voice: Option<String>,
    // Debounced continuation of a single locally identified checkbox list.
    // Never put deferred items in the gateway's approval or action queue.
    pending_checks: Option<checks::Pending>,
    route: sequence::Route,
    skip_checks: bool,
    scene: scene::Scene,
    perception: perception::Perception,
    continuation: continuation::Continuation,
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
            app_lookup: false,
            opening: None,
            tools: Default::default(),
            search: Default::default(),
            correcting_reply: false,
            voice_replies: false,
            speech_prefetch: false,
            early_scroll: false,
            early_navigation: false,
            visual_recall: false,
            recall_frame: None,
            aside: None,
            read_scroll: Default::default(),
            spoken: false,
            narration: None,
            progress_voice: None,
            pending_checks: None,
            route: Default::default(),
            skip_checks: false,
            scene: scene::Scene::default(),
            perception: Default::default(),
            continuation: Default::default(),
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
            self.perception.reset();
            self.pending_checks = None;
            self.route = Default::default();
            return;
        }
        self.refresh_continuation(&frame);
        let frame = Arc::new(frame);
        if self.flash
            && self.dialogue.platform.eq_ignore_ascii_case("macos")
            // The latest frame may arrive after VAD ended but before
            // recognition completed. Keep the same local observation
            // generation until we classify or discard that utterance.
            && (self.continuing
                || self.visual_recall && !self.resumable && self.interruption != Interruption::Stopped
                || self.speech.speaking()
                || matches!(self.phase, Phase::Audio(_) | Phase::Transcribing))
            && (!self.continuing || self.dialogue.can_resume())
            && !matches!(self.phase, Phase::Paused | Phase::FinishedAtLimit)
        {
            if self.visual_recall {
                self.perception.observe_with_recall(frame.clone());
            } else {
                self.perception.observe(frame.clone());
            }
        }
        self.latest = Some((frame, Instant::now()));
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
            // A local launch must be the first step. Do not race it with
            // vision, but still allow transcription of an interruption.
            Phase::NeedFrame(_)
                if self.document_save_pending()
                    || self.document_inspection_pending()
                    || self.opening.as_ref().is_some_and(|c| !c.optional)
                    || self.search == apps::search::Search::Browser =>
            {
                None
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
                let image = image.clone();
                self.observe_continuation(&image);
                if self.flash && (self.steps == 0 || self.single_click()) {
                    self.scene.source(&image);
                }
                self.phase = Phase::Thinking(image.seq);
                let mut request = self.dialogue.request(
                    image.clone(),
                    self.teaching || self.dialogue.guidance,
                    self.speed,
                );
                if let Request::Vision {
                    system,
                    previous,
                    speed,
                    ..
                } = &mut request
                {
                    if let Some(frame) = &self.recall_frame {
                        *previous = Some(frame.clone());
                        dialogue::add_hint(system, recall::prompt());
                        return Some(request);
                    }
                    if !self.teaching && !self.dialogue.guidance {
                        dialogue::add_hint(system, &format!(
                            "\nOn this screenshot use integer pixels x=0..{}, y=0..{} inclusive. Never use normalized coordinates or native display pixels. Click count 1..3, scroll amount 1..30, key repeat 1..10, wait 1..5000 ms.",
                            image.width.saturating_sub(1), image.height.saturating_sub(1)
                        ));
                        // Keep Balanced's output budget. Only lower the optional
                        // reasoning effort on ordinary navigation decisions.
                        if self.speed == ModelSpeed::Balanced
                            && self.routine_navigation()
                            && !self.tools.planning
                        {
                            *speed = ModelSpeed::Fast;
                        }
                    }
                    if self.flash && self.dialogue.can_resume() {
                        if let Some(hint) = self.perception.hint(&image) {
                            dialogue::add_hint(system, &hint);
                        }
                    }
                    if self.spoken && self.dialogue.can_resume() {
                        dialogue::add_hint(system, "\nThe Mac will read your final text aloud locally. For a spoken answer, give a concise, natural reply in the text field in the user's language (ideally under 45 Chinese characters or 25 words, unless more detail was requested). Never recite coordinates, repeat the question or discuss voice capabilities. Keep the requested annotations, JSON format and safety rules. Do not read private data or proposed actions aloud.");
                    }
                    if self.list_task() {
                        dialogue::add_hint(system, "\nFor this selection task use precise intent names when applicable: select_item for one selection, next_page for paging forward, open_review for the review screen, save_draft only for explicitly requested local drafts. Never classify a submission, upload, or other commitment as navigation or a draft.");
                    } else if self.flash
                        && self.strict_frame
                        && !self.teaching
                        && self.dialogue.standalone_request()
                    {
                        dialogue::add_hint(system, "\nFor read-only browsing use this fixed action vocabulary. Every click that only opens or views content or moves to another part of it MUST use exactly \"intent\":\"navigate\". Every wheel step uses \"intent\":\"scroll\". Never append target names, numbers or qualifiers to these values. A short purpose in text is optional and must NEVER replace the action. If you intend to click, always include the single click object. Finish with the verified result, a question or a blocker, never an instruction to yourself. This vocabulary does not apply to changing settings or data, confirmations, commitments or other operations: give those a specific accurate intent and keep all safety checks.");
                    }
                    if self.stream_explanation() {
                        dialogue::add_hint(system, streaming::HINT);
                    }
                    if self.flash && self.dialogue.count_question() {
                        dialogue::add_hint(
                            system,
                            r#"
Read only the current visible count. Return just {"text":"the count and its unit"} in the user's language. No bare number, marks or inputs. If unclear, say so in "text". Do not infer the count from actions."#,
                        );
                    }
                    if self.correcting_reply
                        && self.tools.repair_read.is_none()
                        && !self.tools.repair_click
                        && self.tools.repair_literal.is_none()
                        && !self.tools.lookup_submitted()
                    {
                        dialogue::add_hint(system, "\nYour previous proposal was discarded. An action caption lacked its action, the intent was null or contained a destination name, a mark was incomplete, the format was invalid or a selection label included an exclusion. No input was sent. Do not repeat exclusions or plans in action captions. Reassess this new image. Return one valid JSON object using only the specified fields. For an action, omit annotations and provide a specific non-null string intent. For a click solely to browse a page or view a picture, use exactly \"navigate\" without any other words. Never relabel another operation.");
                    }
                }
                self.offer_tools(&mut request);
                if let Request::Vision { tokens, tools, .. } = &mut request {
                    if tools.contains(&"finish_task") {
                        *tokens = (*tokens).max(2048);
                    }
                }
                if self.tools.harness.repair == Some("empty_output_limit") {
                    if let Request::Vision { tokens, speed, .. } = &mut request {
                        *tokens = (*tokens).saturating_mul(2).min(4096);
                        *speed = self.speed;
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
        self.aside = None;
        self.recall_frame = None;
        self.perception.reset();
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
        self.opening = None;
        self.tools.reset();
        self.search = Default::default();
        self.reset_continuation();
        self.pending_checks = None;
        let prior = std::mem::take(&mut self.route);
        self.skip_checks = false;
        self.correcting_reply = false;
        self.deferred_speech = None;
        if self.restore_task() {
            self.continuing = true;
        }
        let original = text.trim();
        let mut text = original;
        let resumable = std::mem::take(&mut self.resumable);
        let active = self.continuing || resumable;
        let spoken = matches!(source, InputSource::Spoken { .. });
        self.spoken = self.voice_replies && spoken && voice::requested(text);
        self.narration = None;
        self.progress_voice = None;
        self.read_scroll = Default::default();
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
        let clear_speech = !matches!(source, InputSource::Spoken { confidence: Some(score) } if !score.is_finite() || score < 0.45);
        if clear_speech && progress_request(text) {
            if active {
                self.resumable = resumable;
                self.report_progress(source, resumable, out);
            } else {
                self.local_reply("当前没有正在执行的任务。", out);
            }
            return Ok(());
        }
        if clear_speech && self.ask_separately(text, active, out)? {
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
            self.perception.reset();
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
        // A deletion of a single remaining, explicitly authorized view is
        // unambiguous. Keep the broad privacy classification for every
        // other use of “跳过”, especially attempts to skip a review.
        let skip = match &prior {
            sequence::Route::Editing(p) | sequence::Route::Running(p) if active => {
                p.skip_correction(text)
            }
            _ => None,
        };
        self.dialogue
            .user(skip.as_deref().unwrap_or(text), self.continuing)?;
        // Once a turn is read-only it stays so across preference changes
        // and budget approval. Only a new user request may start acting.
        self.dialogue.guidance |= self.teaching;
        if !self.dialogue.can_resume() {
            self.perception.reset();
        }
        if self.app_lookup
            && self.strict_frame
            && !active
            && clear_speech
            && !self.dialogue.guidance
            && !self.teaching
            && self.dialogue.platform.eq_ignore_ascii_case("macos")
            && !matches!(self.phase, Phase::Acting { .. })
        {
            self.opening = apps::parse(original);
            self.tools.planning = self.opening.as_ref().is_some_and(|cmd| cmd.more);
        }
        if self.opening.is_some() || was_guiding && !self.dialogue.guidance {
            self.require_frame_after_input(source);
        } else {
            self.arm_route(prior, active, source);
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
        self.opening = None;
        self.tools.reset();
        self.search = Default::default();
        if !matches!(reason, "barge_in" | "new_user_text") || !self.visual_recall {
            self.perception.reset();
        }
        if reason != "budget" {
            self.recall_frame = None;
            if !matches!(reason, "barge_in" | "new_user_text" | "mode_change") {
                self.aside = None;
            }
        }
        self.read_scroll = Default::default();
        self.reset_continuation();
        self.spoken = false;
        self.narration = None;
        self.progress_voice = None;
        self.pending_checks = None;
        if matches!(reason, "new_user_text" | "barge_in")
            && self.continuing
            && (matches!(self.phase, Phase::NeedFrame(_))
                || (matches!(self.phase, Phase::Thinking(_))
                    && matches!(self.route, sequence::Route::Editing(_))))
        {
            self.route.hold();
        } else {
            self.route = Default::default();
        }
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
        if self.continuing
            && progress_request(text)
            && matches!(
                self.phase,
                Phase::Acting { .. } | Phase::Thinking(_) | Phase::Sketching | Phase::NeedFrame(_)
            )
        {
            out.push(ModelOutput::Text {
                text: self.progress_text(),
                is_final: true,
            });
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
                self.route = Default::default();
                self.search = Default::default();
                self.dialogue.reviewed_click();
                self.reset_continuation();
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
                    self.reset_continuation();
                    self.pending_checks = None;
                    self.route = Default::default();
                    self.teaching = teaching;
                    if teaching {
                        self.tools.reset();
                        self.opening = None;
                        self.search = Default::default();
                    }
                    self.speed = model_speed;
                    self.read_scroll.disarm();
                    if self.continuing {
                        self.dialogue.guidance |= teaching;
                    }
                    if matches!(self.phase, Phase::Thinking(_) | Phase::Sketching) {
                        self.revision += 1;
                        self.need_frame();
                    }
                }
            }
            ModelInput::WorkspaceTools { tools } => self.tools.workspace(tools),
            ModelInput::WorkspaceResult { req_id, result } => self.tool_result(req_id, result, out),
            ModelInput::ResumeBudget => self.resume_budget(None, out),
            _ if matches!(self.phase, Phase::Paused) => (),
            ModelInput::UserText { text, .. } => {
                self.typed(&text, None, out)?;
            }
            ModelInput::SpeechStart { .. } => {
                self.reset_continuation();
                self.pending_checks = None;
                self.route.hold();
                self.note_superseded_speech();
                self.revision += 1;
                self.deferred_speech = None;
                self.read_scroll = Default::default();
                self.speech.start();
                if !matches!(self.phase, Phase::Acting { .. }) {
                    self.phase = Phase::Listening;
                }
            }
            ModelInput::SpeechEnd { .. } if self.speech.speaking() => {
                self.read_scroll.disarm();
                let recording = self.speech.end();
                if matches!(self.phase, Phase::Acting { .. }) {
                    self.deferred_speech = Some(recording);
                } else {
                    self.begin_transcription(recording)?;
                }
            }
            ModelInput::ActionResult(result)
                if result.action_id.starts_with(SCROLL_ID)
                    || result.action_id.starts_with(NAV_ID) =>
            {
                self.scroll_result(&result, out)?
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
        let acknowledged = result.status == ActionStatus::Done
            && result.error.is_none()
            && result
                .after_frame_seq
                .is_some_and(|seq| at_least(seq, frame.wrapping_add(1)));
        self.tools.receipt(&result, acknowledged);
        if acknowledged && matches!(kind, "click" | "key") {
            self.tools.browser = false;
        }
        if id.starts_with("direct-doc-") && self.tools.document != tools::Document::Off {
            let saved = id.starts_with("direct-doc-save-");
            if !acknowledged {
                let message = match (saved && self.tools.document==tools::Document::Edited, self.dialogue.in_english()){
                    (true,true)=>"The edit was verified, but saving could not be confirmed. I stopped. Check the original document before retrying.",
                    (true,false)=>"已读回修改后的文稿，但无法确认保存状态。我已停手，请检查原文稿，避免重复修改。",
                    (false,true)=>"I could not verify the document, focus or edit. I stopped. Check the original document before retrying.",
                    (false,false)=>"未能核实文稿、焦点或编辑结果。已停手，请检查当前文稿，避免重复写入。",
                };
                self.stop(message, out);
                return Ok(());
            }
            if saved || !self.tools.save_requested {
                // Both edit and save receipts require a successful local
                // readback. A screenshot taken after replacement cannot prove
                // the original wording. Report the acknowledged change once.
                self.dialogue.action_result(Some(result.status));
                let message = self
                    .tools
                    .verified_document_result(saved, self.dialogue.in_english());
                self.local_reply(&message, out);
                return Ok(());
            }
            self.tools.document = tools::Document::Edited;
            out.push(ModelOutput::Text {
                text: "已读回并核对文稿".into(),
                is_final: false,
            });
        }
        if self.pending_checks.is_some() && result.status == ActionStatus::Done && !acknowledged {
            self.dialogue.action_result(None);
            return self.route_pause(out).map(|_| ());
        }
        if acknowledged {
            if let Some(pending) = &mut self.pending_checks {
                pending.accept_receipt(&result);
            }
        } else {
            self.pending_checks = None;
        }
        let opened = if id.starts_with(apps::ID) {
            self.opening.take()
        } else {
            None
        };
        if !acknowledged {
            if self.tools.missing && kind == "type_text" && result.status == ActionStatus::Done {
                self.stop("输入回执未确认，已停止后续操作。", out);
                return Ok(());
            }
            if self.search == apps::search::Search::Focus
                && matches!(result.status, ActionStatus::Done | ActionStatus::Stale)
            {
                self.stop("没有确认浏览器地址栏已聚焦，已停止输入。", out);
                return Ok(());
            }
            self.search = Default::default();
        } else if opened
            .as_ref()
            .is_some_and(|c| c.more && c.app == kotodama_proto::MacApp::DefaultBrowser)
            && self.dialogue.standalone_request()
        {
            // A locally verified missing app with an authorized public
            // lookup has no known page. Focus the location bar once. This
            // never supplies a query or qualifies for the literal-search
            // submission exemption in Search::advance.
            self.search = if self.tools.missing {
                apps::search::Search::Browser
            } else {
                apps::search::Search::begin(self.dialogue.latest_request())
            };
        }
        let planned = matches!(self.route, sequence::Route::Running(_));
        self.route.receipt(id, &result);
        if planned
            && result.status == ActionStatus::Done
            && matches!(self.route, sequence::Route::Off)
        {
            // A malformed/late receipt is not evidence of an unexecuted
            // action. Do not retry even through the single-action fallback.
            self.dialogue.action_result(None);
            return self.route_pause(out).map(|_| ());
        }
        self.dialogue.action_result(Some(result.status));
        self.dialogue
            .navigation_receipt(opened.is_some(), acknowledged);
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
        self.record_continuation_result(&result, frame);
        if let Some(command) = &opened {
            if acknowledged && command.app == kotodama_proto::MacApp::DefaultBrowser {
                self.tools.browser = true;
            }
            if !self.speech.speaking()
                && self.deferred_speech.is_none()
                && !self.teaching
                && !self.dialogue.guidance
                && self.app_lookup
                && self.strict_frame
            {
                if let Some(next) = command.next(frame, &result) {
                    if next.app == kotodama_proto::MacApp::DefaultBrowser
                        && matches!(command.app, kotodama_proto::MacApp::Installed(_))
                    {
                        self.tools.missing = true;
                        out.push(ModelOutput::Text {
                            text: "未找到本机应用，正在打开默认浏览器继续查询".into(),
                            is_final: false,
                        });
                    }
                    self.require_frame(next.min_seq.unwrap());
                    self.opening = Some(next);
                    self.need_frame();
                    return Ok(());
                }
            }
            if let Some(message) = apps::problem(&result, acknowledged) {
                self.stop(message, out);
                return Ok(());
            }
        }
        match result.status {
            ActionStatus::Cancelled
                if result.error.as_deref() == Some(kotodama_proto::ACTION_PARTIAL_TAKEOVER) =>
            {
                self.stop("你已接管操作。上一步可能已部分执行，请检查结果。", out);
                return Ok(());
            }
            ActionStatus::Blocked | ActionStatus::Cancelled => {
                self.dialogue.clear();
                self.finish(out);
                return Ok(());
            }
            ActionStatus::Failed => {
                return Err("Desktop action failed. Check the screen before continuing.")
            }
            ActionStatus::Stale
                if result.error.as_deref() == Some(kotodama_proto::ACTION_TARGET_BUSY) =>
            {
                // The executor waited for the physical hand to rest. A valid
                // local handoff is not another stale video observation.
                self.stale = 0;
                self.fresh_only();
                self.dialogue.remember("The user briefly took over. The proposed input was not sent. Reassess what remains on the new screen, including anything the user completed. Never replay the old coordinates.".into());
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
        } else if opened.is_some_and(|c| !c.more) && result.status == ActionStatus::Done {
            let message = if self.dialogue.in_english() {
                "The launch request was sent."
            } else {
                "已发出打开应用的指令。"
            };
            self.dialogue.answered(message);
            self.local_reply(message, out);
        } else if result.status == ActionStatus::Stale
            && kind == "click"
            && self.dialogue.click_once_only()
        {
            self.stop("点击前画面或输入状态已变化，未点击。请确认目标位置。", out);
        } else if result.status == ActionStatus::Done
            && kind == "click"
            && matches!(self.route, sequence::Route::Off)
            && (self.single_click() || self.dialogue.click_once_only())
        {
            // One requested click is one input, even when a second button
            // with the same label appears. A receipt proves dispatch only,
            // never success of an application workflow.
            let text = if acknowledged {
                "已执行一次点击。"
            } else {
                "已收到点击回执，但没有确认新画面。请检查结果。"
            };
            self.dialogue.answered(text);
            self.local_reply(text, out);
        } else {
            self.need_frame();
        }
        Ok(())
    }

    fn can_repair_click(&self) -> bool {
        self.steps == 0
            && self.strict_frame
            && self.app_lookup
            && self.dialogue.click_once_only()
            && self.tools.offered.as_slice() == ["click"]
    }

    fn can_recheck(&self, error: &str) -> bool {
        if self.correcting_reply
            || self.steps >= self.step_limit()
            || self.stale != 0
            || self.teaching
            || self.recall_frame.is_some()
        {
            return false;
        }
        if (self.tools.repair_click
            || self.tools.repair_read.is_some()
            || self.tools.repair_literal.is_some())
            && error == dialogue::BAD_REPLY
            && !self.dialogue.guidance
        {
            return true;
        }
        if error == dialogue::BAD_REPLY
            && ((self.lookup_name().is_some() && self.tools.offered.contains(&"type_service_name"))
                || (self.tools.reviewed_return() && self.tools.offered.contains(&"press_key")))
        {
            return true;
        }
        if self.app_lookup
            && self.strict_frame
            && !self.dialogue.guidance
            && self.speed != ModelSpeed::Thorough
            && error == dialogue::BAD_REPLY
            && (self.search.retry(self.dialogue.latest_request(), None)
                || self.opening.as_ref().is_some_and(|c| c.optional))
        {
            return true;
        }
        if self.tools.document != tools::Document::Off
            && error == dialogue::BAD_REPLY
            && !self.dialogue.guidance
        {
            return true;
        }
        if !self.dialogue.can_recheck_format() {
            return false;
        }
        match error {
            dialogue::NULL_INTENT | dialogue::PARTIAL_MARK => true,
            dialogue::OUTSIDE_CLICK => {
                self.speed != ModelSpeed::Thorough
                    && (self.routine_navigation() || self.can_repair_click())
            }
            dialogue::BAD_REPLY => {
                // An explicit resume resets the per-turn cap, not the
                // acknowledged task history. A new task still has none.
                self.can_repair_click()
                    || self.dialogue.only_completed_clicks() && (self.steps > 0 || self.list_task())
                    || self.steps > 0
                        && self.app_lookup
                        && self.strict_frame
                        && self.speed != ModelSpeed::Thorough
                        && self.dialogue.after_local_open()
                    || self.steps == 0
                        && self.strict_frame
                        && self.speed != ModelSpeed::Thorough
                        && self.dialogue.platform.eq_ignore_ascii_case("macos")
                        && self.dialogue.is_new_navigation()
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
        if self.read_scroll.sent() {
            return self.scroll_transcript(text, confidence, out);
        }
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
        self.tools.harness.repair = Some(match error {
            _ if self.tools.repair_read.is_some() => "invalid_read_only_parameters",
            _ if self.tools.repair_click || self.tools.repair_literal.is_some() => {
                "invalid_intent_require_english_snake_case"
            }
            dialogue::NULL_INTENT => "missing_action_intent",
            dialogue::OUTSIDE_CLICK => "outside_current_image",
            _ if self.can_repair_click() => {
                "one_click_only_use_integer_image_pixels_and_snake_case_intent"
            }
            _ => "invalid_or_incomplete_single_action",
        });
        self.reobserve_proposal();
        Ok(None)
    }

    // Discard the entire proposal and anything queued before this
    // decision. Re-observe once, with no candidates or copied labels.
    fn reobserve_proposal(&mut self) {
        // An invalid intervening frame can clear latest. Still exclude the
        // source of the discarded proposal, including at sequence wrap.
        if let Phase::Thinking(seq) = self.phase {
            self.require_frame(seq.wrapping_add(1));
        }
        self.correcting_reply = true;
        self.pending_checks = None;
        self.route = Default::default();
        self.take_latest();
        self.fresh_only();
        self.need_frame();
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
        let repeated_field = self.tools.repeated_field();
        self.tools.harness.repair = None;
        let normalized = match self.tool_reply(text, frame, out) {
            Ok(response) => response,
            // A malformed typing intent is rejected before Reply::parse.
            // Check focus on this path too, before narrowing the tool list
            // for the one allowed correction. Keep the literal binding.
            Err(error)
                if self.tools.repair_literal.is_some()
                    && self.can_recheck(error)
                    && self.check_typing_focus(out)? =>
            {
                self.require_frame(frame.wrapping_add(1));
                self.correcting_reply = true;
                self.tools.harness.repair = Some("invalid_intent_require_english_snake_case");
                return Ok(None);
            }
            Err(error) => return self.reject_proposal(error),
        };
        let Some(text) = normalized.as_deref() else {
            self.correcting_reply = false;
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
        // No click ran. A result from the page that preceded a discarded
        // selection cannot establish that its destination was reached.
        if (self.tools.require_lookup_hit
            || (self.tools.repair_click && self.tools.lookup_submitted()))
            && reply.action.is_none()
            && !reply.text.contains(['?', '？'])
        {
            let message = if self.dialogue.in_english() {
                "The target was not verified. No click was sent."
            } else {
                "未能确认目标位置，已停手，本次点击未执行。"
            };
            self.stop(message, out);
            return Ok(None);
        }
        if self.recheck_lookup_point(frame, &reply)? {
            return Ok(None);
        }
        // A correction cannot switch tools, change the requested string,
        // or gain permission from a discarded label. All normal input
        // validation and approval gates remain in force.
        if std::mem::take(&mut self.tools.repair_click)
            && (!reply.annotations.is_empty() || (reply.action.is_some() && !reply.plain_click()))
        {
            return Err(dialogue::BAD_REPLY);
        }
        if let Some(range) = self.tools.repair_literal.take() {
            let same = match &reply.action {
                None => true,
                Some(kotodama_proto::Action::TypeText { text }) => {
                    self.dialogue.latest_request().get(range) == Some(text.as_str())
                }
                _ => false,
            };
            if !reply.annotations.is_empty() || !same {
                return Err(dialogue::BAD_REPLY);
            }
        }
        // Enforce the same rule for JSON desktop proposals as for functions.
        if repeated_field && matches!(reply.action, Some(kotodama_proto::Action::Click { .. })) {
            return Err(dialogue::BAD_REPLY);
        }
        if self.tools.typing_blocked()
            && matches!(reply.action, Some(kotodama_proto::Action::TypeText { .. }))
        {
            return self.reject_proposal(dialogue::BAD_REPLY);
        }
        if (self.opening.is_some()
            || self.lookup_name().is_some()
            || self.tools.lookup_typed
            || (self.tools.focused_query_typed()
                && !matches!(reply.action, Some(kotodama_proto::Action::Wait { .. })))
            || self.tools.document != tools::Document::Off
            || self.tools.harness.files_only
            || self.tools.repair_read.is_some())
            && (reply.action.is_some() || !reply.annotations.is_empty())
        {
            return self.reject_proposal(dialogue::BAD_REPLY);
        }
        // A successful lookup submission does not establish that the
        // destination opened. When the request also has follow-up work,
        // check an immediate completion once on a newer frame. Do not
        // replay the submission, carry over the answer or force a click.
        if self.tools.lookup_submitted()
            && !self.correcting_reply
            && self.strict_frame
            && self.app_lookup
            && self.steps < self.step_limit()
            && self.stale == 0
            && self.recall_frame.is_none()
            && !self.teaching
            && !self.dialogue.guidance
            && reply.action.is_none()
            && reply.annotations.is_empty()
            && !reply.text.trim().is_empty()
            && !reply.text.contains(['?', '？'])
            && apps::parse(self.dialogue.latest_request()).is_some_and(|cmd| cmd.more)
        {
            self.tools.harness.repair = Some("service_lookup_only_destination_unverified");
            self.reobserve_proposal();
            return Ok(None);
        }
        if self.tools.document == tools::Document::Ready {
            // No edit has been dispatched. A provider can return a final
            // answer before taking any action. Reassess once on a genuinely
            // newer frame, without reusing any content from that answer.
            if self.can_recheck(dialogue::BAD_REPLY) && !reply.text.contains(['?', '？']) {
                self.tools.harness.repair = Some("no_edit_dispatched");
                self.reobserve_proposal();
                return Ok(None);
            }
            self.local_reply(
                "本轮尚未修改文稿。请核对目标内容，必要时明确指定要更改的原文。",
                out,
            );
            return Ok(None);
        }
        if self.recall_frame.is_some() {
            // A historical reference cannot establish a current location,
            // become a permission, or supply coordinates to a later request.
            if reply.action.is_some()
                || !reply.annotations.is_empty()
                || reply.text.trim().is_empty()
                || context::private(&reply.text)
                || self.dialogue.quotes_instructions(&reply.text)
            {
                self.local_reply("历史画面只用于解释，无法核实这条回复。", out);
                return Ok(None);
            }
            if self.spoken {
                self.narration = voice::answer(&reply.text, false);
            }
            self.local_reply(&reply.text, out);
            return Ok(None);
        }
        if reply.action.is_some() {
            self.check_continuation_fields(text)?;
        }
        if self.malformed_view(&reply) {
            if self.correcting_reply {
                return Err(dialogue::BAD_REPLY);
            }
            self.reobserve_proposal();
            return Ok(None);
        }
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
        if self.correcting_reply
            && self.search != apps::search::Search::Off
            && !self
                .search
                .retry(self.dialogue.latest_request(), reply.action.as_ref())
        {
            return Err(dialogue::BAD_REPLY);
        }
        if let Some(kotodama_proto::Action::TypeText { text }) = &reply.action {
            if self.check_typing_focus(out)? {
                // Keep only the range of a short, non-sensitive literal.
                // If focus is confirmed, asking again must not turn into
                // a second click or a different string.
                if !reply
                    .intent
                    .as_deref()
                    .is_some_and(crate::safety::review_intent)
                {
                    self.tools.repair_literal = self.dialogue.literal_to_recheck(text, true);
                }
                return Ok(None);
            }
        }
        if self.check_repeated_focus(&reply, out)? {
            return Ok(None);
        }
        self.present(frame, reply, out)?;
        self.correcting_reply = false;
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
        let label = if pick.advance {
            if self.dialogue.in_english() {
                "Next page".to_owned()
            } else {
                "翻到下一页".to_owned()
            }
        } else if self.dialogue.in_english() {
            format!("Check item {}/{}", pick.number, pick.total)
        } else {
            format!("勾选本组第 {} 项，共 {} 项", pick.number, pick.total)
        };
        // Keep the original sequence. A later identical JPEG may have
        // been preceded by a transient dialog or a client-side change.
        let mut reply = Reply::checkbox(pick.point, label);
        if pick.advance {
            reply.intent = Some("next_page".into());
        }
        self.emit_reply(seq, reply, true, out)?;
        self.pending_checks = pick.pending.map(|p| *p);
        Ok(None)
    }

    fn emit_reply(
        &mut self,
        frame: u32,
        reply: Reply,
        strict: bool,
        out: &mut Vec<ModelOutput>,
    ) -> Outcome<()> {
        let intent = reply.intent.unwrap_or_default();
        let literal_query = self.strict_frame
            && self.app_lookup
            && intent == "type_query"
            && matches!(&reply.action, Some(kotodama_proto::Action::TypeText { text })
                if self.dialogue.literal_to_recheck(text, true).is_some());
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
            // A page turn in a selection was also gated by after_check.
            // Other strict actions (e.g. a navigation plan) are not selections.
            self.check_step_limit(
                frame,
                action,
                &intent,
                &reply.text,
                strict && self.list_task(),
            )?;
            if !self.tools.offered.is_empty() {
                if self.app_lookup && self.dialogue.platform.eq_ignore_ascii_case("macos") {
                    self.tools.harness.check_launcher(
                        action,
                        self.size,
                        self.dialogue.latest_request(),
                    )?;
                }
                self.tools.harness.before_input(action)?;
            }
            self.dialogue.before_action(action, &intent)?;
        }
        if reply.action.is_none() {
            if self.spoken && !reply.silent && intent.is_empty() && self.dialogue.can_resume() {
                let marked = !reply.annotations.is_empty();
                self.narration = voice::answer(&reply.text, marked).or_else(|| {
                    (marked && self.stream_explanation())
                        .then(|| voice::preview_description(&reply.text))?
                });
            }
            self.dialogue.answered(&reply.text);
        } else {
            let typing = matches!(reply.action, Some(kotodama_proto::Action::TypeText { .. }));
            if matches!(
                reply.action,
                Some(kotodama_proto::Action::EditDocument { .. })
            ) || intent == "sensitive_input"
                || context::private(&reply.text)
                || typing
                    && !reply
                        .action
                        .as_ref()
                        .is_some_and(|a| self.verified_literal(a))
            {
                self.dialogue.sensitive_step();
                self.perception.reset();
            } else if typing {
                self.perception.reset();
            }
        }
        // A typing caption is private for future conversation, but the
        // verb "type" alone says nothing about the literal being entered.
        // Query matching uses the user's text and the actual input only.
        if self.search == apps::search::Search::Focus
            && crate::safety::review_goal(&reply.text.to_ascii_lowercase())
        {
            self.search = Default::default();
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
        } else if let Some(action) = &reply.action {
            if !self.tools.offered.is_empty() {
                // Progress is replaceable. Do not echo keys, typed values,
                // model-authored planning notes or a speculative outcome.
                if let Some(label) = tools::progress_label(action, self.dialogue.in_english()) {
                    out.push(ModelOutput::Text {
                        text: label.into(),
                        is_final: false,
                    });
                }
            }
        }
        if let Some(action) = reply.action {
            self.tools.record(&action, &intent, literal_query);
            if !matches!(action, kotodama_proto::Action::LaunchApp { .. }) {
                self.opening = None;
            }
            self.steps += 1;
            self.next_id += 1;
            // A replacement must still refer to the newly observed screen
            // when dispatched, even if it spent time awaiting approval.
            let search_return =
                self.search
                    .advance(self.dialogue.latest_request(), &action, &intent);
            let action_id = if matches!(action, kotodama_proto::Action::EditDocument { .. }) {
                format!("direct-doc-edit-{}", self.next_id)
            } else if self.tools.document == tools::Document::Edited
                && self.tools.save_requested
                && matches!(&action,kotodama_proto::Action::Key{combo,repeat:1} if combo=="cmd+s")
            {
                format!("direct-doc-save-{}", self.next_id)
            } else if search_return {
                format!("{}{}", apps::search::ID, self.next_id)
            } else if matches!(action, kotodama_proto::Action::LaunchApp { .. }) {
                format!("{}{}", apps::ID, self.next_id)
            } else if strict
                || self.search != apps::search::Search::Off
                || (self.strict_frame && self.correcting_reply)
                || self.strict_continuation_step()
            {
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

    #[cfg(test)]
    fn fail(&mut self, message: &'static str, out: &mut Vec<ModelOutput>) {
        self.fail_request(message, None, out);
    }

    fn fail_request(
        &mut self,
        message: &'static str,
        retry_after: Option<u32>,
        out: &mut Vec<ModelOutput>,
    ) {
        let diagnostic = match (message, retry_after) {
            (provider::RATE_LIMIT, Some(seconds)) => {
                let delay = if seconds < 60 {
                    format!("{seconds} 秒")
                } else {
                    format!("{} 分钟", seconds.div_ceil(60))
                };
                format!("当前模型受限（HTTP 429），服务建议等待 {delay} 再试。")
            }
            _ => message.to_owned(),
        };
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
                message: format!("已停手。{diagnostic}"),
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
                        | dialogue::INVALID_ACTION
                        | dialogue::OUTSIDE_CLICK
                        | dialogue::NULL_INTENT
                        | dialogue::PARTIAL_MARK
                ));
        let message = if self.resumable {
            self.fresh_only();
            let cause = match message {
                MISSING_FRAME => "未获取到新画面",
                STEP_LIMIT => "已到单轮操作上限",
                dialogue::BAD_REPLY => "模型回复不符合单步操作格式，本步未执行",
                dialogue::INVALID_ACTION => "操作参数无效或位置超出画面，本步未执行",
                dialogue::OUTSIDE_CLICK => "点击位置超出画面，本步未执行",
                dialogue::NULL_INTENT => "模型未说明操作意图，本步未执行",
                dialogue::PARTIAL_MARK => "标注范围不完整，本步未执行",
                _ => "模型没有返回完整可用的下一步",
            };
            if message == provider::RATE_LIMIT {
                format!(
                    "{}{diagnostic}恢复后请核对画面，再点「继续执行」。",
                    kotodama_proto::DIRECT_TASK_PAUSED
                )
            } else {
                format!(
                    "{}{cause}，请检查当前画面后说或输入「继续」。\n{message}",
                    kotodama_proto::DIRECT_TASK_PAUSED
                )
            }
        } else {
            self.dialogue.clear();
            diagnostic
        };
        out.push(ModelOutput::Error { message });
        self.finish(out);
    }

    fn finish(&mut self, out: &mut Vec<ModelOutput>) {
        self.opening = None;
        self.tools.reset();
        self.search = Default::default();
        let sensitive = !self.dialogue.can_resume();
        if self.recall_frame.is_some() {
            self.dialogue.clear();
        }
        if self.restore_task() {
            self.resumable = true;
            self.fresh_only();
            out.push(ModelOutput::Error {
                message: conversation::RETURN.to_owned(),
            });
        }
        if !self.visual_recall
            || sensitive
            || self.resumable
            || self.interruption == Interruption::Stopped
        {
            self.perception.reset();
        }
        self.read_scroll = Default::default();
        self.reset_continuation();
        self.pending_checks = None;
        self.route = Default::default();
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

enum Ticket {
    Confirmed(u64, Option<u32>),
    Draft(u64),
}
type DecisionJob = (Ticket, Vec<u64>, Outcome<checks::Decision>);

async fn run(mut session: Session, end: BackendEnd, service: Service) {
    let BackendEnd {
        mut input,
        video,
        events,
    } = end;
    session.video = video;
    let mut jobs: JoinSet<DecisionJob> = JoinSet::new();
    let mut tracking = JoinSet::<scene::Located>::new();
    let mut live = Arc::new(());
    let mut preview = preview::Preview::default();
    let (segments, mut sentences) = tokio::sync::mpsc::channel::<streaming::Sentence>(8);
    let mut planner = anticipation::Planner::new(segments.clone());
    let mut out = Vec::new();
    // A final transcript advances revision while its partial's usage check
    // can still be in flight. A charge fence belongs to the interruption
    // epoch, with a distinct id for each handshake (including corrections).
    let mut budget_id = 0u64;
    let mut waiting_for_budget: Option<(u64, u64)> = None;
    let (checks, mut retry_checks) = tokio::sync::mpsc::channel::<RetryCheck>(2);
    let mut retry_permit: Option<tokio::sync::oneshot::Sender<()>> = None;
    loop {
        let revision = session.revision;
        let mut check_budget = false;
        let mut retry_after = None;
        let deadline = match session.phase {
            Phase::NeedFrame(deadline)
            | Phase::Tool {
                until: deadline, ..
            } => Some(deadline),
            _ => None,
        };
        let refresh_at = preview.deadline();
        let anticipate_at = planner.deadline();
        let scroll_at = session.read_scroll.deadline();
        let expires = planner.expires(&session);
        let watch_at = session.scene_deadline();
        let allow_at = if deadline.is_some() {
            session
                .pending_checks
                .as_ref()
                .and_then(|p| p.ready)
                .or_else(|| session.route.wait_until())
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
                    if waiting_for_budget == Some((id,session.interrupt)) {
                        waiting_for_budget = None;
                        if let Some(permit) = retry_permit.take() {
                            let _ = permit.send(());
                        }
                    }
                    Ok(())
                }
                Some(ModelIn::DirectDiscardLeadIn) => {
                    if !session.speech.speaking() && !session.speech.has_stream() {
                        session.speech.clear();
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
                Some(ModelIn::Crop(_) | ModelIn::WsBoundary { .. }) => Ok(()),
            },
            update = session.speech.next(), if session.speech.has_stream() && matches!(session.phase, Phase::Listening | Phase::Transcribing) => {
                match update {
                    Ok(dictation::Update::Partial(text)) => {
                        if session.early_scroll || session.early_navigation { session.take_latest(); session.consider_scroll(&text); }
                        planner.partial(&session,&text);
                        if !session.read_scroll.sent() {
                            preview.partial(&session, &text, &mut out);
                        }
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
            _ = tokio::time::sleep_until(scroll_at.unwrap_or_else(Instant::now)), if scroll_at.is_some() => {
                if waiting_for_budget.is_none() && jobs.is_empty() {
                    session.take_latest();
                    session.dispatch_scroll(&mut out);
                    if session.read_scroll.sent() {
                        preview.clear(&session, &mut out);
                    }
                } else {
                    session.read_scroll.disarm();
                }
                Ok(())
            },
            _ = tokio::time::sleep_until(expires.unwrap_or_else(Instant::now)), if expires.is_some() => Ok(()),
            _ = tokio::time::sleep_until(anticipate_at.unwrap_or_else(Instant::now)), if anticipate_at.is_some() && waiting_for_budget.is_none() => {
                session.take_latest();
                planner.launch(&session, &service, &mut jobs);
                Ok(())
            },
            _ = tokio::time::sleep_until(refresh_at.unwrap_or_else(Instant::now)), if refresh_at.is_some() => Ok(()),
            Some(mark) = preview.jobs.join_next(), if !preview.jobs.is_empty() => {
                if let Ok(Some(mark)) = mark {
                    preview.ready(&session, mark, &mut out);
                }
                Ok(())
            }
            _ = tokio::time::sleep_until(watch_at.unwrap_or_else(Instant::now)), if watch_at.is_some() => Ok(()),
            Some(result) = tracking.join_next(), if !tracking.is_empty() => {
                match result {
                    Ok(located) => {
                        let was_thinking=matches!(session.phase,Phase::Thinking(_));
                        let result=session.located(located,&mut out);
                        check_budget=was_thinking && matches!(session.phase,Phase::NeedFrame(_));
                        result
                    }
                    Err(e) if e.is_panic() => Err("Visual tracking worker stopped"),
                    _ => Ok(())
                }
            },
            Some(sentence) = sentences.recv() => {
                session.take_latest();
                planner.revalidate(&mut session);
                if (sentence.revision == revision || planner.confirmed_sentence(sentence.revision,revision))
                    && session.stream_explanation()
                    && session.fresh_explanation()
                    && matches!(session.phase, Phase::Thinking(_))
                    && !session.dialogue.quotes_instructions(&sentence.prefix)
                {
                    session.scene.guard_speech();
                    if events.send(ModelEvent::DirectSentence {
                        after_interrupt: session.interrupt, prefix: sentence.prefix
                    }).await.is_err() { return; }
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
                Ok((ticket, usage, reply)) => {
                    let mut click_frame=None;
                    let draft=matches!(ticket,Ticket::Draft(_));
                    if let Ticket::Draft(id)=ticket {
                        session.take_latest();
                        planner.revalidate(&mut session);
                        click_frame=planner.draft_click_frame(id);
                    }
                    let accepted=match ticket {
                        Ticket::Confirmed(id, delay) => {
                            if id == revision {
                                retry_after = delay;
                            }
                            id == revision
                        }
                        Ticket::Draft(id)=>planner.returned(id,&reply)==Some(revision),
                    };
                    let transcribing = accepted && matches!(session.phase, Phase::Transcribing);
                    let result = if draft && accepted && reply.is_err() {
                        session.need_frame();
                        Ok(None)
                    } else if accepted && matches!(reply, Err(provider::INCOMPLETE_STEP))
                        && matches!(session.phase, Phase::Thinking(_)) && session.tools.offered.contains(&"finish_task")
                        && session.can_recheck(dialogue::BAD_REPLY)
                    {
                        session.tools.harness.repair=Some("incomplete_step");
                        session.reobserve_proposal();
                        Ok(None)
                    } else if accepted && matches!(reply,Err(provider::EMPTY_LIMIT))
                        && matches!(session.phase, Phase::Thinking(_)) && !session.tools.offered.is_empty()
                        && session.can_recheck(dialogue::BAD_REPLY)
                    {
                        session.tools.harness.repair=Some("empty_output_limit");
                        session.reobserve_proposal();
                        Ok(None)
                    } else if accepted {
                        reply.and_then(|response| match response {
                            checks::Decision::Text(text) if click_frame.is_some() =>
                                session.commit_draft_click(click_frame.unwrap(), &text, &mut out).map(|_|None),
                            checks::Decision::Text(text) => session.complete(text, &mut out),
                            checks::Decision::Fallback(text, boxes) => session.complete_vision(&text, &boxes, &mut out),
                            checks::Decision::Check(pick) => session.complete_pick(pick, &mut out),
                            checks::Decision::Navigate(step)=>session.commit_route(*step,&mut out),
                            checks::Decision::Unverified=>session.route_pause(&mut out),
                            checks::Decision::Located(reply) => match session.phase {
                                Phase::Thinking(seq) if reply.action.is_none() && (session.teaching || session.dialogue.guidance) =>
                                    session.present(seq,*reply,&mut out).map(|_|None),
                                _ => Err("Unexpected local annotation"),
                            },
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
                    check_budget = (accepted || draft) && result.is_ok()
                        && (matches!(session.phase, Phase::NeedFrame(_)) || draft && !accepted && matches!(session.phase,Phase::Listening|Phase::Transcribing))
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
            _ = tokio::time::sleep_until(deadline.unwrap_or_else(Instant::now)), if deadline.is_some() => Err(if matches!(session.phase,Phase::Tool{..}) { "工作区工具未及时返回结果，已停止。" } else { MISSING_FRAME }),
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
            if waiting_for_budget.is_some_and(|(_, epoch)| epoch != session.interrupt) {
                waiting_for_budget = None;
            }
            retry_permit = None;
            live = Arc::new(());
            session.scene.reset(session.interrupt, &mut out);
            planner.revision(&session, revision, &out);
            preview.revised(&session, &mut out);
        }
        let was_examining = matches!(session.phase, Phase::Thinking(_));
        let result = result.and_then(|_| session.expire_scene(&mut out));
        check_budget |= was_examining && matches!(session.phase, Phase::NeedFrame(_));
        let result = result.and_then(|_| {
            if !check_budget && waiting_for_budget.is_none() && input.is_empty() {
                session.launch_if_ready(&mut out)?;
                session.bind_document_if_ready(&mut out)?;
                session.save_document_if_ready(&mut out)?;
            }
            Ok(())
        });
        if let Err(message) = result {
            session.scene.reset(session.interrupt, &mut out);
            session.fail_request(message, retry_after, &mut out);
        }
        planner.revalidate(&mut session);
        session.watch_scene(&mut tracking);
        if session.scene.take_voice_cut()
            && events
                .send(ModelEvent::DirectVoiceExpired {
                    after_interrupt: session.interrupt,
                })
                .await
                .is_err()
        {
            return;
        }
        preview.refresh(&session, &mut out);
        planner.render(&session, &mut out);
        for output in out.drain(..) {
            let event = match output {
                ModelOutput::TurnDone {
                    after_interrupt: Some(after_interrupt),
                } if session.narration.is_some() => ModelEvent::DirectVoice {
                    after_interrupt,
                    text: session.narration.take().unwrap(),
                },
                ModelOutput::Error { message } => ModelEvent::DirectError {
                    after_interrupt: session.interrupt,
                    note: if session.resumable
                        && session.strict_frame
                        && !session.teaching
                        && kotodama_proto::direct_pause_summary(&message).is_some()
                    {
                        session.dialogue.task_note()
                    } else {
                        None
                    },
                    message,
                },
                other => ModelEvent::Output(other),
            };
            if events.send(event).await.is_err() {
                return;
            }
        }
        if let Some(text) = session.progress_voice.take() {
            if events
                .send(ModelEvent::DirectProgressVoice {
                    after_interrupt: session.interrupt,
                    text,
                })
                .await
                .is_err()
            {
                return;
            }
        }
        if check_budget {
            budget_id = budget_id.wrapping_add(1);
            waiting_for_budget = Some((budget_id, session.interrupt));
            let check = ModelEvent::CheckBudget {
                revision: budget_id,
                after_interrupt: session.interrupt,
            };
            if events.send(check).await.is_err() {
                return;
            }
        }
        // A running blocking HTTP call cannot be preempted. Allow a new
        // correction to overtake it, cap resource use, discard old revisions.
        let pacing = matches!(session.phase, Phase::NeedFrame(_))
            && (session
                .pending_checks
                .as_ref()
                .is_some_and(|p| p.ready.is_some())
                || session.route.wait_until().is_some());
        if pacing && waiting_for_budget.is_none() && input.is_empty() {
            session.prepare_page();
        }
        if !pacing && waiting_for_budget.is_none() && input.is_empty() && jobs.len() < 2 {
            session.take_latest();
            if let Some(request) = session.request() {
                match planner.adopt(&session, &request) {
                    anticipation::Use::Fresh => {}
                    anticipation::Use::Pending => continue,
                    anticipation::Use::Ready(id, text) => {
                        jobs.spawn(async move {
                            (Ticket::Draft(id), vec![], Ok(checks::Decision::Text(text)))
                        });
                        continue;
                    }
                }
                let work = session.selection_work();
                let service = service.clone();
                let revision = session.revision;
                let live = Arc::downgrade(&live);
                let mut usage = WorkerCharges {
                    revision,
                    checks: checks.clone(),
                    remaining: Vec::new(),
                    retry_after: None,
                    feed: session
                        .stream_explanation()
                        .then(|| streaming::Feed::new(revision, segments.clone())),
                };
                jobs.spawn_blocking(move || {
                    let reply = work.decide(request, &service, &live, &mut usage);
                    (
                        Ticket::Confirmed(revision, usage.retry_after),
                        usage.remaining,
                        reply,
                    )
                });
            }
        }
    }
    let _ = events.send(ModelEvent::Closed(None)).await;
}

#[cfg(test)]
mod tests;
