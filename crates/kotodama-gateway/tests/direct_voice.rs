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
    AudioChunk, AudioFormat, ClientMsg, GatewayMsg, MediaPacket, Size, StreamConfig,
    StreamGeometry, VideoFrame, PROTOCOL_VERSION,
};
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::timeout;
use tokio_tungstenite::{connect_async, tungstenite::Message, MaybeTlsStream, WebSocketStream};

const WAIT: Duration = Duration::from_secs(10);
const SIZE: Size = Size::new(64, 48);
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
    let api = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let config = tempfile::NamedTempFile::new().unwrap();
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_kotodama-gateway"));
    // No inherited credentials, proxy settings or per-user transcription opt-in.
    cmd.env_clear().env("RUST_LOG", "error");
    if transcribe {
        cmd.env("KOTODAMA_TRANSCRIPTION_MODEL", "synthetic-asr");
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
            "synthetic-vision",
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
            protocol: PROTOCOL_VERSION,
            stream: StreamConfig {
                geometry: StreamGeometry::new(SIZE, SIZE),
                max_fps: 8.0,
                idle_fps: 1.0,
                audio: Some(AudioFormat::default()),
                platform: "synthetic".into(),
            },
            instructions: None,
        },
    )
    .await;
    assert!(matches!(next(&mut ws).await, GatewayMsg::Welcome { .. }));
    (gateway, api, ws)
}

async fn send(ws: &mut Ws, msg: ClientMsg) {
    ws.send(Message::Text(serde_json::to_string(&msg).unwrap().into()))
        .await
        .unwrap();
}

async fn next(ws: &mut Ws) -> GatewayMsg {
    timeout(WAIT, async {
        loop {
            let msg = ws.next().await.unwrap().unwrap();
            let event = serde_json::from_str(msg.to_text().unwrap()).unwrap();
            if !matches!(event, GatewayMsg::Usage { paused: false, .. }) {
                return event;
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

async fn reply(mut stream: TcpStream, body: Value) {
    let body = body.to_string();
    let response = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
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
    let frame = RawFrame::solid(SIZE.width, SIZE.height, [20, 60, 180]);
    let jpeg = encode_jpeg(&frame.to_rgb_scaled(SIZE), 85);
    let url = format!("data:image/jpeg;base64,{}", STANDARD.encode(&jpeg));
    let packet = MediaPacket::Video(VideoFrame {
        seq: 1,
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

async fn vision(ws: &mut Ws, api: &TcpListener, goal: &str, url: &str) {
    let (stream, content_type, body) = post(api, "chat/completions").await;
    assert_eq!(content_type, "application/json");
    let req: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(req["model"], "synthetic-vision");
    let user = &req["messages"][1];
    assert_eq!(user["role"], "user");
    let content = &user["content"];
    let prompt: Value = serde_json::from_str(content[0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(prompt["goal"], goal);
    assert_eq!(content[1]["image_url"]["url"], url);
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
async fn transcription_is_opt_in_and_typing_still_works_without_it() {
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
            let GatewayMsg::Error { message } = event else { panic!("unexpected {event:?}") };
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
        },
    )
    .await;
    let url = screen(&mut ws, 300_000).await;
    vision(&mut ws, &api, goal, &url).await;
    gateway.finish(ws).await;
}
