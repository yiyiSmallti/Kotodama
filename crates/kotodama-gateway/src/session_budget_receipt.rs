use super::*;
use crate::model::link_pair;
use futures_util::FutureExt;
use kotodama_proto::Size;
use tokio_tungstenite::tungstenite::protocol::Role;

fn session() -> State {
    let mut cfg = SessionConfig::new(BackendConfig::Local);
    cfg.budget_seconds = 5;
    let size = Size::new(640, 480);
    let mut st = session_state(cfg, "test", StreamGeometry::new(size, size), None, None);
    st.direct = true;
    st.begin_turn(0);
    st
}

fn result(id: &str, status: ActionStatus) -> ClientMsg {
    ClientMsg::ActionResult(ActionResult {
        action_id: id.into(),
        status,
        error: None,
        ts_us: 0,
        after_frame_seq: Some(2),
    })
}

#[tokio::test(start_paused = true)]
async fn clear_while_thinking_blocks_delayed_highlights_and_the_final_mark_only_for_this_turn() {
    use kotodama_proto::{collaboration::SPEECH_PREVIEW_ID, AnnotationKind, Point};
    let mut st = session();
    let (link, _backend) = link_pair(16);
    let (out, mut client) = mpsc::channel(16);
    let annotation = |id: &str| ModelOutput::Annotation {
        annotation: Annotation {
            kind: AnnotationKind::Highlight,
            id: id.into(),
            points: vec![Point::new(12, 13), Point::new(35, 32)],
            ttl_ms: 2800,
            ..Default::default()
        },
        after_interrupt: 0,
    };
    let typed = |text: &str| ClientMsg::UserText {
        text: text.into(),
        ts_us: 1,
        receipt: None,
    };
    on_model(&mut st, annotation(SPEECH_PREVIEW_ID), &link.input, &out).await;
    assert!(matches!(
        client.try_recv(),
        Ok(Out::Json(GatewayMsg::Annotation { .. }))
    ));
    on_client(&mut st, typed("/clear"), &link.input, &out).await;
    assert!(
        matches!(client.try_recv(), Ok(Out::Json(GatewayMsg::Annotation { annotation }))
        if annotation.kind == AnnotationKind::Clear && annotation.id.is_empty())
    );
    assert!(st.model_active);
    for id in [SPEECH_PREVIEW_ID, "final"] {
        on_model(&mut st, annotation(id), &link.input, &out).await;
    }
    assert!(client.try_recv().is_err());
    turn_done(&mut st, &out).await;
    assert!(matches!(
        client.try_recv(),
        Ok(Out::Json(GatewayMsg::TurnDone))
    ));
    on_client(&mut st, typed("圈出保存按钮"), &link.input, &out).await;
    on_model(&mut st, annotation("new"), &link.input, &out).await;
    assert!(
        matches!(client.try_recv(), Ok(Out::Json(GatewayMsg::Annotation { annotation }))
        if annotation.id == "new")
    );
}

#[tokio::test(start_paused = true)]
async fn reviewed_checkbox_requires_stable_pixels_and_a_dispatched_receipt() {
    use crate::safety::{Region, SafetyMonitor, SafetyPolicy};
    use kotodama_proto::{MouseButton, Point, VideoFrame};
    for changed in [false, true] {
        let mut st = session();
        st.safety = SafetyMonitor::new(SafetyPolicy {
            confirm_regions: vec![Region {
                name: "review list".into(),
                x0: 0,
                y0: 0,
                x1: 40,
                y1: 40,
            }],
            ..Default::default()
        });
        st.strict_frame = true;
        st.safety.set_geometry(st.geometry);
        let (link, mut backend) = link_pair(16);
        let (out, mut client) = mpsc::channel(16);
        let frame = |seq, value| {
            MediaPacket::Video(VideoFrame {
                seq,
                width: 640,
                height: 480,
                ts_us: 0,
                jpeg: vec![255, 216, value, 255, 217],
            })
        };
        on_media(&mut st, frame(u32::MAX, 5), &link.input, &link.video, &out).await;
        let id = format!("{DIRECT_CHECK_PREFIX}1");
        assert!(!st.stale_checkbox(&id, Some(u32::MAX)));
        let proposal = ModelOutput::Action {
            action_id: id.clone(),
            action: Action::Click {
                at: Some(Point::new(10, 20)),
                count: 1,
                button: MouseButton::Left,
                modifiers: vec![],
            },
            frame_seq: Some(u32::MAX),
            crop: None,
            after_interrupt: Some(0),
        };
        on_model(&mut st, proposal, &link.input, &out).await;
        assert!(matches!(
            client.try_recv(),
            Ok(Out::Json(GatewayMsg::ConfirmAction { action_id, .. }))
                if action_id == id
        ));
        assert_eq!(
            backend.input.try_recv().unwrap(),
            ModelIn::DirectReview(id.clone())
        );
        // A reply from a buggy client before approval must not advance a list.
        on_client(&mut st, result(&id, ActionStatus::Done), &link.input, &out).await;
        assert!(backend.input.try_recv().is_err() && client.try_recv().is_err());
        assert!(!st.closed_ids.contains(&id) && st.direct_receipt.is_none());
        on_media(
            &mut st,
            frame(0, if changed { 6 } else { 5 }),
            &link.input,
            &link.video,
            &out,
        )
        .await;
        // Even a transient replacement invalidates the original proposal.
        on_media(&mut st, frame(1, 5), &link.input, &link.video, &out).await;
        on_client(
            &mut st,
            ClientMsg::ConfirmReply {
                action_id: id.clone(),
                approved: true,
            },
            &link.input,
            &out,
        )
        .await;
        assert!(st.held.is_empty());
        if changed {
            assert!(client.try_recv().is_err() && st.in_flight.is_empty());
            assert!(matches!(
                backend.input.try_recv(),
                Ok(ModelIn::Control(ModelInput::ActionResult(r)))
                    if r.action_id == id && r.status == ActionStatus::Stale
            ));
        } else {
            let Out::Check(msg, claim, _) = client.try_recv().unwrap() else {
                panic!("expected an approved checkbox");
            };
            assert!(matches!(
                msg,
                GatewayMsg::Action { action_id, strict_frame: true, .. }
                    if action_id == id
            ));
            // An early receipt is still invalid until the writer claims the action.
            on_client(&mut st, result(&id, ActionStatus::Done), &link.input, &out).await;
            assert!(backend.input.try_recv().is_err() && st.usage.actions == 0);
            claim.send(Instant::now()).unwrap();
            on_client(&mut st, result(&id, ActionStatus::Done), &link.input, &out).await;
            assert_eq!(st.usage.actions, 1);
            assert!(st.queued_check.is_none() && st.direct_receipt.is_none());
            assert!(matches!(
                backend.input.try_recv(),
                Ok(ModelIn::Control(ModelInput::ActionResult(r)))
                    if r.action_id == id && r.status == ActionStatus::Done
            ));
        }
        assert!(client.try_recv().is_err() && backend.input.try_recv().is_err());
    }
}

fn checkbox(id: &str) -> Held {
    Held {
        action_id: format!("{DIRECT_CHECK_PREFIX}{id}"),
        action: Action::Click {
            at: Some(kotodama_proto::Point::new(10, 20)),
            count: 1,
            button: kotodama_proto::MouseButton::Left,
            modifiers: vec![],
        },
        frame_seq: Some(1),
        crop: None,
        ask: None,
    }
}

#[tokio::test(start_paused = true)]
async fn writer_cannot_claim_an_expired_check_before_the_gateway_tick() {
    for (limit, checkpoint, elapsed) in [(5, false, 5), (5, true, 3), (0, false, 30)] {
        let mut st = session();
        st.strict_frame = true;
        st.usage = Usage::new(limit, 0).checkpoints(checkpoint);
        let (out, rx) = mpsc::channel(2);
        let (io, peer) = tokio::io::duplex(2048);
        let sink = WebSocketStream::from_raw_socket(io, Role::Server, None).await;
        let mut peer = WebSocketStream::from_raw_socket(peer, Role::Client, None).await;
        st.held.push_back(checkbox("1"));
        flush_actions(&mut st, &out).await;
        assert!(st.queued_check.is_some());
        // Make the writer ready at the exact deadline, before the
        // session has an opportunity to close the claim channel.
        tokio::time::advance(Duration::from_secs(elapsed)).await;
        drop(out);
        write_out(sink, rx).await;
        assert!(matches!(
            peer.next().await.unwrap().unwrap(),
            Message::Close(_)
        ));
        st.sync_check(false);
        assert!(st.in_flight.is_empty() && st.usage.actions == 0);
    }
}

#[tokio::test(start_paused = true)]
async fn direct_resume_preserves_the_last_pre_resume_sequence_only_for_the_direct_model() {
    for direct in [true, false] {
        let mut st = session();
        st.direct = direct;
        st.last_frame_seq = Some(u32::MAX);
        let (link, mut backend) = link_pair(8);
        let (out, _client) = mpsc::channel(8);
        tokio::time::advance(Duration::from_secs(5)).await;
        st.usage.tick(Instant::now()).unwrap();
        st.usage.resume_work = true;
        on_client(&mut st, ClientMsg::ContinueBudget, &link.input, &out).await;
        let expected = if direct {
            ModelIn::DirectResumeBudget {
                last_frame_seq: u32::MAX,
            }
        } else {
            ModelIn::Control(ModelInput::ResumeBudget)
        };
        assert_eq!(backend.input.try_recv().unwrap(), expected);
        assert!(backend.input.try_recv().is_err());
    }
}

#[tokio::test(start_paused = true)]
async fn blocked_writer_skips_cancelled_checkbox_and_sends_the_next_once() {
    for correction in [false, true] {
        let mut st = session();
        st.strict_frame = true;
        st.barge_in = false;
        let (link, mut backend) = link_pair(16);
        let (out, rx) = mpsc::channel(8);
        let (io, peer) = tokio::io::duplex(64);
        let sink = WebSocketStream::from_raw_socket(io, Role::Server, None).await;
        let mut peer = WebSocketStream::from_raw_socket(peer, Role::Client, None).await;
        // One frame larger than the pipe blocks the actual writer until we read.
        out.try_send(Out::Binary(vec![0; 128])).unwrap();
        let mut writer = Box::pin(write_out(sink, rx));
        assert!(writer.as_mut().now_or_never().is_none());
        let first = checkbox("1");
        let old = first.action_id.clone();
        st.held.push_back(first);
        flush_actions(&mut st, &out).await;
        assert!(writer.as_mut().now_or_never().is_none());
        let input = if correction {
            ClientMsg::UserText {
                text: "改选第三项".into(),
                ts_us: 1,
                receipt: None,
            }
        } else {
            ClientMsg::Stop {
                ts_us: 1,
                reason: None,
            }
        };
        on_client(&mut st, input, &link.input, &out).await;
        assert!(st.queued_check.is_none() && st.direct_receipt.is_none());
        assert!(st.in_flight.is_empty() && st.closed_ids.contains(&old));
        assert_eq!(st.usage.actions, 0);
        assert!(st.lat.speech_end_to_action.is_empty());
        assert!(matches!(backend.input.try_recv(),
            Ok(ModelIn::Control(ModelInput::ActionResult(r)))
                if r.action_id == old && r.status == ActionStatus::Cancelled));
        assert!(matches!(
            backend.input.try_recv(),
            Ok(ModelIn::Control(ModelInput::Interrupt {
                interrupt_id: 1,
                ..
            }))
        ));
        if correction {
            assert!(matches!(
                backend.input.try_recv(),
                Ok(ModelIn::DirectText { .. })
            ));
        } else {
            st.begin_turn(0);
        }
        let second = checkbox("2");
        let new = second.action_id.clone();
        st.held.push_back(second);
        flush_actions(&mut st, &out).await;
        on_client(&mut st, result(&old, ActionStatus::Done), &link.input, &out).await;
        assert!(backend.input.try_recv().is_err());
        let read = async {
            assert!(matches!(
                peer.next().await.unwrap().unwrap(),
                Message::Binary(_)
            ));
            for cancel in [true, false] {
                let Message::Text(t) = peer.next().await.unwrap().unwrap() else {
                    panic!()
                };
                let msg = serde_json::from_str::<GatewayMsg>(&t).unwrap();
                if cancel {
                    assert!(matches!(msg, GatewayMsg::Cancel { .. }));
                } else {
                    assert!(
                        matches!(msg, GatewayMsg::Action { action_id, strict_frame: true, .. } if action_id == new)
                    );
                }
            }
            on_client(&mut st, result(&new, ActionStatus::Done), &link.input, &out).await;
            drop(out);
            assert!(matches!(
                peer.next().await.unwrap().unwrap(),
                Message::Close(_)
            ));
        };
        tokio::time::timeout(Duration::from_secs(1), async { tokio::join!(writer, read) })
            .await
            .unwrap();
        assert_eq!(st.usage.actions, 1);
        assert_eq!(st.lat.action_roundtrip.len(), 1);
        assert!(
            st.in_flight.is_empty() && st.direct_receipt.is_none() && st.queued_check.is_none()
        );
        assert!(matches!(backend.input.try_recv(),
            Ok(ModelIn::Control(ModelInput::ActionResult(r)))
                if r.action_id == new && r.status == ActionStatus::Done));
        assert!(backend.input.try_recv().is_err());
    }
}

#[tokio::test(start_paused = true)]
async fn full_queue_leaves_approved_check_interruptible() {
    for stop in [false, true] {
        let mut st = session();
        st.strict_frame = true;
        st.usage.tick(Instant::now()); // The initial usage report has already gone out.
        st.direct_screen = Some((1, 0));
        st.last_frame_seq = Some(1);
        let (mut link, mut backend) = link_pair(8);
        let (out, mut rx) = mpsc::channel(1);
        out.try_send(Out::Binary(vec![])).unwrap();
        st.held.push_back(checkbox("1"));
        assert!(flush_actions(&mut st, &out).now_or_never().is_some());
        assert!(st.ready_check() && st.queued_check.is_none());
        if stop {
            let mut cancel = Box::pin(interrupt(&mut st, "user_stop", &link.input, &out));
            assert!(cancel.as_mut().now_or_never().is_none());
            rx.try_recv().unwrap();
            cancel.await;
            assert!(matches!(
                rx.try_recv(),
                Ok(Out::Json(GatewayMsg::Cancel { .. }))
            ));
            assert!(matches!(backend.input.try_recv(),
                Ok(ModelIn::Control(ModelInput::ActionResult(r))) if r.status == ActionStatus::Cancelled));
        } else {
            rx.try_recv().unwrap();
            poll_session(&mut st, &mut link, &out).await;
            assert!(matches!(rx.try_recv(), Ok(Out::Check(..))));
        }
        assert!(st.held.is_empty() && st.in_flight.is_empty() && st.usage.actions == 0);
    }
}

#[tokio::test(start_paused = true)]
async fn budget_pause_settles_only_unclaimed_checks_locally() {
    for sent in [false, true] {
        let mut st = session();
        st.strict_frame = true;
        let (mut link, mut backend) = link_pair(16);
        let (out, mut client) = mpsc::channel(8);
        st.held.push_back(checkbox("1"));
        flush_actions(&mut st, &out).await;
        let Out::Check(GatewayMsg::Action { action_id, .. }, claim, _) = client.try_recv().unwrap()
        else {
            panic!()
        };
        let mut claim = Some(claim);
        if sent {
            claim.take().unwrap().send(Instant::now()).unwrap();
        }
        tokio::time::advance(Duration::from_secs(5)).await;
        tick(&mut st, &mut link, &out).await;
        assert!(st.queued_check.is_none() && st.direct_receipt.is_none());
        assert_eq!(st.in_flight.contains_key(&action_id), sent);
        assert_eq!(st.usage.actions, u64::from(sent));
        if let Some(claim) = claim {
            assert!(claim.send(Instant::now()).is_err());
            assert!(matches!(backend.input.try_recv(),
                Ok(ModelIn::Control(ModelInput::ActionResult(r)))
                    if r.action_id == action_id && r.status == ActionStatus::Cancelled));
        }
        assert!(matches!(backend.input.try_recv(),
            Ok(ModelIn::Control(ModelInput::Interrupt { reason, .. })) if reason == "budget"));
        for _ in 0..2 {
            on_client(
                &mut st,
                result(&action_id, ActionStatus::Done),
                &link.input,
                &out,
            )
            .await;
        }
        if sent {
            assert!(matches!(backend.input.try_recv(),
                Ok(ModelIn::Control(ModelInput::ActionResult(r)))
                    if r.action_id == action_id && r.status == ActionStatus::Done));
        }
        assert!(st.in_flight.is_empty() && st.closed_ids.contains(&action_id));
        assert!(backend.input.try_recv().is_err());
    }
}

#[tokio::test]
async fn no_barge_in_keeps_dispatched_actions_but_supersedes_queued_proposals() {
    for spoken in [false, true] {
        let mut st = session();
        st.barge_in = false;
        let (link, mut backend) = link_pair(32);
        let (out, mut client) = mpsc::channel(32);
        let old = ModelOutput::Action {
            action_id: "queued".into(),
            action: Action::Wait { duration_ms: 10 },
            frame_seq: Some(1),
            crop: None,
            after_interrupt: Some(0),
        };
        // Model output is queued but hasn't been approved or dispatched yet.
        if spoken {
            let chunk = kotodama_proto::AudioChunk {
                seq: 1,
                ts_us: 1,
                sample_rate: 16000,
                channels: 1,
                samples: vec![9000; 1600],
            };
            on_media(
                &mut st,
                MediaPacket::AudioIn(chunk),
                &link.input,
                &link.video,
                &out,
            )
            .await;
            assert!(matches!(backend.input.try_recv(), Ok(ModelIn::Audio(_))));
            assert!(matches!(
                client.try_recv(),
                Ok(Out::Json(GatewayMsg::Vad { speaking: true, .. }))
            ));
        } else {
            let change = ClientMsg::UserText {
                text: "改选第三项".into(),
                ts_us: 1,
                receipt: None,
            };
            on_client(&mut st, change, &link.input, &out).await;
        }
        assert!(matches!(
            client.try_recv(),
            Ok(Out::Json(GatewayMsg::Cancel { .. }))
        ));
        assert!(matches!(
            backend.input.try_recv(),
            Ok(ModelIn::Control(ModelInput::Interrupt {
                interrupt_id: 1,
                ..
            }))
        ));
        if spoken {
            assert!(matches!(
                backend.input.try_recv(),
                Ok(ModelIn::Control(ModelInput::SpeechStart { .. }))
            ));
        } else {
            assert!(matches!(
                backend.input.try_recv(),
                Ok(ModelIn::DirectText { .. })
            ));
        }
        on_model(&mut st, old, &link.input, &out).await;
        assert!(client.try_recv().is_err() && st.in_flight.is_empty());
        assert!(matches!(
            backend.input.try_recv(),
            Ok(ModelIn::Control(ModelInput::ActionResult(r)))
                if r.status == ActionStatus::Cancelled
        ));
        st.begin_turn(0);
        st.direct_receipt = Some((
            "dispatched".into(),
            Instant::now() + Duration::from_secs(30),
        ));
        assert!(!st.pending_direct_decision());
    }
}

// Drive the real budget tick up to the next idle select. Neither endpoint
// has any pending input, so no timer or socket has to win a race.
async fn tick(st: &mut State, link: &mut ModelLink, out: &mpsc::Sender<Out>) {
    poll_session(st, link, out).await;
    assert!(st.usage.paused());
}

async fn poll_session(st: &mut State, link: &mut ModelLink, out: &mpsc::Sender<Out>) {
    let (io, _peer) = tokio::io::duplex(1024);
    let (_, mut stream) = WebSocketStream::from_raw_socket(io, Role::Server, None)
        .await
        .split();
    assert!(event_loop(
        st,
        &mut stream,
        &mut link.events,
        &link.input,
        &link.video,
        out
    )
    .now_or_never()
    .is_none());
}

#[tokio::test(start_paused = true)]
async fn receipt_at_deadline() {
    check_receipt(true).await;
}

#[tokio::test(start_paused = true)]
async fn receipt_while_paused() {
    check_receipt(false).await;
}

async fn check_receipt(at_deadline: bool) {
    let mut st = session();
    let (mut link, mut backend) = link_pair(16);
    let (out, mut client) = mpsc::channel(16);
    st.held.push_back(Held {
        action_id: "a".into(),
        action: Action::Wait { duration_ms: 10 },
        frame_seq: None,
        crop: None,
        ask: None,
    });
    flush_actions(&mut st, &out).await;
    assert!(matches!(
        client.try_recv(),
        Ok(Out::Json(GatewayMsg::Action { .. }))
    ));
    assert!(st.direct_receipt.is_some());
    tokio::time::advance(Duration::from_secs(5)).await;
    assert!(st.usage.expired(Instant::now()) && !st.usage.paused());
    let done = result("a", ActionStatus::Done);
    if at_deadline {
        // stream.next() won select, but the deadline has already passed.
        on_client(&mut st, done.clone(), &link.input, &out).await;
    }
    tick(&mut st, &mut link, &out).await;
    if !at_deadline {
        on_client(&mut st, done, &link.input, &out).await;
    }
    assert!(st.in_flight.is_empty());
    assert!(st.direct_receipt.is_none());
    assert!(st.closed_ids.contains("a"));
    assert!(matches!(backend.input.try_recv(),
        Ok(ModelIn::Control(ModelInput::Interrupt { reason, .. })) if reason == "budget"));
    assert!(matches!(backend.input.try_recv(),
        Ok(ModelIn::Control(ModelInput::ActionResult(r))) if r.action_id == "a" && r.status == ActionStatus::Done));

    for msg in [
        result("a", ActionStatus::Cancelled),
        result("unknown", ActionStatus::Done),
    ] {
        on_client(&mut st, msg, &link.input, &out).await;
    }
    assert_eq!(st.lat.action_roundtrip.len(), 1);
    assert!(!st.closed_ids.contains("unknown"));
    assert!(backend.input.try_recv().is_err());
    assert!(matches!(
        client.try_recv(),
        Ok(Out::Json(GatewayMsg::Cancel { .. }))
    ));
    assert!(matches!(
        client.try_recv(),
        Ok(Out::Json(GatewayMsg::Usage { paused: true, .. }))
    ));
    assert!(client.try_recv().is_err());

    on_client(&mut st, ClientMsg::ContinueBudget, &link.input, &out).await;
    assert_eq!(
        backend.input.try_recv().unwrap(),
        ModelIn::Control(ModelInput::ResumeBudget)
    );
    st.workspace_tools.push("read".into());
    let call = ModelOutput::WorkspaceCall {
        req_id: "next".into(),
        name: "read".into(),
        args: serde_json::json!({}),
        after_interrupt: st.interrupt_id,
    };
    on_model(&mut st, call, &link.input, &out).await;
    assert!(matches!(
        client.try_recv(),
        Ok(Out::Json(GatewayMsg::Usage { paused: false, .. }))
    ));
    assert!(
        matches!(client.try_recv(), Ok(Out::Json(GatewayMsg::WorkspaceCall { req_id, .. })) if req_id == "next")
    );
    assert!(backend.input.try_recv().is_err());
}

#[tokio::test(start_paused = true)]
async fn approval_and_new_text_stay_blocked_across_the_deadline() {
    let mut st = session();
    let (mut link, mut backend) = link_pair(16);
    let (out, mut client) = mpsc::channel(16);
    let action = Action::TypeText {
        text: "review".into(),
    };
    st.held.push_back(Held {
        action_id: "held".into(),
        action: action.clone(),
        frame_seq: None,
        crop: None,
        ask: Some((action, "confirm".into())),
    });
    let blocked = [
        ClientMsg::ConfirmReply {
            action_id: "held".into(),
            approved: true,
        },
        ClientMsg::UserText {
            text: "new task".into(),
            ts_us: 0,
            receipt: Some(1),
        },
    ];
    tokio::time::advance(Duration::from_secs(5)).await;
    for m in blocked.clone() {
        on_client(&mut st, m, &link.input, &out).await;
    }
    assert!(st.held.front().unwrap().ask.is_some());
    assert!(client.try_recv().is_err());
    assert!(backend.input.try_recv().is_err());

    tick(&mut st, &mut link, &out).await;
    for m in blocked {
        on_client(&mut st, m, &link.input, &out).await;
    }
    on_client(
        &mut st,
        result("held", ActionStatus::Done),
        &link.input,
        &out,
    )
    .await;
    assert!(matches!(backend.input.try_recv(),
        Ok(ModelIn::Control(ModelInput::ActionResult(r))) if r.action_id == "held" && r.status == ActionStatus::Cancelled));
    assert!(matches!(backend.input.try_recv(),
        Ok(ModelIn::Control(ModelInput::Interrupt { reason, .. })) if reason == "budget"));
    assert!(backend.input.try_recv().is_err());
    assert_eq!(st.usage.actions, 0);
    assert!(st.lat.action_roundtrip.is_empty());
    assert!(matches!(
        client.try_recv(),
        Ok(Out::Json(GatewayMsg::Cancel { .. }))
    ));
    assert!(matches!(
        client.try_recv(),
        Ok(Out::Json(GatewayMsg::Usage { paused: true, .. }))
    ));
    assert!(client.try_recv().is_err());
}

#[tokio::test(start_paused = true)]
async fn stop_then_late_success_does_not_rearm_resume() {
    let mut st = session();
    let (mut link, mut backend) = link_pair(16);
    let (out, _client) = mpsc::channel(16);
    st.in_flight.insert("a".into(), 0);
    st.direct_receipt = Some(("a".into(), Instant::now() + Duration::from_secs(30)));
    tokio::time::advance(Duration::from_secs(5)).await;
    let stop = ClientMsg::Stop {
        ts_us: 0,
        reason: None,
    };
    on_client(&mut st, stop, &link.input, &out).await;
    tick(&mut st, &mut link, &out).await;
    on_client(&mut st, result("a", ActionStatus::Done), &link.input, &out).await;
    on_client(&mut st, ClientMsg::ContinueBudget, &link.input, &out).await;
    for expected in ["user_stop", "budget"] {
        assert!(matches!(backend.input.try_recv(),
            Ok(ModelIn::Control(ModelInput::Interrupt { reason, .. })) if reason == expected));
    }
    assert!(matches!(backend.input.try_recv(),
        Ok(ModelIn::Control(ModelInput::ActionResult(r))) if r.action_id == "a"));
    assert!(backend.input.try_recv().is_err());
    assert!(st.in_flight.is_empty());
    assert!(!st.usage.paused() && !st.model_active);
}

#[tokio::test(start_paused = true)]
async fn action_timeout_still_wins_a_shared_deadline() {
    let mut st = session();
    let (mut link, mut backend) = link_pair(16);
    let (out, _client) = mpsc::channel(16);
    let timeout = receipt_timeout(&Action::Wait { duration_ms: 10 });
    st.usage = Usage::new(timeout.as_secs(), 0);
    st.in_flight.insert("a".into(), 0);
    st.direct_receipt = Some(("a".into(), Instant::now() + timeout));
    tokio::time::advance(timeout).await;
    on_client(&mut st, result("a", ActionStatus::Done), &link.input, &out).await;
    tick(&mut st, &mut link, &out).await;
    on_client(&mut st, ClientMsg::ContinueBudget, &link.input, &out).await;
    for expected in ["action_timeout", "budget"] {
        assert!(matches!(backend.input.try_recv(),
            Ok(ModelIn::Control(ModelInput::Interrupt { reason, .. })) if reason == expected));
    }
    assert!(backend.input.try_recv().is_err());
    assert!(st.in_flight.is_empty() && st.closed_ids.contains("a"));
    assert!(st.lat.action_roundtrip.is_empty());
    assert!(!st.model_active);
}
