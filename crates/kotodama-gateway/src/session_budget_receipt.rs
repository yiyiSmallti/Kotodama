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

// Drive the real budget tick up to the next idle select. Neither endpoint
// has any pending input, so no timer or socket has to win a race.
async fn tick(st: &mut State, link: &mut ModelLink, out: &mpsc::Sender<Out>) {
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
    assert!(st.usage.paused());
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
