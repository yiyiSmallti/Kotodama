//! A single, explicitly enabled local action may overlap the rest of a request.
//! The voice stream stays open while the receipt is in flight. No provider
//! proposal, coordinates, saved transcript or prior consent is replayed.
use super::{
    at_least,
    early::{self, Direction, Follow},
    early_nav::{self, Nav},
    ActionResult, ActionStatus, InputSource, Interruption, ModelOutput, ModelSpeed, Outcome, Phase,
    Session, VideoFrame,
};
use kotodama_proto::{Action, Point, ScrollDirection};
use std::{sync::Arc, time::Duration};
use tokio::time::Instant;

const STABLE: Duration = Duration::from_millis(180);
const FRESH: Duration = Duration::from_millis(1500);
const MAX_LATE: Duration = Duration::from_millis(400);

pub(crate) const NAV_ID: &str = "direct-check-nav-";
pub(crate) const SCROLL_ID: &str = "direct-check-read-scroll-";

impl early::SpokenScroll {
    /// No coordinates can be supplied by a provisional transcript.
    pub(crate) fn reading_direction(&mut self, partial: &str) -> Option<ScrollDirection> {
        self.update(partial).map(|d| match d {
            Direction::Up => ScrollDirection::Up,
            Direction::Down => ScrollDirection::Down,
        })
    }
}

#[derive(PartialEq)]
enum First {
    Scroll(Direction),
    Navigate(Nav),
}

struct Offer {
    first: First,
    when: Instant,
    expires: Instant,
    frame: Arc<VideoFrame>,
    // Vision work starts during the stability window. A revision only drops
    // the receiver. Never block the audio path waiting for recognition.
    scan: Option<std::sync::mpsc::Receiver<Option<Action>>>,
}

#[derive(Default)]
pub(super) struct Scroll {
    spoken: early::SpokenScroll,
    offer: Option<Offer>,
    sent: Option<Sent>,
    invalid: bool,
}

struct Sent {
    id: String,
    seq: u32,
    first: First,
    after: Option<Result<u32, ()>>,
    last: Option<(String, Option<f64>)>,
}

impl Scroll {
    pub(super) fn deadline(&self) -> Option<Instant> {
        self.offer.as_ref().map(|p| p.when)
    }
    pub(super) fn disarm(&mut self) {
        self.offer = None;
        self.invalid = true;
    }
    pub(super) fn sent(&self) -> bool {
        self.sent.is_some()
    }
}

impl Session {
    fn allows_scroll(&self) -> bool {
        (self.early_scroll || self.early_navigation)
            && self.strict_frame
            && self.flash
            && self.dialogue.instructions.trim().is_empty()
            && self.dialogue.platform.eq_ignore_ascii_case("macos")
            && self.speed != ModelSpeed::Thorough
            && !self.dialogue.guidance
            && !self.teaching
            && !self.continuing
            && !self.resumable
            && !self.read_scroll.invalid
            && self.read_scroll.sent.is_none()
            && self.deferred_speech.is_none()
            && self.speech.speaking()
            && matches!(self.phase, Phase::Listening)
            && self.interruption == Interruption::None
    }

    pub(super) fn consider_scroll(&mut self, text: &str) {
        if !self.allows_scroll() {
            return;
        }
        let first = self
            .read_scroll
            .spoken
            .update(text)
            .filter(|_| self.early_scroll)
            .map(First::Scroll)
            .or_else(|| {
                if self.early_navigation {
                    early_nav::prefix(text).map(First::Navigate)
                } else {
                    None
                }
            });
        let Some(first) = first else {
            // An edited, withdrawn or negated command cannot be rearmed
            // by an older recognizer hypothesis in this same utterance.
            if self.read_scroll.offer.is_some() {
                self.read_scroll.disarm();
            }
            return;
        };
        if let Some(offer) = &self.read_scroll.offer {
            if offer.first != first {
                self.read_scroll.disarm();
            }
            return;
        }
        let Some((frame, at)) = self.latest.as_ref() else {
            return;
        };
        if at.elapsed() >= FRESH {
            return;
        }
        let scan = if let First::Navigate(nav) = &first {
            static SLOT: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(1);
            let image = frame.clone();
            let nav = nav.clone();
            let Some(rx) =
                super::vision::start_scan(&SLOT, move || early_nav::resolve(&nav, &image))
            else {
                self.read_scroll.disarm();
                return;
            };
            Some(rx)
        } else {
            None
        };
        let when = Instant::now()
            + if scan.is_some() {
                Duration::from_millis(300)
            } else {
                STABLE
            };
        self.read_scroll.offer = Some(Offer {
            first,
            when,
            expires: when + MAX_LATE,
            frame: frame.clone(),
            scan,
        });
    }

    pub(super) fn dispatch_scroll(&mut self, out: &mut Vec<ModelOutput>) {
        if self
            .read_scroll
            .deadline()
            .is_none_or(|deadline| deadline > Instant::now())
        {
            return;
        }
        let Some(mut offer) = self.read_scroll.offer.take() else {
            return;
        };
        if !self.allows_scroll() || Instant::now() > offer.expires {
            self.read_scroll.disarm();
            return;
        }
        let selection = if let Some(rx) = &offer.scan {
            match rx.try_recv() {
                Ok(result) => result,
                Err(std::sync::mpsc::TryRecvError::Empty) => {
                    offer.when = Instant::now() + Duration::from_millis(16);
                    self.read_scroll.offer = Some(offer);
                    return;
                }
                Err(_) => None,
            }
        } else {
            None
        };
        self.read_scroll.disarm();
        let Some((frame, at)) = self.latest.as_ref() else {
            return;
        };
        if self.perception.unsettled(frame)
            || at.elapsed() >= FRESH
            || frame.jpeg != offer.frame.jpeg
            || !at_least(frame.seq, offer.frame.seq)
            || self
                .min_seq
                .is_some_and(|seq| !at_least(offer.frame.seq, seq))
        {
            return;
        }
        let (prefix, action) = match &offer.first {
            First::Scroll(dir) if self.early_scroll => (
                SCROLL_ID,
                Action::Scroll {
                    at: Some(Point::new(
                        (frame.width / 2).into(),
                        (frame.height / 2).into(),
                    )),
                    direction: match dir {
                        Direction::Up => ScrollDirection::Up,
                        Direction::Down => ScrollDirection::Down,
                    },
                    amount: 3,
                },
            ),
            First::Navigate(nav) if self.early_navigation => {
                let Some(a) = selection.filter(|a| early_nav::matches(nav, a)) else {
                    return;
                };
                (NAV_ID, a)
            }
            _ => return,
        };
        self.next_id += 1;
        let id = format!("{prefix}{}", self.next_id);
        self.read_scroll.sent = Some(Sent {
            id: id.clone(),
            seq: offer.frame.seq,
            first: offer.first,
            after: None,
            last: None,
        });
        out.push(ModelOutput::Action {
            action_id: id,
            action,
            frame_seq: Some(offer.frame.seq),
            crop: None,
            after_interrupt: Some(self.interrupt),
        });
    }

    pub(super) fn scroll_result(
        &mut self,
        r: &ActionResult,
        out: &mut Vec<ModelOutput>,
    ) -> Outcome<()> {
        let Some(sent) = self.read_scroll.sent.as_mut() else {
            return Ok(());
        };
        if sent.id != r.action_id || sent.after.is_some() {
            return Ok(());
        }
        sent.after = Some(
            r.after_frame_seq
                .filter(|next| {
                    r.status == ActionStatus::Done
                        && r.error.is_none()
                        && at_least(*next, sent.seq.wrapping_add(1))
                })
                .ok_or(()),
        );
        self.join_scroll(out)
    }

    pub(super) fn scroll_transcript(
        &mut self,
        text: String,
        confidence: Option<f64>,
        out: &mut Vec<ModelOutput>,
    ) -> Outcome<()> {
        let Some(sent) = self.read_scroll.sent.as_mut() else {
            return Ok(());
        };
        sent.last = Some((text, confidence));
        self.join_scroll(out)
    }

    // The final can arrive on either side of the action receipt. A rejected
    // or uncertain scroll must not fall through to another ordinary attempt.
    fn join_scroll(&mut self, out: &mut Vec<ModelOutput>) -> Outcome<()> {
        let Some(sent) = &self.read_scroll.sent else {
            return Ok(());
        };
        if sent.last.is_none() || sent.after.is_none() {
            return Ok(());
        }
        let sent = self.read_scroll.sent.take().unwrap();
        let (text, confidence) = sent.last.unwrap();
        let Ok(after) = sent.after.unwrap() else {
            let why = match sent.first {
                First::Scroll(_) => "未能确认提前滚动的结果，已停手。请检查画面。",
                First::Navigate(_) => "未能确认提前操作的结果，已停手。请检查画面。",
            };
            self.stop(why, out);
            return Ok(());
        };
        let source = InputSource::Spoken { confidence };
        let cancel = confidence.is_some_and(|score| !score.is_finite() || score < 0.45)
            || source.stop_reply(&text, false).is_some()
            || self.teaching;
        let follow = match sent.first {
            First::Navigate(nav) => {
                let follow = if cancel {
                    early_nav::Follow::Cancel
                } else {
                    early_nav::reconcile(&text, &nav)
                };
                match follow {
                    early_nav::Follow::Cancel => {
                        self.stop("已停手。第一步已发出，不会重复或执行余下操作。", out)
                    }
                    early_nav::Follow::Done => {
                        self.dialogue.clear();
                        self.local_reply("第一步已执行。", out);
                    }
                    early_nav::Follow::Read(ref rest) | early_nav::Follow::Continue(ref rest) => {
                        // Only the complete tail authorizes further work. Never
                        // complete a second action from a partial transcript.
                        self.user(rest, source, out)?;
                        if matches!(self.phase, Phase::NeedFrame(_)) {
                            self.dialogue.guidance |= matches!(follow, early_nav::Follow::Read(_));
                            self.dialogue.remember("The initial navigation input was dispatched already. Use the new screen for the remaining request. Never repeat the first input.".into());
                            self.require_frame(after);
                            self.steps = 1;
                        }
                    }
                }
                return Ok(());
            }
            First::Scroll(_) if cancel => Follow::Cancel,
            First::Scroll(dir) => early::reconcile(&text, dir),
        };
        match follow {
            Follow::Done => {
                self.dialogue.clear();
                self.local_reply(
                    if text.is_ascii() {
                        "Scrolled once."
                    } else {
                        "已滚动一次。"
                    },
                    out,
                );
            }
            Follow::Cancel => self.stop("已停手。先前已滚动一次，未执行其他操作。", out),
            Follow::Read(rest) => {
                // Re-evaluate only the read-only suffix on a post-scroll screen.
                // It can never dispatch a second wheel event or any other action.
                self.user(&rest, source, out)?;
                if matches!(self.phase, Phase::NeedFrame(_)) {
                    self.dialogue.guidance = true;
                    self.dialogue.remember("A single reading scroll has finished. Answer only the current read-only question. Do not scroll or interact.".into());
                    self.require_frame(after);
                    self.steps = 1;
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::{frame, session};
    use super::*;
    use kotodama_proto::ModelInput;

    const COMMAND: &str = "请向下滚动一屏";
    const READING: &str = "请向下滚动一屏，然后告诉我页码";

    fn active() -> Session {
        let mut s = session();
        s.dialogue.instructions.clear();
        s.flash = true;
        s.strict_frame = true;
        s.early_scroll = true;
        s.control(ModelInput::SpeechStart { ts_us: 2 }, &mut vec![])
            .unwrap();
        s.frame(frame(1));
        s
    }

    async fn sent() -> (Session, ActionResult) {
        let mut s = active();
        let mut out = vec![];
        s.consider_scroll(COMMAND);
        s.dispatch_scroll(&mut out);
        assert!(out.is_empty());
        tokio::time::advance(STABLE).await;
        s.dispatch_scroll(&mut out);
        assert!(s.speech.speaking());
        let [ModelOutput::Action {
            action_id,
            action:
                Action::Scroll {
                    direction: ScrollDirection::Down,
                    amount: 3,
                    ..
                },
            frame_seq: Some(1),
            crop: None,
            ..
        }] = &out[..]
        else {
            panic!("one strict scroll expected")
        };
        let result = ActionResult {
            action_id: action_id.clone(),
            status: ActionStatus::Done,
            error: None,
            after_frame_seq: Some(2),
            ts_us: 5,
        };
        out.clear();
        s.consider_scroll(READING);
        tokio::time::advance(STABLE).await;
        s.dispatch_scroll(&mut out);
        assert!(out.is_empty());
        (s, result)
    }

    fn finish_dictation(s: &mut Session, text: &str, out: &mut Vec<ModelOutput>) {
        s.speech.clear();
        s.begin_transcription(Ok(None)).unwrap();
        s.transcript(text.to_owned(), Some(0.98), out).unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn screen_homophone_needs_read_context_and_a_fresh_frame() {
        let partial = "请向下滚动一瓶 ，然后告";
        let mut s = active();
        let mut out = Vec::new();
        s.consider_scroll("请向下滚动一瓶 ，");
        assert!(s.read_scroll.deadline().is_none());
        s.consider_scroll(partial);
        assert!(s.read_scroll.deadline().is_some());
        tokio::time::advance(STABLE).await;
        s.dispatch_scroll(&mut out);
        let [ModelOutput::Action {
            action_id,
            action:
                Action::Scroll {
                    direction: ScrollDirection::Down,
                    ..
                },
            ..
        }] = &out[..]
        else {
            panic!("expected one reading scroll")
        };
        let receipt = ActionResult {
            action_id: action_id.clone(),
            status: ActionStatus::Done,
            error: None,
            after_frame_seq: Some(2),
            ts_us: 5,
        };
        out.clear();
        s.scroll_result(&receipt, &mut out).unwrap();
        finish_dictation(
            &mut s,
            "请向下滚动一瓶 ，然后告诉我屏幕上的页码。",
            &mut out,
        );
        assert!(s.request().is_none());
        assert!(s.dialogue.guidance);
        assert_eq!(s.dialogue.latest_request(), "告诉我屏幕上的页码");
        s.frame(frame(2));
        assert!(s.request().is_some());
        assert!(!out.iter().any(|m| matches!(m, ModelOutput::Action { .. })));

        let mut s = active();
        let mut out = vec![];
        s.consider_scroll("请向下滚动一瓶 ，");
        s.consider_scroll(partial);
        s.consider_scroll("请向下滚动一瓶 ，然后告诉别人");
        s.consider_scroll(partial);
        tokio::time::advance(STABLE).await;
        s.dispatch_scroll(&mut out);
        assert!(out.is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn low_confidence_final_does_not_restart_or_send_a_question() {
        for score in [f64::NAN, f64::INFINITY, 0.2] {
            let (mut s, r) = sent().await;
            let mut out = Vec::new();
            s.scroll_result(&r, &mut out).unwrap();
            s.speech.clear();
            s.begin_transcription(Ok(None)).unwrap();
            s.transcript(READING.to_owned(), Some(score), &mut out)
                .unwrap();
            assert!(matches!(s.phase, Phase::Idle));
            assert!(s.request().is_none() && !s.continuing);
            assert!(!out.iter().any(|o| matches!(o, ModelOutput::Action { .. })));
        }
    }

    #[tokio::test(start_paused = true)]
    async fn one_scroll_then_only_the_read_only_tail_on_a_new_image() {
        for early_receipt in [false, true] {
            let (mut s, r) = sent().await;
            let mut out = vec![];
            if early_receipt {
                s.scroll_result(&r, &mut out).unwrap();
            }
            finish_dictation(&mut s, READING, &mut out);
            assert!(s.request().is_none());
            if !early_receipt {
                s.scroll_result(&r, &mut out).unwrap();
            }
            assert!(s.request().is_none());
            assert_eq!(s.dialogue.latest_request(), "告诉我页码");
            assert!(s.dialogue.guidance);
            s.frame(frame(2));
            assert!(s.request().is_some());
            assert!(matches!(s.phase, Phase::Thinking(2)));
            let _ = s.complete(
                r#"{"text":"down","action":{"type":"scroll","direction":"down","amount":3}}"#
                    .into(),
                &mut out,
            );
            assert!(!out.iter().any(|o| matches!(o, ModelOutput::Action { .. })));
        }
    }
    #[tokio::test(start_paused = true)]
    async fn no_second_input_after_correction_failure_or_ordinary_completion() {
        for (words, status) in [
            (COMMAND, ActionStatus::Done),
            (COMMAND, ActionStatus::Stale),
            ("先别滚动，点击发送", ActionStatus::Done),
            ("停手", ActionStatus::Done),
        ] {
            let (mut s, mut r) = sent().await;
            let mut out = vec![];
            r.status = status;
            s.scroll_result(&r, &mut out).unwrap();
            finish_dictation(&mut s, words, &mut out);
            s.scroll_result(&r, &mut out).unwrap();
            assert!(s.request().is_none());
            assert!(matches!(s.phase, Phase::Idle));
            assert_eq!(
                out.iter()
                    .filter(|o| matches!(o, ModelOutput::TurnDone { .. }))
                    .count(),
                1
            );
            assert!(!out.iter().any(|o| matches!(o, ModelOutput::Action { .. })));
        }
    }

    #[tokio::test(start_paused = true)]
    async fn stale_edited_unguarded_or_other_utterances_cannot_consume_the_timer() {
        for n in 0..11 {
            let mut s = active();
            match n {
                0 => s.early_scroll = false,
                1 => s.teaching = true,
                2 => s.strict_frame = false,
                3 => s.continuing = true,
                4 => s.dialogue.instructions = "no".into(),
                5 => s.resumable = true,
                _ => (),
            }
            let mut out = vec![];
            s.consider_scroll(COMMAND);
            match n {
                6 => s.frame(frame(2)),
                7 => s.consider_scroll("请向下滚动一屏，等一下"),
                8 => s.interrupt("stop", 3),
                9 => {
                    s.control(
                        ModelInput::Preferences {
                            teaching: true,
                            model_speed: ModelSpeed::Fast,
                        },
                        &mut out,
                    )
                    .unwrap();
                }
                10 => s.speech.clear(),
                _ => (),
            }
            tokio::time::advance(STABLE).await;
            s.dispatch_scroll(&mut out);
            assert!(out.is_empty(), "case {n}");
        }
    }
}
