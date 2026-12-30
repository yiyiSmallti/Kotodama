//! Bind guidance to the image actually inspected. A local match can move
//! an overlay but can never create, move, approve or retry a desktop action.

mod worker;

use super::{context, tracking, ModelOutput, Outcome, Phase, Reply, Session, FRAME_TIMEOUT};
use kotodama_proto::{
    collaboration::TRACKED_MARK_PREFIX, Annotation, AnnotationKind as Kind, Point, Size, VideoFrame,
};
use std::{sync::Arc, time::Duration};
use tokio::{sync::watch, task::JoinSet, time::Instant};

const INTERVAL: Duration = Duration::from_millis(120);
const TEXT_INTERVAL: Duration = Duration::from_millis(350);
const RETRY_INTERVAL: Duration = Duration::from_millis(50);
const VERIFY_TIMEOUT: Duration = Duration::from_millis(900);
const RETAIN: Duration = Duration::from_secs(90);

#[derive(Default)]
pub(super) struct Scene {
    source: Option<Arc<VideoFrame>>,
    // One fresh model observation is available if the local match is ambiguous.
    retried: bool,
    examining: Option<Reply>,
    examine_until: Option<Instant>,
    follow: Option<Follow>,
    prepared: Option<Arc<tracking::Reference>>,
    observing: Option<watch::Sender<Arc<VideoFrame>>>,
    next: Option<Instant>,
    attempts: u8,
    pending: Option<Vec<Option<Annotation>>>,
    // Spoken explanations (also those without overlays) expire as soon
    // as their evidence changes. A relocated mark has its own check.
    spoken: Option<(Arc<VideoFrame>, Instant)>,
    cut_voice: bool,
    prefix_expired: bool,
}
struct Follow {
    original: Arc<VideoFrame>,
    seen: Arc<VideoFrame>,
    bases: Vec<Annotation>,
    targets: Vec<Target>,
    not_before: Option<Instant>,
    verify_until: Option<Instant>,
}

struct Target {
    // Slots never shift when a sibling expires or is obscured mid-search.
    slot: usize,
    last: Annotation,
    retire: Instant,
}

impl Target {
    fn clear(&self, after_interrupt: u64, out: &mut Vec<ModelOutput>) {
        out.push(ModelOutput::Annotation {
            annotation: Annotation {
                id: self.last.id.clone(),
                ..Default::default()
            },
            after_interrupt,
        });
    }
}

pub(super) struct Located {
    revision: u64,
    from: Arc<VideoFrame>,
    checked: Arc<VideoFrame>,
    prepared: Option<Arc<tracking::Reference>>,
    observation: tracking::Observation,
}

fn matches(a: &Arc<VideoFrame>, b: &Arc<VideoFrame>) -> bool {
    Arc::ptr_eq(a, b) || (a.width, a.height) == (b.width, b.height) && a.jpeg == b.jpeg
}
fn supported(a: &Annotation) -> bool {
    matches!(
        a.kind,
        Kind::Circle | Kind::Point | Kind::Arrow | Kind::Highlight
    )
}
fn center(a: &Annotation) -> Option<Point> {
    match (a.kind, a.points.as_slice()) {
        (Kind::Circle | Kind::Highlight, [p, q]) => {
            Some(Point::new((p.x + q.x) / 2, (p.y + q.y) / 2))
        }
        (Kind::Arrow, [_, p]) | (Kind::Point, [p]) => Some(*p),
        _ => None,
    }
}
fn position(a: &Annotation, size: Size, english: bool) -> Option<String> {
    let p = center(a)?;
    let x = (p.x as usize * 3 / size.width as usize).min(2);
    let y = (p.y as usize * 3 / size.height as usize).min(2);
    Some(if english {
        let at = [
            "top left",
            "top center",
            "top right",
            "middle left",
            "center",
            "middle right",
            "bottom left",
            "bottom center",
            "bottom right",
        ][3 * y + x];
        format!("The screen changed. The target is now at the {at}.")
    } else {
        let at = [
            "左上方",
            "上方中间",
            "右上方",
            "中部偏左",
            "正中间",
            "中部偏右",
            "左下方",
            "下方中间",
            "右下方",
        ][3 * y + x];
        format!("画面已变化，目标现在位于屏幕{at}。")
    })
}

impl Scene {
    pub fn deadline(&self) -> Option<Instant> {
        self.next
            .into_iter()
            .chain(self.examine_until)
            .chain(
                self.follow
                    .iter()
                    .flat_map(|f| f.targets.iter().map(|t| t.retire)),
            )
            .chain(self.follow.as_ref().and_then(|f| f.verify_until))
            .chain(self.spoken.as_ref().map(|(_, until)| *until))
            .min()
    }
    pub fn guard_speech(&mut self) {
        if let Some(frame) = &self.source {
            self.spoken = Some((frame.clone(), Instant::now() + RETAIN));
        }
    }

    pub fn take_voice_cut(&mut self) -> bool {
        std::mem::take(&mut self.cut_voice)
    }

    fn stop_speech(&mut self) {
        if self.spoken.take().is_some() {
            self.cut_voice = true;
            self.prefix_expired = true;
        }
    }

    pub fn source(&mut self, image: &Arc<VideoFrame>) {
        self.source = Some(image.clone());
    }
    fn end_match(&mut self) {
        self.observing = None;
        self.prepared = None;
        self.pending = None;
        self.attempts = 0;
        self.next = None;
    }

    fn retire(
        &mut self,
        after_interrupt: u64,
        out: &mut Vec<ModelOutput>,
        remove: impl Fn(&Target) -> bool,
    ) {
        if let Some(f) = &mut self.follow {
            f.targets.retain(|t| {
                if remove(t) {
                    t.clear(after_interrupt, out);
                    return false;
                }
                true
            });
            if f.targets.is_empty() {
                self.follow = None;
                self.end_match();
            }
        }
    }
    pub fn reset(&mut self, after_interrupt: u64, out: &mut Vec<ModelOutput>) {
        self.retire(after_interrupt, out, |_| true);
        *self = Self::default();
    }
    pub fn is_current(&self, latest: Option<&Arc<VideoFrame>>) -> bool {
        !self.prefix_expired
            && self
                .source
                .as_ref()
                .zip(latest)
                .is_some_and(|(a, b)| matches(a, b))
    }
}

impl Session {
    fn trackable(&self, reply: &Reply) -> bool {
        // Preserve model replacement/clear semantics for mixed drawings and
        // duplicate IDs. Do not retain sensitive captions in a worker.
        (1..=tracking::MAX_TARGETS).contains(&reply.annotations.len())
            && (1..(1u64 << 60)).contains(&self.revision)
            && self.dialogue.can_resume()
            && !reply.silent
            && !context::private_guidance(&reply.text)
            && !self.dialogue.quotes_instructions(&reply.text)
            && reply.annotations.iter().enumerate().all(|(i, mark)| {
                supported(mark)
                    && mark.validate(self.size).is_ok()
                    && !self.dialogue.quotes_instructions(&mark.id)
                    && !self.dialogue.quotes_instructions(&mark.text)
                    && !context::private(&mark.text)
                    && !context::private(&mark.id)
                    && (mark.id.is_empty()
                        || reply.annotations[..i].iter().all(|a| a.id != mark.id))
            })
    }

    // Do not wait for an API round-trip to re-check a visibly moving button.
    // Never release an old location sentence independently of the old mark.
    pub(super) fn present(
        &mut self,
        frame: u32,
        reply: Reply,
        out: &mut Vec<ModelOutput>,
    ) -> Outcome<()> {
        // If an interim proposal was revoked, the independently requested
        // replacement click still needs the same dispatch-time frame guard.
        if let Some(action) = &reply.action {
            let speculative = self.single_click();
            if speculative || self.dialogue.click_once_only() {
                self.take_latest();
                if speculative && !self.fresh_explanation() {
                    return self.reobserve(out);
                }
                if !matches!(action, kotodama_proto::Action::Click {
                        at: Some(_), button:kotodama_proto::MouseButton::Left,
                        count:1, modifiers
                    } if modifiers.is_empty())
                {
                    return Err("The request permits only a single left click.");
                }
                self.scene.source = None;
                return self.emit_reply(frame, reply, self.strict_frame, out);
            }
        }
        if !self.flash
            || reply.action.is_some()
            || self.steps != 0
            || !(self.teaching || self.dialogue.guidance || !reply.annotations.is_empty())
        {
            self.scene.source = None;
            return self.emit_reply(frame, reply, false, out);
        }
        self.take_latest();
        // If the target changed twice, don't repeat a cancelled prefix
        // just because the old pixels happen to be visible again.
        if self.scene.prefix_expired {
            return self.reobserve(out);
        }
        let Some(source) = self.scene.source.as_ref() else {
            return self.emit_reply(frame, reply, false, out);
        };
        let fresh = self
            .latest
            .as_ref()
            .filter(|(_, at)| at.elapsed() < FRAME_TIMEOUT);
        if let Some((latest, _)) = fresh {
            if matches(source, latest) {
                return self.show_target(frame, reply, out);
            }
            if self.trackable(&reply) && !self.stream_explanation() {
                self.scene.examining = Some(reply);
                self.scene.examine_until = Some(Instant::now() + Duration::from_secs(3));
                self.scene.next = Some(Instant::now());
                return Ok(());
            }
        }
        self.reobserve(out)
    }

    fn reobserve(&mut self, out: &mut Vec<ModelOutput>) -> Outcome<()> {
        self.scene.stop_speech();
        self.scene.examine_until = None;
        self.scene.examining = None;
        self.scene.source = None;
        self.scene.end_match();
        // Never manufacture a successful outcome or play obsolete text.
        if self.scene.retried || self.scene.prefix_expired || !self.dialogue.can_resume() {
            self.local_reply(
                if self.stream_explanation() {
                    if self.dialogue.in_english() {
                        "The screen changed. I stopped the previous explanation."
                    } else {
                        "画面已变化，已停止上一个画面的讲解。"
                    }
                } else if self.dialogue.in_english() {
                    "The screen changed and I lost the target. Please point it out again."
                } else {
                    "画面已经变化，暂时没能重新定位目标。请再指定一次。"
                },
                out,
            );
        } else {
            self.scene.retried = true;
            self.need_frame();
        }
        Ok(())
    }

    fn show_target(
        &mut self,
        frame: u32,
        mut reply: Reply,
        out: &mut Vec<ModelOutput>,
    ) -> Outcome<()> {
        if self.spoken && !reply.silent {
            self.scene.guard_speech();
        }
        let trackable = self.trackable(&reply);
        if let Some(source) = self.scene.source.take().filter(|_| trackable) {
            let now = Instant::now();
            let targets = reply
                .annotations
                .iter_mut()
                .enumerate()
                .map(|(slot, mark)| {
                    // The overlay recognises only canonical positive u64 IDs.
                    // Keep slot zero wire-compatible with single-mark sessions.
                    let id = self.revision | ((slot as u64) << 60);
                    mark.id = format!("{TRACKED_MARK_PREFIX}{id}");
                    let ttl = Duration::from_millis(mark.ttl_ms.into());
                    let retire = now
                        + if ttl.is_zero() {
                            RETAIN
                        } else {
                            ttl.min(RETAIN)
                        };
                    Target {
                        slot,
                        last: mark.clone(),
                        retire,
                    }
                })
                .collect();
            self.scene.follow = Some(Follow {
                original: source.clone(),
                seen: source,
                bases: reply.annotations.clone(),
                targets,
                not_before: None,
                verify_until: None,
            });
        }
        self.emit_reply(frame, reply, false, out)?;
        if self.narration.is_none() {
            self.scene.stop_speech();
        }
        Ok(())
    }

    pub(super) fn scene_deadline(&self) -> Option<Instant> {
        let expiry = self
            .latest
            .as_ref()
            .filter(|_| self.scene.spoken.is_some() || self.scene.follow.is_some())
            .map(|(_, at)| *at + FRAME_TIMEOUT);
        self.scene.deadline().into_iter().chain(expiry).min()
    }
    pub(super) fn fresh_explanation(&self) -> bool {
        self.scene.is_current(
            self.latest
                .as_ref()
                .filter(|(_, at)| at.elapsed() < FRAME_TIMEOUT)
                .map(|(f, _)| f),
        )
    }
    pub(super) fn expire_scene(&mut self, out: &mut Vec<ModelOutput>) -> Outcome<()> {
        let now = Instant::now();
        let stalled = self
            .latest
            .as_ref()
            .is_none_or(|(_, at)| now >= *at + FRAME_TIMEOUT);
        let timed_out = self
            .scene
            .follow
            .as_ref()
            .and_then(|f| f.verify_until)
            .is_some_and(|at| now >= at);
        self.scene.retire(self.interrupt, out, |t| {
            stalled || timed_out || now >= t.retire
        });
        if stalled || timed_out {
            self.scene.stop_speech();
        }
        if self.scene.examining.is_some()
            && (stalled || self.scene.examine_until.is_none_or(|until| now >= until))
        {
            return self.reobserve(out);
        }
        Ok(())
    }

    pub(super) fn watch_scene(&mut self, workers: &mut JoinSet<Located>) {
        let now = Instant::now();
        if self
            .scene
            .spoken
            .as_ref()
            .is_some_and(|(_, until)| now >= *until)
        {
            self.scene.spoken = None;
        }
        if self.scene.follow.is_none()
            && self.scene.spoken.as_ref().is_some_and(|(source, _)| {
                !self
                    .latest
                    .as_ref()
                    .is_some_and(|(latest, _)| matches(source, latest))
            })
        {
            self.scene.stop_speech();
        }
        // Never drop an expired permanent annotation silently. Only
        // expire_scene owns retirement and emits the corresponding clears.
        if self.scene.attempts > 0 && self.scene.next.is_some_and(|at| at > now) {
            return;
        }
        self.scene.next = None;
        let Some((latest, _)) = &self.latest else {
            return;
        };
        if !workers.is_empty() {
            if let Some(tx) = &self.scene.observing {
                if !Arc::ptr_eq(&tx.borrow(), latest) {
                    tx.send_replace(latest.clone());
                }
            }
            return;
        }
        let (from, marks, previous) = if let Some(reply) = &self.scene.examining {
            let Some(source) = self.scene.source.clone() else {
                return;
            };
            (source, reply.annotations.clone(), tracking::ORIGINAL)
        } else if let Some(f) = &mut self.scene.follow {
            if !matches!(self.phase, Phase::Idle) || f.targets.iter().all(|t| now >= t.retire) {
                return;
            }
            if matches(&f.seen, latest) {
                f.seen = latest.clone();
                f.verify_until = None;
                self.scene.attempts = 0;
                self.scene.pending = None;
                return;
            }
            if let Some(at) = f.not_before.filter(|at| *at > now) {
                self.scene.next = Some(at);
                return;
            }
            f.verify_until.get_or_insert(now + VERIFY_TIMEOUT);
            let mut previous = tracking::Offsets::default();
            for target in &f.targets {
                let base = f.bases[target.slot].points[0];
                let last = target.last.points[0];
                previous[target.slot] = Some((last.x - base.x, last.y - base.y));
            }
            (f.original.clone(), f.bases.clone(), previous)
        } else {
            return;
        };
        let request = self.dialogue.latest_request();
        let question = (marks.len() == 1
            && !request.is_empty()
            && request.len() <= 512
            && !context::private(request))
        .then(|| request.to_owned());
        let (tx, latest) = watch::channel(latest.clone());
        self.scene.observing = Some(tx);
        let job = worker::Job {
            revision: self.revision,
            from,
            marks,
            previous,
            prepared: self.scene.prepared.clone(),
            question,
            latest,
        };
        workers.spawn_blocking(move || job.run());
    }

    pub(super) fn located(&mut self, result: Located, out: &mut Vec<ModelOutput>) -> Outcome<()> {
        // A timeout can request another observation without changing revision.
        // A late worker must also belong to the current immutable source.
        let source = if self.scene.examining.is_some() {
            self.scene.source.as_ref()
        } else if matches!(self.phase, Phase::Idle) {
            self.scene.follow.as_ref().map(|f| &f.original)
        } else {
            None
        };
        if result.revision != self.revision || !source.is_some_and(|s| Arc::ptr_eq(s, &result.from))
        {
            return Ok(());
        }
        self.scene.observing = None;
        self.take_latest();
        self.expire_scene(out)?;
        if self.scene.examining.is_none() && self.scene.follow.is_none() {
            return Ok(());
        }

        let tracking::Observation { mut marks, changed } = result.observation;
        if self.scene.follow.as_ref().is_some_and(|f| {
            changed
                || f.targets.iter().any(|t| {
                    marks
                        .get(t.slot)
                        .and_then(Option::as_ref)
                        .is_none_or(|m| m.points != t.last.points)
                })
        }) {
            self.scene.stop_speech();
        }
        self.scene.prepared = result.prepared;
        let current = self
            .latest
            .as_ref()
            .is_some_and(|(f, at)| at.elapsed() < FRAME_TIMEOUT && matches(f, &result.checked));
        let uses_ocr = self.scene.prepared.as_ref().is_some_and(|r| r.needs_text());
        if !current {
            // Superseded evidence can veto a location, never authorise one.
            // Once a copy or obstruction was observed, a subsequent lone
            // survivor is not proof of identity.
            if self.scene.examining.is_some() {
                if marks.is_empty() || marks.iter().any(Option::is_none) {
                    return self.reobserve(out);
                }
            } else {
                self.scene.retire(self.interrupt, out, |t| {
                    marks
                        .get(t.slot)
                        .and_then(Option::as_ref)
                        .is_none_or(|a| a.id != t.last.id)
                });
                if self.scene.follow.is_none() {
                    return Ok(());
                }
            }
            // Repeatable positions earn more time within the hard deadline.
            if self.scene.attempts < 3 || self.scene.pending.as_ref() == Some(&marks) {
                self.scene.attempts = self.scene.attempts.saturating_add(1);
                self.scene.pending = Some(marks);
                if uses_ocr || self.scene.attempts > 1 {
                    self.scene.next = Some(
                        Instant::now()
                            + if uses_ocr {
                                TEXT_INTERVAL
                            } else {
                                RETRY_INTERVAL
                            },
                    );
                }
                return Ok(());
            }
            self.scene.stop_speech();
            marks.clear();
        }
        self.scene.pending = None;
        self.scene.attempts = 0;
        if let Some(mut reply) = self.scene.examining.take() {
            self.scene.examine_until = None;
            self.scene.end_match();
            // The original answer describes the whole set. Never present it
            // with only a surviving subset of its annotations.
            let Some(found) = marks
                .into_iter()
                .collect::<Option<Vec<_>>>()
                .filter(|v| v.len() == reply.annotations.len())
            else {
                return self.reobserve(out);
            };
            if changed || found != reply.annotations {
                let english = self.dialogue.in_english();
                reply.text = if let [mark] = &found[..] {
                    let Some(message) = position(mark, self.size, english) else {
                        return self.reobserve(out);
                    };
                    message
                } else if english {
                    "The screen changed. I've marked the targets again.".into()
                } else {
                    "画面已变化，已重新标出这些目标。".into()
                };
            }
            reply.annotations = found;
            self.scene.source = Some(result.checked.clone());
            return self.show_target(result.checked.seq, reply, out);
        }
        if let Some(f) = &mut self.scene.follow {
            let now = Instant::now();
            if let Some((last_checked, _)) = &mut self.scene.spoken {
                // A harmless blink while tracking should not cut the voice
                // merely because the last overlay expires on this frame.
                *last_checked = result.checked.clone();
            }
            f.seen = result.checked;
            f.verify_until = None;
            // Reserve room for the initial group and final clears within
            // the gateway's sliding 32-annotation/second window.
            let interval = INTERVAL.max(Duration::from_millis(50 * f.bases.len() as u64));
            f.not_before = Some(now + if uses_ocr { TEXT_INTERVAL } else { interval });
            f.targets.retain_mut(|t| {
                let Some(mut mark) = marks
                    .get_mut(t.slot)
                    .and_then(Option::take)
                    .filter(|mark| now < t.retire && mark.id == t.last.id)
                else {
                    t.clear(self.interrupt, out);
                    return false;
                };
                if mark.points != t.last.points {
                    if mark.ttl_ms > 0 {
                        mark.ttl_ms =
                            t.retire.saturating_duration_since(now).as_millis().max(1) as u32;
                    }
                    t.last = mark.clone();
                    out.push(ModelOutput::Annotation {
                        annotation: mark,
                        after_interrupt: self.interrupt,
                    });
                }
                true
            });
            if f.targets.is_empty() {
                self.scene.follow = None;
                self.scene.end_match();
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod behavior;
