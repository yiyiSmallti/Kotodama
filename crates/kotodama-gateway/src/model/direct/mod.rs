//! Embedded, one-action-at-a-time vision loop. HTTP jobs never own the event
//! channel. Only the session can turn a current response into a desktop action.

mod audio;
mod context;
mod dialogue;
mod provider;

use std::{
    sync::{Arc, Weak},
    time::Duration,
};

use kotodama_proto::{
    ActionResult, ActionStatus, ModelInput, ModelOutput, ModelSpeed, Size, VideoFrame,
};
use tokio::{task::JoinSet, time::Instant};

use super::{BackendEnd, ModelEvent, ModelIn};
use audio::{Recording, Speech};
use dialogue::{Dialogue, Reply};
pub use provider::Config;
use provider::{Provider, Request};

const FRAME_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_STEPS: u32 = 64;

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

type Outcome<T> = Result<T, &'static str>;
type Service = Arc<dyn Fn(Request, &Weak<()>, &mut Vec<u64>) -> Outcome<String> + Send + Sync>;

pub(super) fn spawn(cfg: &Config, start: ModelInput, end: BackendEnd) -> anyhow::Result<()> {
    let provider = Provider::new(cfg)?;
    let speech = Speech::new(std::env::var("KOTODAMA_TRANSCRIPTION_MODEL").ok());
    let session = Session::new(start, speech)?;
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
    Acting {
        id: String,
        kind: &'static str,
        frame: u32,
    },
    Paused,
}

struct Session {
    dialogue: Dialogue,
    speech: Speech,
    // With gateway barge-in disabled, finish the pending action before
    // planning from a new utterance. Keep at most one such correction.
    deferred_speech: Option<Outcome<Recording>>,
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
    steps: u32,
    stale: u32,
    latest: Option<(Arc<VideoFrame>, Instant)>,
    min_seq: Option<u32>,
}

fn at_least(seq: u32, minimum: u32) -> bool {
    seq.wrapping_sub(minimum) < (1 << 31)
}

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
            steps: 0,
            stale: 0,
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
            return;
        }
        self.latest = Some((Arc::new(frame), Instant::now()));
    }

    fn need_frame(&mut self) {
        self.phase = Phase::NeedFrame(Instant::now() + FRAME_TIMEOUT);
    }

    fn fresh_only(&mut self) {
        if let Some((frame, _)) = self.latest.take() {
            self.require_frame(frame.seq.wrapping_add(1));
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
                let (image, arrived) = self.latest.as_ref()?;
                if arrived.elapsed() > FRAME_TIMEOUT
                    || self.min_seq.is_some_and(|min| !at_least(image.seq, min))
                {
                    return None;
                }
                self.phase = Phase::Thinking(image.seq);
                Some(self.dialogue.request(
                    image.clone(),
                    self.teaching || self.dialogue.guidance,
                    self.speed,
                ))
            }
            _ => None,
        }
    }

    fn user(&mut self, text: &str, out: &mut Vec<ModelOutput>) -> Outcome<()> {
        self.revision += 1;
        self.deferred_speech = None;
        let mut text = text.trim();
        if let Some(new) = context::reset_command(text) {
            self.dialogue.clear();
            self.continuing = false;
            text = new;
            if text.is_empty() {
                out.push(ModelOutput::Annotation {
                    annotation: Default::default(),
                    after_interrupt: self.interrupt,
                });
                out.push(ModelOutput::Text {
                    text: "已清空本次对话上下文。Conversation cleared.".into(),
                    is_final: true,
                });
                self.finish(out);
                return Ok(());
            }
        }
        self.dialogue.user(text, self.continuing)?;
        // Once a turn is read-only it stays so across preference changes
        // and budget approval. Only a new user request may start acting.
        self.dialogue.guidance |= self.teaching;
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

    fn interrupt(&mut self, reason: &str, interrupt_id: u64) {
        self.revision += 1;
        self.interrupt = interrupt_id;
        self.deferred_speech = None;
        if reason != "barge_in" {
            self.speech.clear();
        }
        let working = matches!(
            self.phase,
            Phase::NeedFrame(_) | Phase::Thinking(_) | Phase::Acting { .. }
        );
        if let Phase::Acting { kind, .. } = self.phase {
            self.dialogue.remember(format!(
                "{kind} interrupted, outcome unknown. Check the screen before any further action."
            ));
        }
        self.fresh_only();
        if reason == "budget" && working {
            self.phase = Phase::Paused;
        } else {
            self.phase = Phase::Idle;
            self.continuing &= matches!(reason, "new_user_text" | "barge_in" | "mode_change");
            if !matches!(
                reason,
                "new_user_text" | "barge_in" | "mode_change" | "budget"
            ) {
                self.dialogue.clear();
            }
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
                    self.teaching = teaching;
                    self.speed = model_speed;
                    if self.continuing {
                        self.dialogue.guidance |= teaching;
                    }
                    if matches!(self.phase, Phase::Thinking(_)) {
                        self.revision += 1;
                        self.need_frame();
                    }
                }
            }
            ModelInput::ResumeBudget if matches!(self.phase, Phase::Paused) => {
                self.revision += 1;
                self.fresh_only();
                self.dialogue.remember("Budget resumed. Reassess the current goal from the new screenshot. Do not replay interrupted actions.".into());
                self.need_frame();
            }
            _ if matches!(self.phase, Phase::Paused) => (),
            ModelInput::UserText { text, .. } => {
                self.speech.clear();
                self.user(&text, out)?;
            }
            ModelInput::SpeechStart { .. } => {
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
                    self.phase = Phase::Audio(recording?);
                }
            }
            ModelInput::ActionResult(result) => self.result(result, out)?,
            _ => (),
        }
        Ok(())
    }

    fn result(&mut self, result: ActionResult, out: &mut Vec<ModelOutput>) -> Outcome<()> {
        let Phase::Acting {
            ref id,
            kind,
            frame,
        } = self.phase
        else {
            return Ok(());
        };
        if id != &result.action_id {
            return Ok(());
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
            self.phase = Phase::Audio(recording?);
        } else {
            self.need_frame();
        }
        Ok(())
    }

    fn complete(&mut self, text: String, out: &mut Vec<ModelOutput>) -> Outcome<()> {
        if matches!(self.phase, Phase::Transcribing) {
            out.push(ModelOutput::UserTranscript {
                text: text.clone(),
                is_final: true,
            });
            self.user(&text, out)?;
            return Ok(());
        }
        let Phase::Thinking(frame) = self.phase else {
            return Ok(());
        };
        let reply = Reply::parse(&text, self.size, self.teaching || self.dialogue.guidance)?;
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
        if reply.action.is_none() {
            self.dialogue.answered(&reply.text);
        } else if intent == "sensitive_input"
            || matches!(reply.action, Some(kotodama_proto::Action::TypeText { .. }))
            || context::private(&reply.text)
        {
            self.dialogue.sensitive_step();
        }
        let after_interrupt = self.interrupt;
        for annotation in reply.annotations {
            out.push(ModelOutput::Annotation {
                annotation,
                after_interrupt,
            });
        }
        if !reply.text.trim().is_empty() {
            out.push(ModelOutput::Text {
                text: reply.text,
                is_final: true,
            });
        }
        if let Some(action) = reply.action {
            if self.steps >= MAX_STEPS {
                return Err(
                    "Reached the direct model action limit. Review progress before continuing.",
                );
            }
            self.steps += 1;
            self.next_id += 1;
            let action_id = format!("direct-{}", self.next_id);
            self.phase = Phase::Acting {
                id: action_id.clone(),
                kind: action.kind(),
                frame,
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

    fn finish(&mut self, out: &mut Vec<ModelOutput>) {
        self.phase = Phase::Idle;
        self.continuing = false;
        self.deferred_speech = None;
        if self.speech.speaking() {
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
    let mut jobs: JoinSet<(u64, Vec<u64>, Outcome<String>)> = JoinSet::new();
    let mut live = Arc::new(());
    let mut out = Vec::new();
    loop {
        let revision = session.revision;
        let deadline = match session.phase {
            Phase::NeedFrame(deadline) => Some(deadline),
            _ => None,
        };
        let result = tokio::select! {
            biased;
            _ = events.closed() => return,
            msg = input.recv() => match msg {
                None | Some(ModelIn::Control(ModelInput::SessionEnd)) => break,
                Some(ModelIn::Control(msg)) => session.control(msg, &mut out),
                Some(ModelIn::Audio(audio)) => { session.speech.push(audio); Ok(()) },
                Some(ModelIn::Crop(_)) => Ok(()),
            },
            Some(done) = jobs.join_next(), if !jobs.is_empty() => match done {
                Ok((id, usage, reply)) => {
                    // Charges belong to HTTP requests, including superseded
                    // and unusable replies, not to accepted desktop actions.
                    for tokens in usage {
                        if events.send(ModelEvent::Output(ModelOutput::TokenUsage { tokens })).await.is_err() {
                            return;
                        }
                    }
                    if id == revision { reply.and_then(|text| session.complete(text, &mut out)) } else { Ok(()) }
                }
                Err(e) if e.is_panic() => Err("Direct model worker stopped"),
                _ => Ok(()),
            },
            _ = tokio::time::sleep_until(deadline.unwrap_or_else(Instant::now)), if deadline.is_some() => Err("No fresh screenshot available. Check screen capture."),
            frame = video.take() => match frame {
                Some((frame, _)) => {session.frame(frame); Ok(())},
                None => break,
            },
        };
        if session.revision != revision {
            live = Arc::new(());
        }
        if let Err(message) = result {
            session.dialogue.clear();
            out.push(ModelOutput::Error {
                message: message.into(),
            });
            session.finish(&mut out);
        }
        for output in out.drain(..) {
            if events.send(ModelEvent::Output(output)).await.is_err() {
                return;
            }
        }
        // A running blocking HTTP call cannot be preempted. Allow a new
        // correction to overtake it, cap resource use, discard old revisions.
        if input.is_empty() && jobs.len() < 2 {
            if let Some((frame, _)) = video.try_take() {
                session.frame(frame);
            }
            if let Some(request) = session.request() {
                let service = service.clone();
                let revision = session.revision;
                let live = Arc::downgrade(&live);
                jobs.spawn_blocking(move || {
                    let mut usage = Vec::new();
                    let reply = service(request, &live, &mut usage);
                    (revision, usage, reply)
                });
            }
        }
    }
    let _ = events.send(ModelEvent::Closed(None)).await;
}

#[cfg(test)]
mod tests;
