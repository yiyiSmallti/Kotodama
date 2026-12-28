//! A device transition is local to this desktop. No names, device IDs or
//! input levels cross the link. Recovery cannot revive a previous answer.
use super::*;

#[derive(Default)]
pub(super) struct Routes {
    pub negotiated: bool,
    input_lost: bool,
    output_lost: bool,
    drop_answer: bool,
}

impl Routes {
    pub fn input(&self) -> bool {
        !self.input_lost
    }
    pub fn output(&self) -> bool {
        !self.drop_answer && !self.output_lost
    }
    pub fn begin_turn(&mut self) {
        self.drop_answer = self.output_lost;
    }
}

pub(super) async fn change(
    st: &mut State,
    input: Option<bool>,
    output: Option<bool>,
    model_in: &mpsc::Sender<ModelIn>,
    out: &mpsc::Sender<Out>,
) {
    if !st.routes.negotiated {
        return;
    }
    if let Some(connected) = input {
        let lost = !connected && !st.routes.input_lost;
        st.routes.input_lost = !connected;
        if lost {
            if st.hearing() {
                // Never complete a truncated utterance or splice sound from
                // two physical devices into one instruction.
                interrupt(st, "audio_input_lost", model_in, out).await;
            } else if st.direct {
                to_model(st, model_in, ModelIn::DirectDiscardLeadIn).await;
            }
            st.vad.close();
            st.discard_speech = false;
        }
    }
    if let Some(connected) = output {
        st.routes.output_lost = !connected;
        if !connected {
            st.routes.drop_answer = true;
            st.playback_until_us = None;
            st.prepared = None;
            // The client flushed its player *before* notifying us. Do not
            // cancel an unrelated desktop action or wait for old playback.
            expire_narration(st, out).await;
            let _ = out.send(Out::Json(GatewayMsg::AudioRouteAck)).await;
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use kotodama_proto::Size;
    fn state() -> State {
        let size = Size::new(1024, 768);
        let mut st = session_state(
            SessionConfig::new(BackendConfig::Local),
            "route",
            StreamGeometry::new(size, size),
            None,
            None,
        );
        st.direct = true;
        st
    }

    #[tokio::test]
    async fn unplug_while_speaking_discards_the_utterance_and_gates_capture() {
        let mut st = state();
        let (model, mut from_client) = mpsc::channel(8);
        let (out, mut events) = mpsc::channel(8);
        st.routes.negotiated = true;
        assert!(matches!(
            st.vad.push(0, 200_000, &[5_000i16; 3200]),
            Some(VadEvent::SpeechStart { .. })
        ));
        change(&mut st, Some(false), None, &model, &out).await;
        assert!(!st.hearing() && !st.routes.input() && !st.awaiting_transcript);
        assert!(matches!(
            events.try_recv().unwrap(),
            Out::Json(GatewayMsg::Vad {
                speaking: false,
                ..
            })
        ));
        assert!(matches!(
            events.try_recv().unwrap(),
            Out::Json(GatewayMsg::Cancel { reason, .. }) if reason == "audio_input_lost"
        ));
        assert!(matches!(
            from_client.try_recv().unwrap(),
            ModelIn::Control(ModelInput::Interrupt { reason, .. }) if reason == "user_stop"
        ));
        change(&mut st, Some(false), None, &model, &out).await;
        change(&mut st, Some(true), None, &model, &out).await;
        assert!(st.routes.input() && events.try_recv().is_err() && from_client.try_recv().is_err());
        assert!(!st.discard_speech && !st.vad.is_speaking());
    }

    #[tokio::test]
    async fn unnegotiated_routes_are_ignored_and_idle_loss_preserves_the_active_task() {
        let mut st = state();
        let (model, mut rx) = mpsc::channel(8);
        let (out, mut events) = mpsc::channel(8);
        st.begin_turn(0);
        st.playback_until_us = Some(1_000_000);
        for negotiated in [false, true] {
            st.routes.negotiated = negotiated;
            on_client(
                &mut st,
                ClientMsg::AudioRoute {
                    input: Some(false),
                    output: Some(false),
                },
                &model,
                &out,
            )
            .await;
            assert_eq!(st.routes.input(), !negotiated);
            assert_eq!(st.routes.output(), !negotiated);
            assert_eq!(st.playback_until_us.is_some(), !negotiated);
            if negotiated {
                assert!(matches!(
                    events.try_recv().unwrap(),
                    Out::Json(GatewayMsg::AudioRouteAck)
                ));
            }
            assert!(st.model_active && !st.waiting_for_input && events.try_recv().is_err());
        }
        assert!(matches!(
            rx.try_recv().unwrap(),
            ModelIn::DirectDiscardLeadIn
        ));
        // A second hot swap may coalesce before reconnect. Each loss
        // still has a matching ordered fence, even if already offline.
        change(&mut st, None, Some(false), &model, &out).await;
        assert!(matches!(
            events.try_recv().unwrap(),
            Out::Json(GatewayMsg::AudioRouteAck)
        ));
        assert!(events.try_recv().is_err());
        change(&mut st, Some(true), Some(true), &model, &out).await;
        assert!(st.routes.input() && !st.routes.output() && rx.try_recv().is_err());
        st.begin_turn(123);
        assert!(st.routes.output());
    }
}
