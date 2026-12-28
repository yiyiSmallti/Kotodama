//! Raw client and synthetic model on loopback. Use ordered messages as barriers,
//! not sleeps: the model must never see SpeechEnd for a discarded utterance.

use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use kotodama_gateway::{serve, BackendConfig, SessionConfig};
use kotodama_proto::{AudioChunk, MediaPacket, PROTOCOL_VERSION, STOP_MUTED};
use serde_json::{json, Value};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::timeout;
use tokio_tungstenite::{accept_async, client_async, tungstenite::Message, WebSocketStream};

type Socket = WebSocketStream<TcpStream>;

async fn send(ws: &mut Socket, value: Value) {
    ws.send(Message::Text(value.to_string().into()))
        .await
        .unwrap();
}

async fn next(ws: &mut Socket, kind: &str) -> Value {
    timeout(Duration::from_secs(5), async {
        loop {
            match ws.next().await.unwrap().unwrap() {
                Message::Binary(b) => {
                    assert!(matches!(
                        MediaPacket::decode(&b),
                        Ok(MediaPacket::AudioIn(_))
                    ));
                }
                Message::Text(t) => {
                    let m: Value = serde_json::from_str(&t).unwrap();
                    assert_eq!(m["type"], kind, "{m}");
                    return m;
                }
                other => panic!("unexpected message {other:?}"),
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("missing {kind}"))
}

async fn connect(cfg: SessionConfig) -> Socket {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(serve(listener, cfg));
    let tcp = TcpStream::connect(addr).await.unwrap();
    tcp.set_nodelay(true).unwrap();
    let (mut client, _) = client_async(format!("ws://{addr}"), tcp).await.unwrap();
    let size = json!({"width":100, "height":100});
    send(
        &mut client,
        json!({"type":"hello","protocol":PROTOCOL_VERSION,"stream":{
            "geometry":{"screen":size,"stream":size},"max_fps":8.0,"idle_fps":1.0,
            "audio":{"sample_rate":16000,"channels":1},"platform":"synthetic"
        }}),
    )
    .await;
    client
}

async fn session(budget_tokens: u64) -> (Socket, Socket) {
    let api = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut cfg = SessionConfig::new(BackendConfig::Ws {
        url: format!("ws://{}", api.local_addr().unwrap()),
    });
    cfg.budget_tokens = budget_tokens;
    cfg.vad.end_ms = 40;
    // Even a very long guard must not apply until audio has actually been sent.
    cfg.echo_tail_ms = 60_000;
    let mut client = connect(cfg).await;
    let (tcp, _) = timeout(Duration::from_secs(5), api.accept())
        .await
        .unwrap()
        .unwrap();
    tcp.set_nodelay(true).unwrap();
    let mut model = accept_async(tcp).await.unwrap();
    next(&mut model, "session_start").await;
    next(&mut client, "welcome").await;
    if budget_tokens > 0 {
        next(&mut client, "token_usage").await;
        next(&mut client, "usage").await;
    }
    (client, model)
}

async fn direct_session(budget_tokens: u64) -> (Socket, TcpListener) {
    use kotodama_gateway::model::direct::Config;

    let api = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut cfg = SessionConfig::new(BackendConfig::Direct(Config {
        base: format!("http://{}/v1", api.local_addr().unwrap()),
        model: "synthetic".into(),
        speech_language: "off".into(),
    }));
    cfg.barge_in = false;
    cfg.budget_tokens = budget_tokens;
    let mut client = connect(cfg).await;
    next(&mut client, "welcome").await;
    if budget_tokens > 0 {
        next(&mut client, "token_usage").await;
        assert_eq!(next(&mut client, "usage").await["paused"], false);
    }
    (client, api)
}

fn typed(text: &str) -> Value {
    json!({"type":"user_text","text":text,"ts_us":0})
}

fn click(x: u32) -> Value {
    json!({"type":"click","at":{"x":x,"y":40},"button":"left","count":1})
}

async fn frame(client: &mut Socket, seq: u32) {
    let frame = MediaPacket::Video(kotodama_proto::VideoFrame {
        seq,
        ts_us: 0,
        width: 100,
        height: 100,
        jpeg: vec![255, 216, 255, 217],
    });
    client
        .send(Message::Binary(frame.encode().into()))
        .await
        .unwrap();
}

// Keep the provider envelope valid even when testing malformed model output.
// Return the structured user prompt that actually crossed the HTTP boundary.
async fn direct_reply(api: &TcpListener, content: &str, tokens: u64) -> Value {
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

    timeout(Duration::from_secs(5), async {
        let (tcp, _) = api.accept().await.unwrap();
        let mut reader = BufReader::new(tcp);
        let mut head = String::new();
        while !head.ends_with("\r\n\r\n") {
            assert_ne!(reader.read_line(&mut head).await.unwrap(), 0);
        }
        let len: usize = head
            .lines()
            .filter_map(|line| line.split_once(':'))
            .find(|(k, _)| k.eq_ignore_ascii_case("content-length"))
            .unwrap()
            .1
            .trim()
            .parse()
            .unwrap();
        assert!(len < 1024 * 1024);
        let mut request = vec![0; len];
        reader.read_exact(&mut request).await.unwrap();
        let request: Value = serde_json::from_slice(&request).unwrap();
        let mut body = json!({"choices":[{"message":{"content":content}}]});
        if tokens > 0 {
            body["usage"] = json!({"total_tokens":tokens});
        }
        let body = body.to_string();
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        reader.get_mut().write_all(response.as_bytes()).await.unwrap();
        let prompt = request["messages"][1]["content"][0]["text"].as_str().unwrap();
        serde_json::from_str(prompt).unwrap()
    }).await.expect("missing synthetic direct request")
}

#[tokio::test]
async fn direct_typed_stop_cancels_a_dispatched_action_even_without_barge_in() {
    let (mut client, api) = direct_session(0).await;
    send(&mut client, typed("wait for the page")).await;
    frame(&mut client, 1).await;
    // The raw client never sends a result, so the wait is still in flight.
    direct_reply(&api, r#"{"action":{"type":"wait","duration_ms":1000}}"#, 0).await;
    let action = next(&mut client, "action").await;
    assert_eq!(action["action"]["type"], "wait");

    send(&mut client, typed("点击停手按钮")).await;
    send(&mut client, json!({"type":"ping","ts_us":1})).await;
    next(&mut client, "pong").await;
    send(&mut client, typed(" 停手！ ")).await;
    assert_eq!(
        next(&mut client, "cancel").await,
        json!({"type":"cancel","action_ids":[],"reason":"new_user_text"})
    );
    next(&mut client, "annotation").await;
    assert_eq!(next(&mut client, "assistant_text").await["is_final"], true);
    next(&mut client, "turn_done").await;

    // A late cancellation receipt settles that action. An idle stop needs no
    // further interrupt, and the receipt must not revive the cancelled task.
    send(
        &mut client,
        json!({"type":"action_result","action_id":action["action_id"],
        "status":"cancelled","ts_us":2}),
    )
    .await;
    send(&mut client, typed("Stop.")).await;
    next(&mut client, "annotation").await;
    next(&mut client, "assistant_text").await;
    next(&mut client, "turn_done").await;
}

#[tokio::test]
async fn missing_direct_receipt_stops_without_replaying_or_timing_out_human_review() {
    let (mut client, api) = direct_session(0).await;
    send(&mut client, typed("提交申请")).await;
    frame(&mut client, 1).await;
    let proposal = json!({"intent":"submit_form","action":click(11)});
    direct_reply(&api, &proposal.to_string(), 0).await;
    let held = next(&mut client, "confirm_action").await;
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(180)).await;
    tokio::time::resume();
    send(
        &mut client,
        json!({"type":"confirm_reply","action_id":held["action_id"],"approved":true}),
    )
    .await;
    let sent = next(&mut client, "action").await;
    assert_eq!(sent["action_id"], held["action_id"]);
    // Never send the receipt. Neither a frame nor an unrelated receipt
    // settles this action. A late success must not resurrect its goal.
    frame(&mut client, 2).await;
    send(
        &mut client,
        json!({"type":"action_result","action_id":"other","status":"done","ts_us":2}),
    )
    .await;
    send(&mut client, json!({"type":"ping","ts_us":3})).await;
    next(&mut client, "pong").await;
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(31)).await;
    tokio::time::resume();
    assert_eq!(
        next(&mut client, "cancel").await["reason"],
        "action_timeout"
    );
    let error = next(&mut client, "error").await;
    assert!(error["message"].as_str().unwrap().contains("结果未知"));
    send(
        &mut client,
        json!({"type":"action_result","action_id":sent["action_id"],"status":"done","ts_us":4}),
    )
    .await;
    send(&mut client, typed("继续执行")).await;
    assert!(next(&mut client, "assistant_text").await["text"]
        .as_str()
        .unwrap()
        .contains("已停止"));
    next(&mut client, "turn_done").await;
    frame(&mut client, 3).await;
    send(&mut client, typed("看看当前时间")).await;
    let fresh = direct_reply(&api, r#"{"text":"十点"}"#, 0).await;
    assert_eq!(fresh["goal"], "看看当前时间");
    assert!(!fresh.to_string().contains("提交申请"));
    next(&mut client, "assistant_text").await;
    next(&mut client, "turn_done").await;
}

#[tokio::test]
async fn direct_typing_allows_deliberate_pacing_and_stop_retires_its_timer() {
    let (mut client, api) = direct_session(0).await;
    send(&mut client, typed("录入草稿")).await;
    frame(&mut client, 1).await;
    let proposal = json!({"intent":"draft","action":{"type":"type_text","text":"字".repeat(1000)}});
    direct_reply(&api, &proposal.to_string(), 0).await;
    let sent = next(&mut client, "action").await;
    assert_eq!(sent["action"]["type"], "type_text");
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(45)).await;
    tokio::time::resume();
    send(&mut client, typed("停手")).await;
    assert_eq!(next(&mut client, "cancel").await["reason"], "new_user_text");
    next(&mut client, "annotation").await;
    next(&mut client, "assistant_text").await;
    next(&mut client, "turn_done").await;
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(60)).await;
    tokio::time::resume();
    send(&mut client, json!({"type":"ping","ts_us":5})).await;
    next(&mut client, "pong").await;
}

#[tokio::test]
async fn direct_typed_stop_while_paused_forgets_the_resumable_goal() {
    // Exercise the entire post-stop path with the protocol control first.
    for command in [json!({"type":"stop","ts_us":0}), typed("停手")] {
        check_paused_direct_stop(command).await;
    }
}

async fn check_paused_direct_stop(command: Value) {
    let (mut client, api) = direct_session(10).await;
    let old = "提交旧版申请";
    send(&mut client, typed(old)).await;
    frame(&mut client, 1).await;
    // Bill an action, not a final answer: the budget interrupts an active
    // goal before the proposal can be released to the desktop.
    let proposal = json!({"intent":"submit_form","action":click(11)});
    let prompt = direct_reply(&api, &proposal.to_string(), 10).await;
    assert_eq!(prompt["goal"], old);
    assert_eq!(next(&mut client, "token_usage").await["tokens"], 10);
    assert_eq!(next(&mut client, "cancel").await["reason"], "budget");
    assert_eq!(next(&mut client, "usage").await["paused"], true);

    send(&mut client, command).await;
    send(&mut client, json!({"type":"ping","ts_us":1})).await;
    assert_eq!(
        next(&mut client, "cancel").await,
        json!({"type":"cancel","action_ids":[],"reason":"user_stop"})
    );
    next(&mut client, "pong").await;
    send(&mut client, json!({"type":"continue_budget"})).await;
    assert_eq!(next(&mut client, "token_usage").await["budget_tokens"], 20);
    assert_eq!(next(&mut client, "usage").await["paused"], false);

    // Give a wrongly resumed task a fresh frame. The very first subsequent
    // HTTP request must instead be for the unrelated goal, with no correction.
    frame(&mut client, 2).await;
    send(&mut client, json!({"type":"ping","ts_us":2})).await;
    next(&mut client, "pong").await;
    send(&mut client, typed("打开日历")).await;
    frame(&mut client, 3).await;
    let new = json!({"intent":"navigate","action":click(75)});
    let prompt = direct_reply(&api, &new.to_string(), 0).await;
    assert_eq!(prompt["goal"], "打开日历");
    assert_eq!(prompt["corrections_oldest_first"], json!([]));
    assert!(!prompt.to_string().contains(old));
    assert_eq!(next(&mut client, "action").await["action"], new["action"]);
}

#[tokio::test]
async fn direct_correction_retires_only_undispatched_approval_without_barge_in() {
    let (mut client, api) = direct_session(0).await;
    let goal = "打开资料面板";
    let change = "改成右侧的预览页";
    send(&mut client, typed(goal)).await;
    frame(&mut client, 1).await;
    let old = json!({"intent":"submit_form","action":click(12)});
    direct_reply(&api, &old.to_string(), 0).await;
    let held = next(&mut client, "confirm_action").await;
    assert_eq!(held["action"], old["action"]);

    send(&mut client, typed(change)).await;
    send(
        &mut client,
        json!({"type":"confirm_reply","action_id":held["action_id"],"approved":true}),
    )
    .await;
    send(&mut client, json!({"type":"ping","ts_us":1})).await;
    assert_eq!(next(&mut client, "cancel").await["reason"], "new_user_text");
    next(&mut client, "pong").await;
    frame(&mut client, 2).await;
    let new = json!({"intent":"navigate","action":click(78)});
    let prompt = direct_reply(&api, &new.to_string(), 0).await;
    assert_eq!(prompt["goal"], goal);
    assert_eq!(prompt["corrections_oldest_first"], json!([change]));
    let action = next(&mut client, "action").await;
    assert_ne!(action["action_id"], held["action_id"]);
    assert_eq!(action["action"], new["action"]);
    assert_eq!(action["frame_seq"], 2);

    // This time the action really was dispatched. A correction and a fresh
    // frame cannot replace the matching receipt or start another plan early.
    let follow_up = "之后回到列表";
    send(&mut client, typed(follow_up)).await;
    frame(&mut client, 3).await;
    send(&mut client, json!({"type":"ping","ts_us":2})).await;
    next(&mut client, "pong").await;
    send(
        &mut client,
        json!({"type":"action_result","action_id":action["action_id"],
        "status":"done","ts_us":3,"after_frame_seq":4}),
    )
    .await;
    frame(&mut client, 4).await;
    let prompt = direct_reply(&api, r#"{"text":"已完成"}"#, 0).await;
    assert_eq!(prompt["goal"], goal);
    assert_eq!(
        prompt["corrections_oldest_first"],
        json!([change, follow_up])
    );
    assert_eq!(
        prompt["recent_progress"].as_array().unwrap().last(),
        Some(&json!("click on frame 2: Done"))
    );
    assert_eq!(next(&mut client, "assistant_text").await["text"], "已完成");
    next(&mut client, "turn_done").await;
}

#[tokio::test]
async fn a_billed_error_remains_visible_and_budget_approval_alone_does_not_retry_it() {
    let (mut client, api) = direct_session(10).await;
    send(&mut client, typed("检查草稿")).await;
    frame(&mut client, 1).await;
    direct_reply(&api, r#"{"action":"#, 10).await;
    assert_eq!(next(&mut client, "token_usage").await["tokens"], 10);
    assert_eq!(next(&mut client, "cancel").await["reason"], "budget");
    assert_eq!(next(&mut client, "usage").await["paused"], true);
    let error = next(&mut client, "error").await;
    assert!(
        error["message"].as_str().unwrap().contains("继续"),
        "{error}"
    );
    next(&mut client, "turn_done").await;

    send(&mut client, json!({"type":"continue_budget"})).await;
    next(&mut client, "token_usage").await;
    assert_eq!(next(&mut client, "usage").await["paused"], false);
    frame(&mut client, 2).await;
    send(&mut client, json!({"type":"ping","ts_us":7})).await;
    next(&mut client, "pong").await;
    send(&mut client, typed("继续执行")).await;
    frame(&mut client, 3).await;
    let prompt = direct_reply(&api, r#"{"text":"完成检查"}"#, 0).await;
    assert_eq!(prompt["goal"], "检查草稿");
    assert!(prompt["recent_progress"]
        .to_string()
        .contains("User requested continuation"));
    assert_eq!(
        next(&mut client, "assistant_text").await["text"],
        "完成检查"
    );
    next(&mut client, "turn_done").await;
}

#[tokio::test]
async fn direct_continue_after_bad_json_keeps_submission_review_for_navigation() {
    let (mut client, api) = direct_session(0).await;
    send(&mut client, typed("提交申请")).await;
    frame(&mut client, 1).await;
    let prompt = direct_reply(&api, r#"{"action":"#, 0).await;
    assert_eq!(prompt["goal"], "提交申请");
    let error = next(&mut client, "error").await;
    assert!(
        error["message"].as_str().unwrap().contains("继续"),
        "{error}"
    );
    next(&mut client, "turn_done").await;

    send(&mut client, typed("继续")).await;
    frame(&mut client, 2).await;
    let proposal = json!({"intent":"navigate","action":click(56)});
    let prompt = direct_reply(&api, &proposal.to_string(), 0).await;
    assert_eq!(prompt["goal"], "提交申请");
    let held = next(&mut client, "confirm_action").await;
    assert_eq!(held["action"], proposal["action"]);
    assert_eq!(held["reason"], "may submit a form");
    send(&mut client, json!({"type":"ping","ts_us":1})).await;
    next(&mut client, "pong").await;
}

#[tokio::test]
async fn direct_guide_then_mute_keeps_the_reference_and_its_review_not_permission() {
    for (follow, refers) in [
        ("现在请帮我点刚才那个按钮", true),
        ("新任务，打开日历", false),
    ] {
        let (mut client, api) = direct_session(0).await;
        let goal = "请告诉我提交申请按钮在哪里，不要点击";
        frame(&mut client, 1).await;
        send(&mut client, typed(goal)).await;
        direct_reply(&api, r#"{"text":"在左下角。"}"#, 0).await;
        next(&mut client, "assistant_text").await;
        next(&mut client, "turn_done").await;
        send(&mut client, typed("请把屏幕上的标注清掉。")).await;
        assert_eq!(
            next(&mut client, "annotation").await["annotation"]["kind"],
            "clear"
        );
        next(&mut client, "turn_done").await;
        send(
            &mut client,
            json!({"type":"stop","reason":STOP_MUTED,"ts_us":1}),
        )
        .await;
        assert_eq!(next(&mut client, "cancel").await["reason"], STOP_MUTED);
        send(&mut client, typed(follow)).await;
        frame(&mut client, 2).await;
        let proposal = json!({"intent":"navigate","action":click(56)});
        let prompt = direct_reply(&api, &proposal.to_string(), 0).await;
        assert_eq!(prompt["goal"], follow.trim_start_matches("新任务，"));
        if refers {
            assert_eq!(prompt["previous_turn_for_reference_only"]["request"], goal);
            let review = next(&mut client, "confirm_action").await;
            assert_eq!(review["action"], proposal["action"]);
            assert_eq!(review["reason"], "may submit a form");
        } else {
            assert!(prompt["previous_turn_for_reference_only"].is_null());
            assert_eq!(next(&mut client, "action").await["frame_seq"], 2);
        }
    }
}

fn chunk(seq: u32, level: i16) -> AudioChunk {
    AudioChunk {
        seq,
        ts_us: u64::from(seq) * 20_000,
        sample_rate: 16_000,
        channels: 1,
        samples: vec![level; 320],
    }
}

async fn mic(client: &mut Socket, seq: std::ops::Range<u32>, level: i16) {
    for n in seq {
        let packet = MediaPacket::AudioIn(chunk(n, level));
        client
            .send(Message::Binary(packet.encode().into()))
            .await
            .unwrap();
    }
}

async fn stop(client: &mut Socket, model: &mut Socket, reason: Option<&str>, open: bool, id: u64) {
    send(client, json!({"type":"stop","reason":reason,"ts_us":0})).await;
    if open {
        assert_eq!(next(client, "vad").await["speaking"], false);
    }
    let why = reason.unwrap_or("user_stop");
    assert_eq!(
        next(client, "cancel").await,
        json!({"type":"cancel","reason":why,"action_ids":[]})
    );
    let interrupt = next(model, "interrupt").await;
    assert_eq!(interrupt["reason"], why);
    assert_eq!(interrupt["interrupt_id"], id);
}

async fn transcript(model: &mut Socket, text: &str, done: bool) {
    send(
        model,
        json!({"type":"user_transcript","text":text,"is_final":done}),
    )
    .await;
}

#[tokio::test]
async fn mute_aborts_without_committing_and_reopening_accepts_quiet_speech() {
    let (mut client, mut model) = session(0).await;
    // About -38 dBFS, above the normal threshold but below the echo guard.
    mic(&mut client, 0..3, 400).await;
    assert_eq!(next(&mut client, "vad").await["speaking"], true);
    next(&mut model, "speech_start").await;
    transcript(&mut model, "make captions red", false).await;
    assert_eq!(
        next(&mut client, "user_transcript").await["is_final"],
        false
    );
    stop(&mut client, &mut model, Some(STOP_MUTED), true, 1).await;

    // Late output cannot change caption settings, speak, or reopen a busy turn.
    transcript(&mut model, "old preview", false).await;
    transcript(&mut model, "make captions red", true).await;
    send(
        &mut model,
        json!({"type":"text","text":"old reply","is_final":true}),
    )
    .await;
    let audio = MediaPacket::AudioOut(chunk(0, 8000));
    model
        .send(Message::Binary(audio.encode().into()))
        .await
        .unwrap();
    send(&mut model, json!({"type":"turn_done","after_interrupt":0})).await;
    send(&mut model, json!({"type":"turn_done"})).await;
    send(&mut model, json!({"type":"token_usage","tokens":3})).await;
    assert_eq!(next(&mut client, "token_usage").await["tokens"], 3);

    // No intervening silence. A new preview, then one natural SpeechEnd.
    mic(&mut client, 3..6, 400).await;
    assert_eq!(next(&mut client, "vad").await["speaking"], true);
    next(&mut model, "speech_start").await;
    transcript(&mut model, "old final", true).await;
    transcript(&mut model, "new", false).await;
    assert_eq!(next(&mut client, "user_transcript").await["text"], "new");
    mic(&mut client, 6..8, 0).await;
    assert_eq!(next(&mut client, "vad").await["speaking"], false);
    next(&mut model, "speech_end").await;
    for packet in [
        audio,
        MediaPacket::TaggedAudioOut {
            audio_epoch: 0,
            chunk: chunk(1, 8000),
        },
        MediaPacket::TaggedAudioOut {
            audio_epoch: 3,
            chunk: chunk(2, 8000),
        },
    ] {
        model
            .send(Message::Binary(packet.encode().into()))
            .await
            .unwrap();
    }
    transcript(&mut model, "new request", true).await;
    assert_eq!(
        next(&mut client, "user_transcript").await["text"],
        "new request"
    );
    send(
        &mut model,
        json!({"type":"text","text":"answer","is_final":true}),
    )
    .await;
    assert_eq!(next(&mut client, "assistant_text").await["text"], "answer");
    send(&mut model, json!({"type":"turn_done","after_interrupt":1})).await;
    next(&mut client, "turn_done").await;
}

#[tokio::test]
async fn stop_discards_the_remainder_and_mute_can_end_that_discard_early() {
    let (mut client, mut model) = session(0).await;
    mic(&mut client, 0..3, 8000).await;
    next(&mut client, "vad").await;
    next(&mut model, "speech_start").await;
    stop(&mut client, &mut model, None, true, 1).await;
    mic(&mut client, 3..7, 8000).await;
    mic(&mut client, 7..9, 0).await;
    mic(&mut client, 9..12, 400).await;
    assert_eq!(next(&mut client, "vad").await["speaking"], true);
    next(&mut model, "speech_start").await;
    stop(&mut client, &mut model, Some("physical_takeover"), true, 2).await;
    mic(&mut client, 12..15, 8000).await;
    stop(&mut client, &mut model, Some(STOP_MUTED), false, 3).await;
    mic(&mut client, 15..18, 400).await;
    assert_eq!(next(&mut client, "vad").await["speaking"], true);
    next(&mut model, "speech_start").await;
}

#[tokio::test]
async fn barge_in_keeps_new_previews_but_rejects_the_previous_reply() {
    let (mut client, mut model) = session(0).await;
    send(
        &mut client,
        json!({"type":"user_text","text":"first","ts_us":0}),
    )
    .await;
    next(&mut model, "user_text").await;
    mic(&mut client, 0..3, 400).await;
    assert_eq!(next(&mut client, "vad").await["speaking"], true);
    assert_eq!(next(&mut client, "cancel").await["reason"], "barge_in");
    next(&mut model, "interrupt").await;
    next(&mut model, "speech_start").await;

    send(
        &mut model,
        json!({"type":"text","text":"old","is_final":false}),
    )
    .await;
    transcript(&mut model, "make captions red", true).await;
    transcript(&mut model, "second", false).await;
    assert_eq!(next(&mut client, "user_transcript").await["text"], "second");
    mic(&mut client, 3..5, 0).await;
    assert_eq!(next(&mut client, "vad").await["speaking"], false);
    next(&mut model, "speech_end").await;
    transcript(&mut model, "second request", true).await;
    assert_eq!(
        next(&mut client, "user_transcript").await["text"],
        "second request"
    );
    send(&mut model, json!({"type":"turn_done","after_interrupt":1})).await;
    next(&mut client, "turn_done").await;
}

#[tokio::test]
async fn idle_stops_each_acknowledge_and_reset_unfinished_vad_onset() {
    let (mut client, mut model) = session(0).await;
    stop(&mut client, &mut model, None, false, 1).await;
    stop(&mut client, &mut model, Some(STOP_MUTED), false, 2).await;
    mic(&mut client, 0..2, 8000).await;
    stop(&mut client, &mut model, None, false, 3).await;
    // A diagnostic remains visible but must not cause a phantom barge-in.
    send(&mut model, json!({"type":"error","message":"diagnostic"})).await;
    next(&mut client, "error").await;
    mic(&mut client, 2..3, 8000).await;
    send(&mut client, json!({"type":"ping","ts_us":42})).await;
    next(&mut client, "pong").await;
    mic(&mut client, 3..5, 8000).await;
    next(&mut client, "vad").await;
    next(&mut model, "speech_start").await;
}

#[tokio::test]
async fn previews_do_not_create_a_resumable_turn_or_consume_the_budget_reply() {
    let (mut client, mut model) = session(10).await;
    mic(&mut client, 0..3, 8000).await;
    next(&mut client, "vad").await;
    next(&mut model, "speech_start").await;
    for text in ["make", "make captions red"] {
        transcript(&mut model, text, false).await;
        assert_eq!(next(&mut client, "user_transcript").await["text"], text);
    }
    send(&mut model, json!({"type":"token_usage","tokens":10})).await;
    next(&mut client, "token_usage").await;
    assert_eq!(next(&mut client, "cancel").await["reason"], "budget");
    assert_eq!(next(&mut client, "usage").await["paused"], true);
    next(&mut model, "interrupt").await;
    send(
        &mut model,
        json!({"type":"text","text":"not a reply","is_final":true}),
    )
    .await;
    send(&mut model, json!({"type":"token_usage","tokens":1})).await;
    next(&mut client, "token_usage").await;
    send(&mut client, json!({"type":"continue_budget"})).await;
    next(&mut client, "token_usage").await;
    assert_eq!(next(&mut client, "usage").await["paused"], false);
    send(
        &mut client,
        json!({"type":"user_text","text":"new","ts_us":1}),
    )
    .await;
    assert_eq!(next(&mut model, "user_text").await["text"], "new");
}

#[tokio::test]
async fn even_a_paused_stop_acknowledges_and_closes_the_last_reply() {
    let (mut client, mut model) = session(10).await;
    send(
        &mut client,
        json!({"type":"user_text","text":"hello","ts_us":0}),
    )
    .await;
    next(&mut model, "user_text").await;
    send(&mut model, json!({"type":"token_usage","tokens":10})).await;
    next(&mut client, "token_usage").await;
    assert_eq!(next(&mut client, "cancel").await["reason"], "budget");
    assert_eq!(next(&mut client, "usage").await["paused"], true);
    next(&mut model, "interrupt").await;
    stop(&mut client, &mut model, None, false, 2).await;
    send(
        &mut model,
        json!({"type":"text","text":"old answer","is_final":true}),
    )
    .await;
    send(&mut model, json!({"type":"turn_done","after_interrupt":0})).await;
    send(&mut model, json!({"type":"token_usage","tokens":1})).await;
    assert_eq!(next(&mut client, "token_usage").await["tokens"], 11);
    send(&mut client, json!({"type":"continue_budget"})).await;
    next(&mut client, "token_usage").await;
    assert_eq!(next(&mut client, "usage").await["paused"], false);
    // No resume_budget may reach the model before this next interrupt.
    stop(&mut client, &mut model, None, false, 3).await;
}
