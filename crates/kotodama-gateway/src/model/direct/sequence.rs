//! Own a bounded, single-use navigation plan. Only the session can turn a
//! validated transition into an input. The worker never sends actions.
use super::{
    checks::Decision,
    dialogue,
    navigation::{Next, Pending, Plan},
    InputSource, Interruption, ModelEvent, ModelOutput, ModelSpeed, Outcome, Phase, Reply, Request,
    Service, Session, VideoFrame, PAUSE_NOTICE,
};
use kotodama_proto::{ActionResult, Size};
use std::sync::{Arc, Weak};
use tokio::time::Instant;

#[derive(Default)]
pub(super) enum Route {
    #[default]
    Off,
    First(Plan),
    Running(Box<Pending>),
    // An acknowledged remainder is inert until a complete edit is accepted.
    Editing(Box<Pending>),
    // An ambiguous edit cannot fall through to a normal model click.
    RejectedEdit,
}

pub(super) struct Verified {
    source: Arc<VideoFrame>,
    next: Next,
    expires: Instant,
}

impl Route {
    pub fn hold(&mut self) {
        *self = match std::mem::take(self) {
            Self::Running(p) | Self::Editing(p) if p.editable() => Self::Editing(p),
            _ => Self::Off,
        };
    }

    pub fn for_worker(&mut self) -> Self {
        let work = std::mem::take(self);
        // A correction can overtake OCR. Retain only an inert checkpoint of
        // the last acknowledged step. The worker has no dispatch capability,
        // and the session rejects its old revision after a correction.
        if let Self::Running(p) = &work {
            if p.editable() {
                *self = Self::Editing(p.clone());
            }
        }
        work
    }

    pub fn observe(&mut self, frame: &VideoFrame, arrived: Instant) {
        if let Self::Running(p) = self {
            p.observe(frame, arrived);
        }
    }

    pub fn wait_until(&self) -> Option<Instant> {
        if let Self::Running(p) = self {
            p.ready().filter(|at| *at > Instant::now())
        } else {
            None
        }
    }

    pub fn receipt(&mut self, id: &str, result: &ActionResult) {
        if let Self::Running(p) = std::mem::take(self) {
            if let Some(p) = p.receipt(id, result) {
                *self = Self::Running(Box::new(p));
            }
        }
    }

    /// Runs only on the blocking inference worker.
    pub fn decide(
        self,
        mut request: Request,
        service: &Service,
        live: &Weak<()>,
        usage: &mut dyn super::Charges,
    ) -> Outcome<Decision> {
        let Request::Vision { image, system, .. } = &mut request else {
            return Err(dialogue::BAD_REPLY);
        };
        let source = image.clone();
        let checked = match self {
            Self::Editing(_) | Self::RejectedEdit => return Ok(Decision::Unverified),
            Self::First(plan) => {
                let verify = plan.prepare(source.clone());
                dialogue::add_hint(system, "\nThe user gave a bounded sequence of read-only navigation steps. Return the FIRST normal single action only. Omit action text. Use intent next_page or previous_page when turning one page with a visible button, open_tab when clicking a named tab, scroll for one wheel movement. Never extrapolate or emit a list. Stop and clarify if uncertain.");
                let text = service(request, live, usage)?;
                let size = Size::new(source.width.into(), source.height.into());
                let Ok(reply) = Reply::parse(&text, size, false) else {
                    return Ok(Decision::Text(text));
                };
                if reply.action.is_none() {
                    return Ok(Decision::Text(text));
                }
                if Session::check_navigation_fields(&text).is_err() {
                    return Ok(Decision::Unverified);
                }
                let Some(pending) = verify(&reply) else {
                    return Ok(Decision::Unverified);
                };
                let expires = pending.expires();
                Verified {
                    source,
                    next: Next::Step { reply, pending },
                    expires,
                }
            }
            Self::Running(pending) => {
                let expires = pending.expires();
                let Some(next) = pending.next(&source) else {
                    return Ok(Decision::Unverified);
                };
                Verified {
                    source,
                    next,
                    expires,
                }
            }
            Self::Off => return Err(dialogue::BAD_REPLY),
        };
        Ok(Decision::Navigate(Box::new(checked)))
    }
}

impl Session {
    fn navigation_allowed(&self) -> bool {
        self.flash
            && self.strict_frame
            && self.dialogue.platform.eq_ignore_ascii_case("macos")
            && self.speed != ModelSpeed::Thorough
            && self.stale == 0
            && !self.teaching
            && self.dialogue.can_resume()
            && !self.dialogue.guidance
            && self.dialogue.instructions.trim().is_empty()
            && !self.correcting_reply
            && !self.list_task()
            && self.interruption == Interruption::None
            && !self.resumable
            && self.deferred_speech.is_none()
            && !self.speech.speaking()
    }

    pub(super) fn arm_route(&mut self, prior: Route, active: bool, source: InputSource) {
        if active
            && matches!(prior, Route::Editing(_) | Route::Running(_))
            && !matches!(self.phase, Phase::Acting { .. })
            && !self.teaching
            && !self.dialogue.guidance
            && Pending::edit_attempt(self.dialogue.latest_request())
        {
            self.route = Route::RejectedEdit;
        }
        if !self.navigation_allowed() || matches!(self.phase, Phase::Acting { .. }) {
            return;
        }
        if let InputSource::Spoken {
            confidence: Some(score),
        } = source
        {
            if !score.is_finite() || score < 0.65 {
                return;
            }
        }
        let goal = self.dialogue.latest_request();
        if !active && self.dialogue.standalone_request() {
            if let Some(plan) = Plan::parse(goal) {
                self.route = Route::First(plan);
            }
        } else if active {
            // A receipt is required even for dropping the whole remainder.
            if let Route::Editing(p) | Route::Running(p) = prior {
                let edited = p.revise(goal);
                self.require_frame_after_input(source);
                if let Some(edited) = edited {
                    self.route = Route::Running(Box::new(edited));
                }
            }
        }
    }

    pub(super) fn route_pause(
        &mut self,
        out: &mut Vec<ModelOutput>,
    ) -> Outcome<Option<ModelEvent>> {
        if self.dialogue.can_resume() {
            self.dialogue.remember("The remaining steps were discarded because the next target or last transition could not be verified. Reassess on a new image before any further input.".into());
            self.pause_for_review(out, PAUSE_NOTICE);
            Ok(None)
        } else {
            Err(dialogue::BAD_REPLY)
        }
    }

    pub(super) fn commit_route(
        &mut self,
        decision: Verified,
        out: &mut Vec<ModelOutput>,
    ) -> Outcome<Option<ModelEvent>> {
        let Phase::Thinking(frame) = self.phase else {
            return Ok(None);
        };
        self.take_latest();
        if !self.navigation_allowed() || self.source_changed(&decision, frame) {
            return self.route_pause(out);
        }
        self.route = Route::Off;
        match decision.next {
            Next::Step { reply, pending } => {
                self.emit_reply(frame, reply, true, out)?;
                self.route = Route::Running(Box::new(pending));
            }
            Next::Done => {
                let text = if self.dialogue.in_english() {
                    "Finished the requested navigation."
                } else {
                    "已按要求完成浏览。"
                };
                let mut reply = Reply::default();
                reply.text = text.into();
                self.emit_reply(frame, reply, false, out)?;
            }
        }
        Ok(None)
    }

    fn source_changed(&self, decision: &Verified, frame: u32) -> bool {
        frame != decision.source.seq
            || Instant::now() >= decision.expires
            || !self.latest.as_ref().is_some_and(|(v, t)| {
                t.elapsed() < super::FRAME_TIMEOUT
                    && (Arc::ptr_eq(v, &decision.source)
                        || (v.width == decision.source.width
                            && v.height == decision.source.height
                            && v.ts_us > decision.source.ts_us
                            && v.seq != frame
                            && super::at_least(v.seq, frame)
                            && v.jpeg == decision.source.jpeg))
            })
    }
}
