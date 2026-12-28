//! Admission for the *local* partial-speech scroll. External model peers
//! cannot reserve this path by copying an action id or an intent.
use super::*;
use crate::model::direct::{early_nav, SpokenScroll, NAV_ID, SCROLL_ID};
use kotodama_proto::{Point, ScrollDirection};

#[derive(Default)]
pub(super) struct Reading {
    pub(super) allowed: bool,
    pub(super) navigation: bool,
    spoken: SpokenScroll,
    nav: Option<early_nav::Nav>,
    direction: Option<ScrollDirection>,
    used: bool,
}

impl State {
    pub(super) fn start_reading(&mut self) {
        self.reading.spoken = SpokenScroll::default();
        self.reading.direction = None;
        self.reading.nav = None;
        self.reading.used = false;
    }

    // An edit may overtake an action queued at the socket writer. Revoke it
    // before the writer claims it, even when the speaker hasn't finished.
    pub(super) fn reading_partial(&mut self, text: &str) -> bool {
        let direction = self
            .reading
            .allowed
            .then(|| self.reading.spoken.reading_direction(text))
            .flatten();
        let nav = self
            .reading
            .navigation
            .then(|| early_nav::prefix(text))
            .flatten();
        let revoke =
            self.reading.used && (direction != self.reading.direction || nav != self.reading.nav);
        self.reading.direction = direction;
        self.reading.nav = nav;
        revoke
    }

    fn consume_provisional(&mut self) -> bool {
        let permitted = self.direct
            && self.strict_frame
            && self.barge_in
            && !self.reading.used
            && self.hearing()
            && !self.teaching
            && !self.guidance
            && !self.spoken_correction
            && !self.spoken_follow_up
            && !self.usage.paused()
            && self.in_flight.is_empty()
            && self.held.is_empty()
            && self.queued_check.is_none()
            && self.model_speed != ModelSpeed::Thorough
            && self.routes.input();
        self.reading.used = true;
        permitted
    }

    pub(super) fn accept_navigation(&mut self, action: &Action) -> bool {
        self.consume_provisional()
            && self.reading.navigation
            && self
                .reading
                .nav
                .as_ref()
                .is_some_and(|nav| early_nav::matches(nav, action))
    }

    pub(super) fn accept_scroll(&mut self, action: &Action) -> bool {
        let size = self.geometry.stream;
        self.consume_provisional()
            && self.reading.allowed
            && matches!(action,Action::Scroll{direction,at:Some(p),amount:3}
            if self.reading.direction==Some(*direction)
              && *p==Point::new((size.width/2) as i32,(size.height/2) as i32))
    }

    // The writer may still be backpressured. Stop an unsent scroll at the
    // utterance boundary, without revoking one the user already saw.
    pub(super) async fn end_reading(&mut self, model_in: &mpsc::Sender<ModelIn>) {
        self.reading.spoken = SpokenScroll::default();
        self.reading.direction = None;
        self.reading.nav = None;
        if !self.reading.used {
            return;
        }
        if self
            .queued_check
            .as_ref()
            .is_some_and(|q| q.id.starts_with(SCROLL_ID) || q.id.starts_with(NAV_ID))
        {
            self.sync_check(true);
            if let Some(q) = self.queued_check.take() {
                self.closed_ids.insert(q.id.clone());
                refuse(
                    self,
                    q.id,
                    ActionStatus::Stale,
                    "provisional action expired",
                    model_in,
                )
                .await;
            }
        }
        if self
            .held
            .front()
            .is_some_and(|h| h.action_id.starts_with(SCROLL_ID) || h.action_id.starts_with(NAV_ID))
        {
            let h = self.held.pop_front().unwrap();
            refuse(
                self,
                h.action_id,
                ActionStatus::Stale,
                "provisional action expired",
                model_in,
            )
            .await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kotodama_proto::Size;
    const WORDS: &str = "请向下滚动一屏";

    fn hearing() -> State {
        let size = Size::new(1024, 768);
        let mut st = session_state(
            SessionConfig::new(BackendConfig::Local),
            "read",
            StreamGeometry::new(size, size),
            None,
            None,
        );
        st.strict_frame = true;
        st.direct = true;
        st.barge_in = true;
        st.reading.allowed = true;
        assert!(matches!(
            st.vad.push(0, 200_000, &[5000; 3200]),
            Some(VadEvent::SpeechStart { .. })
        ));
        st.start_reading();
        st.reading_partial(WORDS);
        st
    }

    fn scroll() -> Action {
        Action::Scroll {
            direction: ScrollDirection::Down,
            amount: 3,
            at: Some(Point::new(512, 384)),
        }
    }

    #[test]
    fn a_screen_homophone_needs_two_matching_captions_in_this_utterance() {
        let head = "请向下滚动一瓶 ，";
        let growing = "请向下滚动一瓶 ，然后告";
        let mut st = hearing();
        st.start_reading();
        st.reading_partial(growing);
        assert!(!st.accept_scroll(&scroll()));
        st.start_reading();
        st.reading_partial(head);
        st.start_reading();
        st.reading_partial(growing);
        assert!(!st.accept_scroll(&scroll()));
        st.start_reading();
        st.reading_partial(head);
        st.reading_partial("不要动");
        st.reading_partial(growing);
        assert!(!st.accept_scroll(&scroll()));
        st.start_reading();
        st.reading_partial(head);
        st.reading_partial(growing);
        assert!(st.accept_scroll(&scroll()));
        assert!(!st.accept_scroll(&scroll()));
        assert!(st.reading_partial("请向下滚动一瓶，然后告诉别人"));
    }

    #[test]
    fn requires_the_same_active_local_single_scroll() {
        let mut st = hearing();
        assert!(st.accept_scroll(&scroll()));
        assert!(!st.accept_scroll(&scroll()));
        st.start_reading();
        assert!(!st.accept_scroll(&scroll()));
        st.start_reading();
        st.reading_partial(WORDS);
        st.reading_partial("不要向下滚动");
        assert!(!st.accept_scroll(&scroll()));
        for invalid in [
            Action::Scroll {
                direction: ScrollDirection::Down,
                amount: 5,
                at: Some(Point::new(512, 384)),
            },
            Action::Scroll {
                direction: ScrollDirection::Up,
                amount: 3,
                at: Some(Point::new(512, 384)),
            },
            Action::Scroll {
                direction: ScrollDirection::Down,
                amount: 3,
                at: None,
            },
            Action::Scroll {
                direction: ScrollDirection::Down,
                amount: 3,
                at: Some(Point::new(512, 383)),
            },
            Action::TypeText { text: "no".into() },
        ] {
            assert!(!hearing().accept_scroll(&invalid));
        }
        let vetoes: [fn(&mut State); 10] = [
            |s| s.strict_frame = false,
            |s| s.direct = false,
            |s| s.barge_in = false,
            |s| s.reading.allowed = false,
            |s| s.discard_speech = true,
            |s| s.teaching = true,
            |s| s.guidance = true,
            |s| s.spoken_correction = true,
            |s| s.spoken_follow_up = true,
            |s| s.model_speed = ModelSpeed::Thorough,
        ];
        for veto in vetoes {
            let mut st = hearing();
            veto(&mut st);
            assert!(!st.accept_scroll(&scroll()));
        }
    }

    #[tokio::test]
    async fn speech_boundary_revokes_an_unclaimed_or_held_action_exactly_once() {
        for queued in [true, false] {
            let mut st = hearing();
            let (send, mut recv) = mpsc::channel(3);
            let (tx, claimed) = oneshot::channel();
            let id = format!("{SCROLL_ID}8");
            assert!(st.accept_scroll(&scroll()));
            if queued {
                st.queued_check = Some(QueuedCheck {
                    id: id.clone(),
                    claimed,
                    queued_at: Instant::now(),
                    timeout: Duration::from_secs(1),
                });
            } else {
                st.held.push_back(Held {
                    action_id: id.clone(),
                    action: scroll(),
                    frame_seq: Some(8),
                    crop: None,
                    ask: None,
                });
            }
            st.end_reading(&send).await;
            st.end_reading(&send).await;
            assert!(st.queued_check.is_none() && st.held.is_empty() && st.in_flight.is_empty());
            if queued {
                assert!(tx.send(Instant::now()).is_err());
            }
            assert!(
                matches!(recv.try_recv().unwrap(),ModelIn::Control(ModelInput::ActionResult(r)) if r.action_id==id && r.status==ActionStatus::Stale)
            );
            assert!(recv.try_recv().is_err());
        }
    }

    #[tokio::test]
    async fn changed_target_or_negation_revokes_a_queued_launch_before_vad_end() {
        for edit in ["不要打开计算器", "打开文本编辑"] {
            let mut st = hearing();
            st.reading.navigation = true;
            assert!(!st.reading_partial("打开计算器"));
            assert!(st.accept_navigation(&Action::LaunchApp {
                app: kotodama_proto::MacApp::Calculator
            }));
            let (send, mut recv) = mpsc::channel(3);
            let (tx, claimed) = oneshot::channel();
            let id = format!("{NAV_ID}8");
            st.queued_check = Some(QueuedCheck {
                id: id.clone(),
                claimed,
                queued_at: Instant::now(),
                timeout: Duration::from_secs(1),
            });
            assert!(!st.reading_partial("打开计算器。"));
            assert!(st.reading_partial(edit));
            st.end_reading(&send).await;
            assert!(tx.send(Instant::now()).is_err());
            assert!(st.queued_check.is_none() && st.in_flight.is_empty());
            assert!(
                matches!(recv.try_recv().unwrap(),ModelIn::Control(ModelInput::ActionResult(r))
                if r.action_id==id && r.status==ActionStatus::Stale)
            );
            assert!(!st.accept_navigation(&Action::LaunchApp {
                app: kotodama_proto::MacApp::TextEdit
            }));
        }
    }

    #[tokio::test]
    async fn committed_scroll_waits_for_its_actual_receipt() {
        let mut st = hearing();
        let (send, mut recv) = mpsc::channel(3);
        let (tx, claimed) = oneshot::channel();
        assert!(st.accept_scroll(&scroll()));
        let id = format!("{SCROLL_ID}9");
        st.queued_check = Some(QueuedCheck {
            id: id.clone(),
            claimed,
            queued_at: Instant::now(),
            timeout: Duration::from_secs(1),
        });
        tx.send(Instant::now()).unwrap();
        st.end_reading(&send).await;
        assert!(st.queued_check.is_none() && st.in_flight.contains_key(&id));
        assert!(recv.try_recv().is_err());
    }
}
