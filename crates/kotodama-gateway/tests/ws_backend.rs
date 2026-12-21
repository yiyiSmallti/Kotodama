//! Gateway <-> external model over the WebSocket model protocol, with a raw
//! protocol-level client (no kotodama-client), to pin the wire behaviour.

use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use kotodama_gateway::{serve, BackendConfig, SessionConfig};
use kotodama_proto::*;
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::Message;

/// What the fake model saw.
#[derive(Debug)]
enum Seen {
    Start(StreamConfig),
    Frame(u32),
    Dropped(u32),
    Audio(usize),
    Result(ActionResult),
    Text(String),
}

/// Fake model: reports inputs on `seen`, sends whatever arrives on `say`.
/// Reads video slowly to force the gateway's latest-only dropping.
async fn fake_model() -> (
    String,
    mpsc::UnboundedReceiver<Seen>,
    mpsc::UnboundedSender<Message>,
) {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}", l.local_addr().unwrap());
    let (seen_tx, seen) = mpsc::unbounded_channel();
    let (say, mut say_rx) = mpsc::unbounded_channel::<Message>();
    tokio::spawn(async move {
        let (tcp, _) = l.accept().await.unwrap();
        let ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
        let (mut tx, mut rx) = ws.split();
        tokio::spawn(async move {
            while let Some(m) = say_rx.recv().await {
                if tx.send(m).await.is_err() {
                    break;
                }
            }
        });
        while let Some(Ok(m)) = rx.next().await {
            let s = match m {
                Message::Text(t) => match serde_json::from_str::<ModelInput>(&t).unwrap() {
                    ModelInput::SessionStart { stream, .. } => Seen::Start(stream),
                    ModelInput::FramesDropped { count } => Seen::Dropped(count),
                    ModelInput::ActionResult(r) => Seen::Result(r),
                    ModelInput::UserText { text, .. } => Seen::Text(text),
                    _ => continue,
                },
                Message::Binary(b) => match MediaPacket::decode(&b).unwrap() {
                    MediaPacket::Video(f) => {
                        tokio::time::sleep(Duration::from_millis(40)).await; // slow consumer
                        Seen::Frame(f.seq)
                    }
                    MediaPacket::AudioIn(a) => Seen::Audio(a.samples.len()),
                    _ => continue,
                },
                _ => continue,
            };
            let _ = seen_tx.send(s);
        }
    });
    (url, seen, say)
}

async fn next_seen(rx: &mut mpsc::UnboundedReceiver<Seen>, f: impl Fn(&Seen) -> bool) -> Seen {
    timeout(Duration::from_secs(5), async {
        loop {
            let s = rx.recv().await.expect("model closed");
            if f(&s) {
                return s;
            }
        }
    })
    .await
    .expect("timed out")
}

async fn next_client<S>(crx: &mut S) -> Result<GatewayMsg, MediaPacket>
where
    S: futures_util::Stream<Item = Result<Message, tokio_tungstenite::tungstenite::Error>> + Unpin,
{
    loop {
        match timeout(Duration::from_secs(5), crx.next())
            .await
            .expect("timed out")
            .unwrap()
            .unwrap()
        {
            Message::Text(t) => return Ok(serde_json::from_str::<GatewayMsg>(&t).unwrap()),
            Message::Binary(b) => return Err(MediaPacket::decode(&b).unwrap()),
            _ => continue,
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn external_model_roundtrip() {
    let (model_url, mut seen, say) = fake_model().await;
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let gw = format!("ws://{}", l.local_addr().unwrap());
    tokio::spawn(serve(
        l,
        SessionConfig::new(BackendConfig::Ws { url: model_url }),
    ));

    let (ws, _) = tokio_tungstenite::connect_async(&gw).await.unwrap();
    let (mut ctx, mut crx) = ws.split();
    let geometry = StreamGeometry::new(Size::new(1000, 1000), Size::new(500, 500));
    let hello = ClientMsg::Hello {
        protocol: PROTOCOL_VERSION,
        stream: StreamConfig {
            geometry,
            max_fps: 30.0,
            idle_fps: 1.0,
            audio: Some(AudioFormat::default()),
            platform: "test".into(),
        },
        instructions: None,
    };
    ctx.send(Message::Text(serde_json::to_string(&hello).unwrap().into()))
        .await
        .unwrap();

    assert!(matches!(
        next_client(&mut crx).await,
        Ok(GatewayMsg::Welcome { .. })
    ));
    assert!(
        matches!(next_seen(&mut seen, |s| matches!(s, Seen::Start(_))).await, Seen::Start(s) if s.geometry == geometry)
    );

    // Burst 30 frames: the slow model must see the last one, with drops reported.
    for seq in 0..30u32 {
        let f = VideoFrame {
            seq,
            ts_us: seq as u64 * 1000,
            width: 500,
            height: 500,
            jpeg: vec![0xff, 0xd8],
        };
        ctx.send(Message::Binary(MediaPacket::Video(f).encode().into()))
            .await
            .unwrap();
    }
    let audio = AudioChunk {
        seq: 0,
        ts_us: 0,
        sample_rate: 16_000,
        channels: 1,
        samples: vec![0; 320],
    };
    ctx.send(Message::Binary(MediaPacket::AudioIn(audio).encode().into()))
        .await
        .unwrap();
    // Every frame is either delivered or reported as dropped, and the newest always arrives.
    let (mut frames, mut dropped, mut audio_samples) = (0u32, 0u32, 0usize);
    timeout(Duration::from_secs(5), async {
        while let Some(s) = seen.recv().await {
            match s {
                Seen::Frame(seq) => {
                    frames += 1;
                    if seq == 29 {
                        break;
                    }
                }
                Seen::Dropped(n) => dropped += n,
                Seen::Audio(n) => audio_samples += n,
                _ => {}
            }
        }
    })
    .await
    .expect("frame 29 not delivered");
    assert_eq!(frames + dropped, 30, "frames {frames} + dropped {dropped}");
    assert!(frames < 30, "a slow model should not receive a backlog");
    assert_eq!(
        audio_samples, 320,
        "audio is never dropped and overtakes the video backlog"
    );

    // Typed text reaches the model.
    ctx.send(Message::Text(
        serde_json::to_string(&ClientMsg::UserText {
            text: "hi".into(),
            ts_us: 0,
        })
        .unwrap()
        .into(),
    ))
    .await
    .unwrap();
    assert!(
        matches!(next_seen(&mut seen, |s| matches!(s, Seen::Text(_))).await, Seen::Text(t) if t == "hi")
    );

    // Model acts: in-bounds goes to the client, out-of-bounds is blocked back to the model.
    let act = |id: &str, x, y| ModelOutput::Action {
        action_id: id.into(),
        action: Action::MouseMove {
            to: Point::new(x, y),
        },
        frame_seq: Some(29),
    };
    say.send(Message::Text(
        serde_json::to_string(&act("ok", 10, 10)).unwrap().into(),
    ))
    .unwrap();
    say.send(Message::Text(
        serde_json::to_string(&act("oob", 900, 10)).unwrap().into(),
    ))
    .unwrap();
    match next_client(&mut crx).await {
        Ok(GatewayMsg::Action { action_id, .. }) => assert_eq!(action_id, "ok"),
        other => panic!("{other:?}"),
    }
    match next_seen(&mut seen, |s| matches!(s, Seen::Result(_))).await {
        Seen::Result(r) => assert_eq!(
            (r.action_id.as_str(), r.status),
            ("oob", ActionStatus::Blocked)
        ),
        _ => unreachable!(),
    }

    // Client result goes back to the model.
    let r = ActionResult {
        action_id: "ok".into(),
        status: ActionStatus::Done,
        error: None,
        ts_us: 1,
        after_frame_seq: Some(30),
    };
    ctx.send(Message::Text(
        serde_json::to_string(&ClientMsg::ActionResult(r))
            .unwrap()
            .into(),
    ))
    .await
    .unwrap();
    match next_seen(
        &mut seen,
        |s| matches!(s, Seen::Result(r) if r.action_id == "ok"),
    )
    .await
    {
        Seen::Result(r) => assert_eq!(
            (r.status, r.after_frame_seq),
            (ActionStatus::Done, Some(30))
        ),
        _ => unreachable!(),
    }

    // Model speech audio is passed through as binary.
    let speech = AudioChunk {
        seq: 0,
        ts_us: 0,
        sample_rate: 24_000,
        channels: 1,
        samples: vec![7; 480],
    };
    say.send(Message::Binary(
        MediaPacket::AudioOut(speech.clone()).encode().into(),
    ))
    .unwrap();
    loop {
        if let Err(MediaPacket::AudioOut(a)) = next_client(&mut crx).await {
            assert_eq!(a, speech);
            break;
        }
    }
}

#[tokio::test]
async fn unreachable_model_is_reported_to_client() {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let gw = format!("ws://{}", l.local_addr().unwrap());
    tokio::spawn(serve(
        l,
        SessionConfig::new(BackendConfig::Ws {
            url: "ws://127.0.0.1:1".into(),
        }),
    ));
    let (mut ws, _) = tokio_tungstenite::connect_async(&gw).await.unwrap();
    let hello = ClientMsg::Hello {
        protocol: PROTOCOL_VERSION,
        stream: StreamConfig {
            geometry: StreamGeometry::new(Size::new(10, 10), Size::new(10, 10)),
            max_fps: 1.0,
            idle_fps: 1.0,
            audio: None,
            platform: String::new(),
        },
        instructions: None,
    };
    ws.send(Message::Text(serde_json::to_string(&hello).unwrap().into()))
        .await
        .unwrap();
    let m = timeout(Duration::from_secs(5), ws.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let Message::Text(t) = m else { panic!("{m:?}") };
    assert!(
        matches!(serde_json::from_str::<GatewayMsg>(&t).unwrap(), GatewayMsg::Error { message } if message.contains("model backend unavailable"))
    );
}
