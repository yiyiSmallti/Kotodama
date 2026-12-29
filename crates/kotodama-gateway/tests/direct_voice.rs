//! Exercise the binary's direct speech and vision path with synthetic media only.

use std::io::{BufRead, BufReader};
use std::net::SocketAddr;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::time::Duration;

use base64::{engine::general_purpose::STANDARD, Engine};
use futures_util::{SinkExt, StreamExt};
use kotodama_media::{encode_jpeg, RawFrame};
use kotodama_proto::{
    Action, ActionResult, ActionStatus, AudioChunk, AudioFormat, ClientMsg, GatewayMsg,
    MediaPacket, MouseButton, Point, Size, StreamConfig, StreamGeometry, VideoFrame,
    PROTOCOL_VERSION,
};
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::timeout;
use tokio_tungstenite::{connect_async, tungstenite::Message, MaybeTlsStream, WebSocketStream};

const WAIT: Duration = Duration::from_secs(10);
const SIZE: Size = Size::new(64, 48);
const SUBMISSION: &str = "提交申请";
type Ws = WebSocketStream<MaybeTlsStream<TcpStream>>;

struct Gateway {
    child: Child,
    lines: mpsc::Receiver<String>,
}

impl Gateway {
    fn event(&self) -> Value {
        serde_json::from_str(&self.lines.recv_timeout(WAIT).unwrap()).unwrap()
    }

    async fn finish(mut self, mut ws: Ws) {
        ws.close(None).await.unwrap();
        drop(self.child.stdin.take());
        let mut event = self.event();
        while matches!(
            event["type"].as_str(),
            Some("session_started" | "model_failed" | "session_ended")
        ) {
            event = self.event();
        }
        assert_eq!(event, json!({"type": "ended"}));
        assert_eq!(
            self.lines.recv_timeout(WAIT),
            Err(mpsc::RecvTimeoutError::Disconnected)
        );
        assert!(self.child.wait().unwrap().success());
    }
}

impl Drop for Gateway {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

async fn start(transcribe: bool) -> (Gateway, TcpListener, Ws) {
    start_with_budget(transcribe, 0).await
}

async fn start_with_budget(transcribe: bool, tokens: u64) -> (Gateway, TcpListener, Ws) {
    start_with_model(transcribe, tokens, "synthetic-vision").await
}

async fn start_with_model(
    transcribe: bool,
    tokens: u64,
    model: &str,
) -> (Gateway, TcpListener, Ws) {
    start_with_client(transcribe, tokens, model, false).await
}

async fn start_with_client(
    transcribe: bool,
    tokens: u64,
    model: &str,
    strict_frame: bool,
) -> (Gateway, TcpListener, Ws) {
    let api = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let config = tempfile::NamedTempFile::new().unwrap();
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_kotodama-gateway"));
    // No inherited credentials, proxy settings or per-user transcription opt-in.
    cmd.env_clear().env("RUST_LOG", "error");
    if tokens > 0 {
        cmd.arg("--budget-tokens").arg(tokens.to_string());
    }
    if transcribe {
        cmd.env("KOTODAMA_TRANSCRIPTION_MODEL", "synthetic-asr");
    } else {
        // macOS auto mode now uses on-device dictation. Test the disabled
        // mode explicitly, including when an API model is inherited.
        cmd.args(["--speech-language", "off"])
            .env("KOTODAMA_TRANSCRIPTION_MODEL", "must-not-upload");
    }
    let mut child = cmd
        .args([
            "--json",
            "--quit-on-eof",
            "--listen",
            "127.0.0.1:0",
            "--model",
            "direct",
            "--api-model",
            model,
            "--api-base",
            &format!("http://{}/v1", api.local_addr().unwrap()),
            "--vad-end-ms",
            "40",
            "--config",
        ])
        .arg(config.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let stdout = child.stdout.take().unwrap();
    let (tx, lines) = mpsc::channel();
    let gateway = Gateway { child, lines };
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            let _ = tx.send(line);
        }
    });
    assert_eq!(gateway.event()["type"], "hello");
    let listening = gateway.event();
    assert_eq!(listening["type"], "listening", "{listening}");
    let addr: SocketAddr = listening["addr"].as_str().unwrap().parse().unwrap();
    assert!(addr.ip().is_loopback());
    let (mut ws, _) = timeout(WAIT, connect_async(format!("ws://{addr}")))
        .await
        .unwrap()
        .unwrap();
    send(
        &mut ws,
        ClientMsg::Hello {
            app_lookup: false,
            audio_routes: false,
            voice_replies: false,
            strict_frame,
            protocol: PROTOCOL_VERSION,
            stream: StreamConfig {
                geometry: StreamGeometry::new(SIZE, SIZE),
                max_fps: 8.0,
                idle_fps: 1.0,
                audio: Some(AudioFormat::default()),
                platform: if strict_frame { "macos" } else { "synthetic" }.into(),
            },
            instructions: None,
        },
    )
    .await;
    assert!(
        matches!(next(&mut ws).await, GatewayMsg::Welcome { strict_frame: accepted, .. }
        if accepted == strict_frame)
    );
    (gateway, api, ws)
}

async fn send(ws: &mut Ws, msg: ClientMsg) {
    ws.send(Message::Text(serde_json::to_string(&msg).unwrap().into()))
        .await
        .unwrap();
}

async fn next(ws: &mut Ws) -> GatewayMsg {
    next_event(ws, false).await
}

async fn next_event(ws: &mut Ws, include_running_usage: bool) -> GatewayMsg {
    timeout(WAIT, async {
        loop {
            let msg = ws.next().await.unwrap().unwrap();
            let event = serde_json::from_str(msg.to_text().unwrap()).unwrap();
            match event {
                GatewayMsg::BudgetNotice { .. } => continue,
                GatewayMsg::Usage { paused: false, .. } if !include_running_usage => continue,
                _ => return event,
            }
        }
    })
    .await
    .expect("missing gateway event")
}

// Keep the response socket so the test can order barge-in and late replies
// explicitly, without sleeps or a separate provider task.
async fn post(api: &TcpListener, path: &str) -> (TcpStream, String, Vec<u8>) {
    timeout(WAIT, async {
        let (stream, _) = api.accept().await.unwrap();
        let mut reader = tokio::io::BufReader::new(stream);
        let mut headers = String::new();
        while !headers.ends_with("\r\n\r\n") {
            assert_ne!(reader.read_line(&mut headers).await.unwrap(), 0);
        }
        assert_eq!(
            headers.lines().next().unwrap(),
            format!("POST /v1/{path} HTTP/1.1")
        );
        let header = |name: &str| {
            headers
                .lines()
                .filter_map(|line| line.split_once(':'))
                .find(|(key, _)| key.eq_ignore_ascii_case(name))
                .map(|(_, value)| value.trim())
        };
        assert!(header("authorization").is_none());
        let len = header("content-length").unwrap().parse::<usize>().unwrap();
        assert!(len < 1024 * 1024);
        let mut body = vec![0; len];
        reader.read_exact(&mut body).await.unwrap();
        (
            reader.into_inner(),
            header("content-type").unwrap().to_owned(),
            body,
        )
    })
    .await
    .unwrap_or_else(|_| panic!("missing POST /v1/{path}"))
}

async fn reply(stream: TcpStream, body: Value) {
    reply_with_status(stream, "200 OK", body).await;
}

async fn reply_with_status(mut stream: TcpStream, status: &str, body: Value) {
    let body = body.to_string();
    let response = format!(
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(response.as_bytes()).await.unwrap();
}

async fn speak(ws: &mut Ws, first_seq: u32, amplitude: i16) -> Vec<u8> {
    // Five 20 ms tone packets, including the VAD lead-in, then 40 ms silence.
    let mut pcm = Vec::new();
    for i in 0..7 {
        let seq = first_seq + i;
        // Distinguish the voiced packets so reordering changes the expected WAV.
        let amp = if i < 5 { amplitude + i as i16 } else { 0 };
        let samples: Vec<i16> = (0..320)
            .map(|n| if n % 32 < 16 { amp } else { -amp })
            .collect();
        pcm.extend(samples.iter().flat_map(|s| s.to_le_bytes()));
        let packet = MediaPacket::AudioIn(AudioChunk {
            seq,
            ts_us: u64::from(seq) * 20_000,
            sample_rate: 16_000,
            channels: 1,
            samples,
        });
        ws.send(Message::Binary(packet.encode().into()))
            .await
            .unwrap();
    }
    assert!(matches!(
        next(ws).await,
        GatewayMsg::Vad { speaking: true, .. }
    ));
    pcm
}

async fn recording(ws: &mut Ws, api: &TcpListener, pcm: &[u8]) -> TcpStream {
    assert!(matches!(
        next(ws).await,
        GatewayMsg::Vad {
            speaking: false,
            ..
        }
    ));
    let (stream, content_type, body) = post(api, "audio/transcriptions").await;
    let boundary = content_type
        .strip_prefix("multipart/form-data; boundary=")
        .unwrap();
    let start = body
        .windows(4)
        .position(|w| w == b"RIFF")
        .expect("missing WAV");
    let parts = std::str::from_utf8(&body[..start]).unwrap();
    assert!(parts.starts_with(&format!("--{boundary}\r\n")));
    assert!(parts.contains(&format!(
        "name=\"model\"\r\n\r\nsynthetic-asr\r\n--{boundary}\r\n"
    )));
    assert!(parts.contains("name=\"file\"; filename="));
    assert!(parts.ends_with("Content-Type: audio/wav\r\n\r\n"));
    let wav = body[start..]
        .strip_suffix(format!("\r\n--{boundary}--\r\n").as_bytes())
        .unwrap();
    assert_eq!(&wav[4..8], &(pcm.len() as u32 + 36).to_le_bytes());
    assert_eq!(&wav[8..24], b"WAVEfmt \x10\0\0\0\x01\0\x01\0");
    assert_eq!(&wav[24..28], &16_000u32.to_le_bytes());
    assert_eq!(&wav[28..32], &32_000u32.to_le_bytes());
    assert_eq!(&wav[32..40], b"\x02\0\x10\0data");
    assert_eq!(&wav[40..44], &(pcm.len() as u32).to_le_bytes());
    assert!(
        &wav[44..] == pcm,
        "PCM was truncated, reordered or mixed across turns"
    );
    stream
}

async fn screen(ws: &mut Ws, ts_us: u64) -> String {
    screen_at(ws, 1, ts_us, [20, 60, 180]).await
}

async fn screen_at(ws: &mut Ws, seq: u32, ts_us: u64, color: [u8; 3]) -> String {
    let frame = RawFrame::solid(SIZE.width, SIZE.height, color);
    let jpeg = encode_jpeg(&frame.to_rgb_scaled(SIZE), 85);
    let url = format!("data:image/jpeg;base64,{}", STANDARD.encode(&jpeg));
    let packet = MediaPacket::Video(VideoFrame {
        seq,
        ts_us,
        width: SIZE.width as u16,
        height: SIZE.height as u16,
        jpeg,
    });
    ws.send(Message::Binary(packet.encode().into()))
        .await
        .unwrap();
    url
}

async fn vision_request(api: &TcpListener, goal: &str, url: &str) -> (TcpStream, Value) {
    let (stream, content_type, body) = post(api, "chat/completions").await;
    assert_eq!(content_type, "application/json");
    let req: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(req["model"], "synthetic-vision");
    assert_eq!(req["response_format"], json!({"type":"json_object"}));
    let user = &req["messages"][1];
    assert_eq!(user["role"], "user");
    let content = &user["content"];
    let prompt: Value = serde_json::from_str(content[0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(prompt["goal"], goal);
    assert_eq!(content[1]["image_url"]["url"], url);
    (stream, prompt)
}

async fn vision(ws: &mut Ws, api: &TcpListener, goal: &str, url: &str) {
    let (stream, _) = vision_request(api, goal, url).await;
    let answer = "画面是蓝色的。";
    reply(
        stream,
        json!({"choices":[{"message":{"content":json!({"text":answer}).to_string()}}]}),
    )
    .await;
    assert_eq!(
        next(ws).await,
        GatewayMsg::AssistantText {
            text: answer.into(),
            is_final: true
        }
    );
    assert_eq!(next(ws).await, GatewayMsg::TurnDone);
}

async fn transcribe(ws: &mut Ws, stream: TcpStream, goal: &str) {
    reply(stream, json!({"text":goal})).await;
    assert_eq!(
        next(ws).await,
        GatewayMsg::UserTranscript {
            text: goal.into(),
            is_final: true
        }
    );
}

#[tokio::test]
async fn sketch_without_a_frame_only_reports_success_when_the_drawing_is_shown() {
    use kotodama_proto::AnnotationKind;

    let (gateway, api, mut ws) = start_with_model(false, 3, "glm-5.3-flash").await;
    let usage = |tokens| GatewayMsg::TokenUsage {
        tokens,
        budget_tokens: 3,
    };
    let typed = |text: &str| ClientMsg::UserText {
        text: text.into(),
        ts_us: 0,
        receipt: None,
    };
    let request = async |ws: &mut Ws, goal: &str| {
        send(ws, typed(goal)).await;
        let (stream, mime, body) = post(&api, "chat/completions").await;
        assert_eq!(mime, "application/json");
        let req: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(req["model"], "glm-5.3-flash");
        let messages = req["messages"].as_array().unwrap();
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0]["role"], "system");
        assert!(messages[0]["content"].as_str().unwrap().contains("paths"));
        assert_eq!(messages[1], json!({"role":"user","content":goal}));
        stream
    };
    let draw = async |ws: &mut Ws, stream: TcpStream, total| {
        let drawing = json!({"paths": ["E50 64 20 16", "M40 50 Q20 5 35 10 Q42 14 43 50 Z"]});
        reply(
            stream,
            json!({
                "choices": [{"message": {"content": drawing.to_string()}}],
                "usage": {"total_tokens": 1}
            }),
        )
        .await;
        assert_eq!(next(ws).await, usage(total));
    };
    let mark = async |ws: &mut Ws, kind: AnnotationKind| {
        let event = next(ws).await;
        assert!(
            matches!(&event, GatewayMsg::Annotation { annotation }
            if annotation.kind == kind),
            "expected {kind:?}, got {event:?}"
        );
    };
    assert_eq!(next(&mut ws).await, usage(0));

    // Wait for the local clear before releasing the in-flight response.
    let late = request(&mut ws, "画一只兔子").await;
    send(&mut ws, typed("请清除标注。")).await;
    mark(&mut ws, AnnotationKind::Clear).await;
    draw(&mut ws, late, 1).await;
    assert_eq!(next(&mut ws).await, GatewayMsg::TurnDone);

    // A new turn may draw exactly once, without a desktop action.
    let current = request(&mut ws, "直接在屏幕上画一只兔子。").await;
    draw(&mut ws, current, 2).await;
    mark(&mut ws, AnnotationKind::Circle).await;
    mark(&mut ws, AnnotationKind::Draw).await;
    assert!(
        matches!(next(&mut ws).await, GatewayMsg::AssistantText { text, is_final: true }
        if text.contains("画好了"))
    );
    assert_eq!(next(&mut ws).await, GatewayMsg::TurnDone);

    // The last charge suppresses both the drawing and its success caption.
    let over_budget = request(&mut ws, "画一只兔子").await;
    draw(&mut ws, over_budget, 3).await;
    assert!(matches!(next(&mut ws).await, GatewayMsg::Cancel { reason, .. } if reason == "budget"));
    assert!(matches!(
        next(&mut ws).await,
        GatewayMsg::Usage {
            paused: true,
            actions: 0,
            ..
        }
    ));
    assert_eq!(next(&mut ws).await, GatewayMsg::TurnDone);
    gateway.finish(ws).await;
}

#[tokio::test]
async fn spoken_request_uses_the_current_screen_after_transcription() {
    let (gateway, api, mut ws) = start(true).await;
    let url = screen(&mut ws, 0).await;
    let pcm = speak(&mut ws, 0, 8000).await;
    let stream = recording(&mut ws, &api, &pcm).await;
    let goal = "画面是什么颜色？";
    transcribe(&mut ws, stream, goal).await;
    vision(&mut ws, &api, goal, &url).await;
    gateway.finish(ws).await;
}

#[tokio::test]
async fn ending_a_session_does_not_wait_for_discarded_http_work() {
    let (gateway, api, mut ws) = start(false).await;
    let url = screen(&mut ws, 1).await;
    let goal = "Check the title";
    send(
        &mut ws,
        ClientMsg::UserText {
            text: goal.into(),
            ts_us: 2,
            receipt: None,
        },
    )
    .await;
    let (mut held, _) = vision_request(&api, goal, &url).await;
    // Do not reply. Closing the app session must still drain the event
    // pipe, reap its gateway and close the upstream connection.
    let began = std::time::Instant::now();
    gateway.finish(ws).await;
    assert!(began.elapsed() < Duration::from_secs(5));
    assert_eq!(
        timeout(WAIT, held.read(&mut [0; 1]))
            .await
            .unwrap()
            .unwrap(),
        0
    );
}

// Keep the proposed click identical across retries, new tasks and budget
// resumes. Only the user's request can contribute the submission risk.
async fn propose_navigation(vision: TcpStream) -> Action {
    let click = Action::Click {
        at: Some(Point::new(10, 12)),
        button: MouseButton::Left,
        count: 1,
        modifiers: vec![],
    };
    let step = json!({"intent":"navigate","action":click});
    reply(
        vision,
        json!({"choices":[{"message":{"content":step.to_string()}}]}),
    )
    .await;
    click
}

async fn require_submission_review(ws: &mut Ws, click: Action) {
    // Inspect the very next event. Never skip a dispatched click while
    // waiting for a confirmation. Declining must end the turn without input.
    let event = next(ws).await;
    let GatewayMsg::ConfirmAction {
        action_id,
        action,
        reason,
    } = event
    else {
        panic!("expected review of the submission before dispatch, got {event:?}");
    };
    assert_eq!(action, click);
    assert!(reason.contains("submit"), "{reason}");
    send(
        ws,
        ClientMsg::ConfirmReply {
            action_id,
            approved: false,
        },
    )
    .await;
    assert_eq!(next(ws).await, GatewayMsg::TurnDone);
}

async fn failed_submission_then(spoken: &str, goal: &str) -> (Gateway, Ws, Action) {
    let (gateway, api, mut ws) = start(true).await;
    let first = screen(&mut ws, 0).await;
    let pcm = speak(&mut ws, 0, 8000).await;
    let asr = recording(&mut ws, &api, &pcm).await;
    transcribe(&mut ws, asr, SUBMISSION).await;
    let (vision, _) = vision_request(&api, SUBMISSION, &first).await;
    // A valid HTTP response containing a malformed model decision.
    reply(
        vision,
        json!({"choices":[{"message":{"content":"{\"action\":"}}]}),
    )
    .await;
    let error = next(&mut ws).await;
    assert!(
        matches!(&error, GatewayMsg::Error { message, .. } if message.contains("继续")),
        "{error:?}"
    );
    assert_eq!(next(&mut ws).await, GatewayMsg::TurnDone);

    let pcm = speak(&mut ws, 7, 12000).await;
    let asr = recording(&mut ws, &api, &pcm).await;
    transcribe(&mut ws, asr, spoken).await;
    let fresh = screen_at(&mut ws, 2, 300_000, [190, 70, 10]).await;
    let (vision, prompt) = vision_request(&api, goal, &fresh).await;
    if goal != SUBMISSION {
        assert!(!prompt.to_string().contains(SUBMISSION), "{prompt}");
    }
    (gateway, ws, propose_navigation(vision).await)
}

#[tokio::test]
async fn spoken_retry_preserves_the_goal_and_submission_review() {
    let (gateway, mut ws, click) = failed_submission_then("继续执行", SUBMISSION).await;
    require_submission_review(&mut ws, click).await;
    gateway.finish(ws).await;
}

#[tokio::test]
async fn pause_and_display_controls_do_not_infer_or_lose_the_submission_review() {
    let (gateway, api, mut ws) = start(true).await;
    let first = screen(&mut ws, 0).await;
    let pcm = speak(&mut ws, 0, 8000).await;
    let asr = recording(&mut ws, &api, &pcm).await;
    transcribe(&mut ws, asr, SUBMISSION).await;
    let (stale, _) = vision_request(&api, SUBMISSION, &first).await;

    let pcm = speak(&mut ws, 7, 12000).await;
    assert!(
        matches!(next(&mut ws).await, GatewayMsg::Cancel { reason, .. } if reason == "barge_in")
    );
    let asr = recording(&mut ws, &api, &pcm).await;
    transcribe(&mut ws, asr, "暂停一下。").await;
    assert!(
        matches!(next(&mut ws).await, GatewayMsg::Error { message, .. }
        if kotodama_proto::direct_pause_summary(&message).is_some())
    );
    assert_eq!(next(&mut ws).await, GatewayMsg::TurnDone);
    // A stale answer arriving while paused must have no effect.
    propose_navigation(stale).await;
    for (seq, cmd) in [(14, "请清除标注。"), (21, "把字幕改成白字蓝底。")] {
        screen_at(&mut ws, seq, 20_000 * u64::from(seq), [9, 8, 7]).await;
        let pcm = speak(&mut ws, seq, 9000).await;
        let asr = recording(&mut ws, &api, &pcm).await;
        transcribe(&mut ws, asr, cmd).await;
        if seq == 14 {
            assert!(
                matches!(next(&mut ws).await, GatewayMsg::Annotation { annotation }
                if annotation.kind == kotodama_proto::AnnotationKind::Clear)
            );
        } else {
            assert!(matches!(
                next(&mut ws).await,
                GatewayMsg::CaptionStyle { .. }
            ));
            assert!(matches!(
                next(&mut ws).await,
                GatewayMsg::AssistantText { is_final: true, .. }
            ));
        }
        assert!(
            matches!(next(&mut ws).await, GatewayMsg::Error { message, .. }
            if kotodama_proto::direct_pause_summary(&message).is_some())
        );
        assert_eq!(next(&mut ws).await, GatewayMsg::TurnDone);
    }
    let pcm = speak(&mut ws, 28, 9000).await;
    let asr = recording(&mut ws, &api, &pcm).await;
    transcribe(&mut ws, asr, "继续执行").await;
    let fresh = screen_at(&mut ws, 35, 700_000, [14, 27, 90]).await;
    let (vision, prompt) = vision_request(&api, SUBMISSION, &fresh).await;
    assert!(!prompt.to_string().contains("标注。"));
    require_submission_review(&mut ws, propose_navigation(vision).await).await;
    gateway.finish(ws).await;
}

#[tokio::test]
async fn unrelated_spoken_task_does_not_inherit_a_failed_submission() {
    let (gateway, mut ws, click) = failed_submission_then("打开首页", "打开首页").await;
    let event = next(&mut ws).await;
    let GatewayMsg::Action {
        strict_frame: false,
        action_id,
        action,
        frame_seq: Some(2),
        crop: None,
    } = event
    else {
        panic!("expected an ordinary click on the new screen, got {event:?}");
    };
    assert_eq!(action, click);
    send(
        &mut ws,
        ClientMsg::ActionResult(ActionResult {
            action_id,
            status: ActionStatus::Cancelled,
            error: None,
            ts_us: 320_000,
            after_frame_seq: None,
        }),
    )
    .await;
    assert_eq!(next(&mut ws).await, GatewayMsg::TurnDone);
    gateway.finish(ws).await;
}

#[tokio::test]
async fn unknown_model_negotiates_fresh_frames_and_replans_a_bad_reply_once() {
    let (gateway, api, mut ws) = start_with_client(false, 20, "synthetic-vision", true).await;
    let usage = |tokens| GatewayMsg::TokenUsage {
        tokens,
        budget_tokens: 20,
    };
    assert_eq!(next(&mut ws).await, usage(0));
    let goal = "打开视频网站看看直播";
    send(
        &mut ws,
        ClientMsg::UserText {
            text: goal.into(),
            ts_us: 0,
            receipt: None,
        },
    )
    .await;
    let first = screen(&mut ws, 10_000).await;
    let (stream, _) = vision_request(&api, goal, &first).await;
    reply(
        stream,
        json!({
            "choices":[{"message":{"content":"An unavailable tool was requested."}}],
            "usage":{"total_tokens":4}
        }),
    )
    .await;
    assert_eq!(next(&mut ws).await, usage(4));

    // A completed response is charged. Never retry the original screenshot.
    send(&mut ws, ClientMsg::Ping { ts_us: 11_000 }).await;
    assert_eq!(next(&mut ws).await, GatewayMsg::Pong { ts_us: 11_000 });
    let fresh = screen_at(&mut ws, 2, 20_000, [255, 200, 10]).await;
    let (stream, task) = vision_request(&api, goal, &fresh).await;
    assert!(!task.to_string().contains("unavailable tool"));
    let click = propose_navigation(stream).await;
    let GatewayMsg::Action {
        action_id,
        action,
        frame_seq: Some(2),
        strict_frame: true,
        ..
    } = next(&mut ws).await
    else {
        panic!("expected only the replacement click with a fresh frame check")
    };
    assert_eq!(action, click);
    send(
        &mut ws,
        ClientMsg::ActionResult(ActionResult {
            action_id,
            status: ActionStatus::Cancelled,
            error: None,
            ts_us: 30_000,
            after_frame_seq: None,
        }),
    )
    .await;
    assert_eq!(next(&mut ws).await, GatewayMsg::TurnDone);
    gateway.finish(ws).await;
}

#[tokio::test]
async fn billed_format_rejection_cannot_resend_an_image_across_a_budget_pause() {
    for (limit, model) in [
        (2, "glm-5.3-flash"),
        (9, "glm-5.3-flash"),
        (2, "unknown"),
        (9, "unknown"),
    ] {
        let (gateway, api, mut ws) = start_with_model(false, limit, model).await;
        let usage = |tokens| GatewayMsg::TokenUsage {
            tokens,
            budget_tokens: limit,
        };
        assert_eq!(next(&mut ws).await, usage(0));
        send(
            &mut ws,
            ClientMsg::UserText {
                text: "What color is on screen?".into(),
                ts_us: 0,
                receipt: None,
            },
        )
        .await;
        let url = screen(&mut ws, 10_000).await;
        let (stream, _, body) = post(&api, "chat/completions").await;
        let request: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(request["response_format"]["type"], "json_object");
        assert_eq!(
            request["messages"][1]["content"][1]["image_url"]["url"],
            url
        );
        reply_with_status(
            stream,
            "422 Unprocessable Entity",
            json!({
                "error":{"param":"response_format","code":"unsupported_parameter"},
                "usage":{"total_tokens":2}
            }),
        )
        .await;
        assert_eq!(next(&mut ws).await, usage(2));
        if limit == 2 {
            let paused = async {
                assert!(
                    matches!(next(&mut ws).await, GatewayMsg::Cancel { reason, .. } if reason == "budget")
                );
                assert!(matches!(
                    next(&mut ws).await,
                    GatewayMsg::Usage {
                        paused: true,
                        actions: 0,
                        ..
                    }
                ));
                send(&mut ws, ClientMsg::ContinueBudget).await;
                assert_eq!(
                    next_event(&mut ws, true).await,
                    GatewayMsg::TokenUsage {
                        tokens: 2,
                        budget_tokens: 4
                    }
                );
                assert!(matches!(
                    next_event(&mut ws, true).await,
                    GatewayMsg::Usage { paused: false, .. }
                ));
                send(&mut ws, ClientMsg::Ping { ts_us: 12_000 }).await;
                assert_eq!(next(&mut ws).await, GatewayMsg::Pong { ts_us: 12_000 });
            };
            tokio::select! {
                biased;
                _ = api.accept() => panic!("resent before budget clearance or a fresh frame"),
                () = paused => {}
            }
            let fresh = screen_at(&mut ws, 3, 20_000, [255, 200, 10]).await;
            let (stream, _, body) = post(&api, "chat/completions").await;
            let request: Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(
                request["messages"][1]["content"][1]["image_url"]["url"],
                fresh
            );
            reply(
                stream,
                json!({"choices":[{"message":{"content":"{\"text\":\"Yellow\"}"}}]}),
            )
            .await;
        } else {
            let (stream, _, body) = post(&api, "chat/completions").await;
            let fallback: Value = serde_json::from_slice(&body).unwrap();
            assert!(fallback.get("response_format").is_none());
            assert_eq!(fallback["messages"], request["messages"]);
            reply(
                stream,
                json!({
                    "choices":[{"message":{"content":"{\"text\":\"Blue\"}"}}],
                    "usage":{"total_tokens":3}
                }),
            )
            .await;
            assert_eq!(next(&mut ws).await, usage(5));
        }
        assert!(matches!(
            next(&mut ws).await,
            GatewayMsg::AssistantText { is_final: true, .. }
        ));
        assert_eq!(next(&mut ws).await, GatewayMsg::TurnDone);
        gateway.finish(ws).await;
    }
}

#[tokio::test]
async fn final_transcript_precedes_budget_pause_and_resumed_click_still_requires_review() {
    const LIMIT: u64 = 10;
    let (gateway, api, mut ws) = start_with_budget(true, LIMIT).await;
    let tokens = |tokens, budget_tokens| GatewayMsg::TokenUsage {
        tokens,
        budget_tokens,
    };
    assert_eq!(next(&mut ws).await, tokens(0, LIMIT));
    let pcm = speak(&mut ws, 0, 8000).await;
    let asr = recording(&mut ws, &api, &pcm).await;
    reply(
        asr,
        json!({"text":SUBMISSION,"usage":{"total_tokens":LIMIT}}),
    )
    .await;

    // No frame has been provided. Guard both sides of the pause against
    // premature inference, and use a ping as an ordered barrier while paused.
    let until_resumed = async {
        assert_eq!(
            next(&mut ws).await,
            GatewayMsg::UserTranscript {
                text: SUBMISSION.into(),
                is_final: true,
            }
        );
        assert_eq!(next(&mut ws).await, tokens(LIMIT, LIMIT));
        assert_eq!(
            next(&mut ws).await,
            GatewayMsg::Cancel {
                action_ids: vec![],
                reason: "budget".into(),
            }
        );
        let pause = next(&mut ws).await;
        assert!(
            matches!(
                pause,
                GatewayMsg::Usage {
                    paused: true,
                    actions: 0,
                    ..
                }
            ),
            "expected a pause before any action, got {pause:?}"
        );
        send(&mut ws, ClientMsg::Ping { ts_us: 150_000 }).await;
        assert_eq!(
            next_event(&mut ws, true).await,
            GatewayMsg::Pong { ts_us: 150_000 }
        );

        send(&mut ws, ClientMsg::ContinueBudget).await;
        assert_eq!(next_event(&mut ws, true).await, tokens(LIMIT, 2 * LIMIT));
        let resumed = next_event(&mut ws, true).await;
        assert!(
            matches!(
                resumed,
                GatewayMsg::Usage {
                    paused: false,
                    actions: 0,
                    ..
                }
            ),
            "expected resume without a dispatched action, got {resumed:?}"
        );
        send(&mut ws, ClientMsg::Ping { ts_us: 180_000 }).await;
        assert_eq!(next(&mut ws).await, GatewayMsg::Pong { ts_us: 180_000 });
    };
    tokio::select! {
        biased;
        _ = api.accept() => panic!("model request before the first post-resume frame"),
        () = until_resumed => {}
    }
    let fresh = screen_at(&mut ws, 37, 200_000, [30, 180, 90]).await;
    let (vision, _) = vision_request(&api, SUBMISSION, &fresh).await;
    let click = propose_navigation(vision).await;
    require_submission_review(&mut ws, click).await;
    gateway.finish(ws).await;
}

#[tokio::test]
async fn newer_speech_supersedes_a_pending_transcription_before_vision() {
    let (gateway, api, mut ws) = start(true).await;
    let pcm = speak(&mut ws, 0, 8000).await;
    let old = recording(&mut ws, &api, &pcm).await;
    let pcm = speak(&mut ws, 7, 12000).await;
    assert_eq!(
        next(&mut ws).await,
        GatewayMsg::Cancel {
            action_ids: vec![],
            reason: "barge_in".into(),
        }
    );
    let current = recording(&mut ws, &api, &pcm).await;

    // Usage is still reported for the stale response. It also proves the
    // gateway has consumed that response before we release the current one.
    reply(
        old,
        json!({"text":"discard this", "usage":{"total_tokens":3}}),
    )
    .await;
    assert_eq!(
        next(&mut ws).await,
        GatewayMsg::TokenUsage {
            tokens: 3,
            budget_tokens: 0
        }
    );
    let goal = "请描述屏幕。";
    transcribe(&mut ws, current, goal).await;
    let url = screen(&mut ws, 300_000).await;
    vision(&mut ws, &api, goal, &url).await;
    gateway.finish(ws).await;
}

#[tokio::test]
async fn disabled_transcription_never_uploads_and_typing_still_works() {
    let (gateway, api, mut ws) = start(false).await;
    speak(&mut ws, 0, 8000).await;
    assert!(matches!(
        next(&mut ws).await,
        GatewayMsg::Vad {
            speaking: false,
            ..
        }
    ));
    tokio::select! {
        _ = api.accept() => panic!("audio upload without transcription opt-in"),
        event = next(&mut ws) => {
            let GatewayMsg::Error { message, .. } = event else { panic!("unexpected {event:?}") };
            assert!(message.contains("KOTODAMA_TRANSCRIPTION_MODEL"), "{message}");
        }
    }
    assert_eq!(next(&mut ws).await, GatewayMsg::TurnDone);
    let goal = "What color is on screen?";
    send(
        &mut ws,
        ClientMsg::UserText {
            text: goal.into(),
            ts_us: 200_000,
            receipt: None,
        },
    )
    .await;
    let url = screen(&mut ws, 300_000).await;
    vision(&mut ws, &api, goal, &url).await;
    gateway.finish(ws).await;
}
