//! Gateway <-> external model over the WebSocket model protocol, with a raw
//! protocol-level client (no kotodama-client), to pin the wire behaviour.

use std::sync::Arc;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use kotodama_gateway::{serve, BackendConfig, SessionConfig};
use kotodama_proto::*;
use tokio::net::{TcpListener, TcpSocket};
use tokio::sync::{mpsc, Mutex};
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::Message;

/// What the fake model saw.
#[derive(Debug)]
enum Seen {
    Preferences(bool, ModelSpeed),
    Resume,
    WorkspaceDenied,
    Start(StreamConfig),
    Frame(u32),
    Dropped(u32),
    Audio(usize),
    Result(ActionResult),
    Text(String),
    Interrupt(u64),
    SpeechEnd,
    Crop(CropInfo),
    CropImage(u32, usize),
}

/// Fake model: reports inputs on `seen`, sends whatever arrives on `say`.
/// It reads nothing while somebody holds the lock.
async fn fake_model() -> (
    String,
    mpsc::UnboundedReceiver<Seen>,
    mpsc::UnboundedSender<Message>,
    Arc<Mutex<()>>,
) {
    let reading = Arc::new(Mutex::new(()));
    let may_read = reading.clone();
    // Without a fixed size the system lets the buffer grow, on Linux to many MB.
    let l = TcpSocket::new_v4().unwrap();
    l.set_recv_buffer_size(64 << 10).unwrap();
    l.bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let l = l.listen(1).unwrap();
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
                    ModelInput::SessionStart { stream, .. } => {
                        assert_eq!(
                            serde_json::from_str::<serde_json::Value>(&t).unwrap()
                                ["audio_out_epoch"],
                            true
                        );
                        Seen::Start(stream)
                    }
                    ModelInput::FramesDropped { count } => Seen::Dropped(count),
                    ModelInput::ActionResult(r) => Seen::Result(r),
                    ModelInput::UserText { text, .. } => Seen::Text(text),
                    ModelInput::Crop(info) => Seen::Crop(info),
                    ModelInput::Interrupt { interrupt_id, .. } => Seen::Interrupt(interrupt_id),
                    ModelInput::SpeechEnd { .. } => Seen::SpeechEnd,
                    ModelInput::Preferences {
                        teaching,
                        model_speed,
                    } => Seen::Preferences(teaching, model_speed),
                    ModelInput::ResumeBudget => Seen::Resume,
                    ModelInput::WorkspaceResult { result, .. } if result.get("error").is_some() => {
                        Seen::WorkspaceDenied
                    }
                    _ => continue,
                },
                Message::Binary(b) => match MediaPacket::decode(&b).unwrap() {
                    MediaPacket::Video(f) => Seen::Frame(f.seq),
                    MediaPacket::AudioIn(a) => Seen::Audio(a.samples.len()),
                    MediaPacket::Crop(f) => Seen::CropImage(f.seq, f.jpeg.len()),
                    _ => continue,
                },
                _ => continue,
            };
            let _ = seen_tx.send(s);
            drop(may_read.lock().await);
        }
    });
    (url, seen, say, reading)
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
    let (model_url, mut seen, say, reading) = fake_model().await;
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
        app_lookup: false,
        audio_routes: false,
        voice_replies: false,
        strict_frame: false,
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

    // Burst 30 frames at a model that has stopped reading: it must see the last one, with
    // drops reported. Each is more than the sockets buffer (4 MB to send by default), so that
    // the gateway gets stuck on the first one it passes on, however many it drops.
    let stalled = reading.lock().await;
    let jpeg = vec![0xff; 8 << 20];
    for seq in 0..30u32 {
        let f = VideoFrame {
            seq,
            ts_us: seq as u64 * 1000,
            width: 500,
            height: 500,
            jpeg: jpeg.clone(),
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
    // The gateway takes messages in order: once it answers this one, it has got the audio.
    ctx.send(Message::Text(
        serde_json::to_string(&ClientMsg::Ping { ts_us: 7 })
            .unwrap()
            .into(),
    ))
    .await
    .unwrap();
    assert!(matches!(
        next_client(&mut crx).await,
        Ok(GatewayMsg::Pong { ts_us: 7 })
    ));
    drop(stalled);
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
    assert!(frames < 30, "a stalled model should not receive a backlog");
    assert_eq!(
        audio_samples, 320,
        "audio is never dropped and overtakes the video backlog"
    );

    // Typed text reaches the model.
    ctx.send(Message::Text(
        serde_json::to_string(&ClientMsg::UserText {
            text: "hi".into(),
            ts_us: 0,
            receipt: None,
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
        crop: None,
        after_interrupt: None,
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

    // Crop: model asks, client answers with metadata + binary kind 4, model gets both in order.
    let ask = ModelOutput::RequestCrop {
        req_id: "c1".into(),
        rect: Rect::new(10, 10, 100, 50),
        frame_seq: Some(29),
    };
    say.send(Message::Text(serde_json::to_string(&ask).unwrap().into()))
        .unwrap();
    loop {
        if let Ok(GatewayMsg::RequestCrop { req_id, rect, .. }) = next_client(&mut crx).await {
            assert_eq!((req_id.as_str(), rect), ("c1", Rect::new(10, 10, 100, 50)));
            break;
        }
    }
    let info = CropInfo {
        req_id: "c1".into(),
        crop_seq: 0,
        rect: Rect::new(10, 10, 100, 50),
        screen_rect: Rect::new(20, 20, 200, 100),
        width: 200,
        height: 100,
        scale: 1.0,
        frame_seq: Some(29),
        changed_since_request: false,
        ts_us: 5,
    };
    ctx.send(Message::Text(
        serde_json::to_string(&ClientMsg::Crop(info.clone()))
            .unwrap()
            .into(),
    ))
    .await
    .unwrap();
    let img = VideoFrame {
        seq: 0,
        ts_us: 5,
        width: 200,
        height: 100,
        jpeg: vec![0xff, 0xd8, 9, 9],
    };
    ctx.send(Message::Binary(MediaPacket::Crop(img).encode().into()))
        .await
        .unwrap();
    match next_seen(&mut seen, |s| {
        matches!(s, Seen::Crop(_) | Seen::CropImage(..))
    })
    .await
    {
        Seen::Crop(got) => assert_eq!(got, info),
        other => panic!("metadata must come first, got {other:?}"),
    }
    assert!(matches!(
        next_seen(&mut seen, |s| matches!(s, Seen::CropImage(..))).await,
        Seen::CropImage(0, 4)
    ));

    // Actions in crop pixels are forwarded with the crop reference; outside the crop is blocked.
    let in_crop = |id: &str, x, y| ModelOutput::Action {
        action_id: id.into(),
        action: Action::MouseMove {
            to: Point::new(x, y),
        },
        frame_seq: Some(29),
        crop: Some("c1".into()),
        after_interrupt: None,
    };
    say.send(Message::Text(
        serde_json::to_string(&in_crop("c-ok", 199, 99))
            .unwrap()
            .into(),
    ))
    .unwrap();
    say.send(Message::Text(
        serde_json::to_string(&in_crop("c-out", 200, 0))
            .unwrap()
            .into(),
    ))
    .unwrap();
    loop {
        if let Ok(GatewayMsg::Action {
            action_id, crop, ..
        }) = next_client(&mut crx).await
        {
            assert_eq!((action_id.as_str(), crop.as_deref()), ("c-ok", Some("c1")));
            break;
        }
    }
    match next_seen(
        &mut seen,
        |s| matches!(s, Seen::Result(r) if r.action_id == "c-out"),
    )
    .await
    {
        Seen::Result(r) => {
            assert_eq!(r.status, ActionStatus::Blocked);
            assert!(r.error.unwrap().contains("outside crop"));
        }
        _ => unreachable!(),
    }
}

/// The model sends an action, and the user interrupts before it gets here.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_action_that_crosses_an_interrupt_does_not_run() {
    let model = fake_model().await;
    let (model_url, mut seen, say) = (model.0, model.1, model.2);
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let gw = format!("ws://{}", l.local_addr().unwrap());
    tokio::spawn(serve(
        l,
        SessionConfig::new(BackendConfig::Ws { url: model_url }),
    ));
    let (ws, _) = tokio_tungstenite::connect_async(&gw).await.unwrap();
    let (mut ctx, mut crx) = ws.split();
    let hello = ClientMsg::Hello {
        app_lookup: false,
        audio_routes: false,
        voice_replies: false,
        strict_frame: false,
        protocol: PROTOCOL_VERSION,
        stream: StreamConfig {
            geometry: StreamGeometry::new(Size::new(100, 100), Size::new(100, 100)),
            max_fps: 1.0,
            idle_fps: 1.0,
            audio: None,
            platform: "test".into(),
        },
        instructions: None,
    };
    ctx.send(Message::Text(serde_json::to_string(&hello).unwrap().into()))
        .await
        .unwrap();
    let act = |id: &str, after_interrupt| {
        let o = ModelOutput::Action {
            action_id: id.into(),
            action: Action::MouseMove {
                to: Point::new(1, 1),
            },
            frame_seq: None,
            crop: None,
            after_interrupt,
        };
        say.send(Message::Text(serde_json::to_string(&o).unwrap().into()))
            .unwrap();
    };

    for n in 1..=2u64 {
        let stop = ClientMsg::Stop {
            ts_us: 0,
            reason: None,
        };
        ctx.send(Message::Text(serde_json::to_string(&stop).unwrap().into()))
            .await
            .unwrap();
        // The gateway has sent the interrupt, so what comes now is late for sure.
        match next_seen(&mut seen, |s| matches!(s, Seen::Interrupt(_))).await {
            Seen::Interrupt(id) => assert_eq!(id, n),
            _ => unreachable!(),
        }
        let old = format!("old-{n}");
        act(&old, Some(n - 1));
        // The model hears that it did not run, once.
        act(&old, Some(n - 1));
        act(&format!("new-{n}"), Some(n));
        // A model that knows nothing of interrupt ids can still act.
        act(&format!("plain-{n}"), None);
        let mut ran = Vec::new();
        while ran.len() < 2 {
            if let Ok(GatewayMsg::Action { action_id, .. }) = next_client(&mut crx).await {
                ran.push(action_id);
            }
        }
        assert_eq!(ran, [format!("new-{n}"), format!("plain-{n}")]);
        match next_seen(&mut seen, |s| matches!(s, Seen::Result(_))).await {
            Seen::Result(r) => {
                assert_eq!((r.action_id, r.status), (old, ActionStatus::Cancelled))
            }
            _ => unreachable!(),
        }
    }
}

/// How the user tells the model something.
#[derive(Clone, Copy, PartialEq)]
enum By {
    Typing,
    Talking,
}

/// The user says something else while the model still thinks about the first thing: it has not
/// put out anything, but what it is about to do is outdated all the same.
async fn a_thinking_model_is_interrupted(by: By) {
    let model = fake_model().await;
    let (model_url, mut seen, say) = (model.0, model.1, model.2);
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let gw = format!("ws://{}", l.local_addr().unwrap());
    tokio::spawn(serve(
        l,
        SessionConfig::new(BackendConfig::Ws { url: model_url }),
    ));
    let (ws, _) = tokio_tungstenite::connect_async(&gw).await.unwrap();
    let (mut ctx, mut crx) = ws.split();
    let (client, mut client_rx) = mpsc::unbounded_channel::<Message>();
    tokio::spawn(async move {
        while let Some(m) = client_rx.recv().await {
            ctx.send(m).await.unwrap();
        }
    });
    let hello = ClientMsg::Hello {
        app_lookup: false,
        audio_routes: false,
        voice_replies: false,
        strict_frame: false,
        protocol: PROTOCOL_VERSION,
        stream: StreamConfig {
            geometry: StreamGeometry::new(Size::new(100, 100), Size::new(100, 100)),
            max_fps: 1.0,
            idle_fps: 1.0,
            audio: Some(AudioFormat::default()),
            platform: "test".into(),
        },
        instructions: None,
    };
    client
        .send(Message::Text(serde_json::to_string(&hello).unwrap().into()))
        .unwrap();

    let mut seq = 0u32;
    let mut mic = async |amp: i16, n: usize| {
        for _ in 0..n {
            let c = AudioChunk {
                seq,
                ts_us: 0,
                sample_rate: 16_000,
                channels: 1,
                samples: (0..320)
                    .map(|i| if (i / 8) % 2 == 0 { amp } else { -amp })
                    .collect(),
            };
            seq += 1;
            client
                .send(Message::Binary(MediaPacket::AudioIn(c).encode().into()))
                .unwrap();
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    };
    if by == By::Talking {
        mic(30, 20).await; // learn the noise floor
    }
    // One whole turn of the user. Returns the ids of the interrupts it caused.
    let mut turn = async |what: &str, seen: &mut mpsc::UnboundedReceiver<Seen>| {
        match by {
            By::Typing => {
                let text = ClientMsg::UserText {
                    text: what.into(),
                    ts_us: 0,
                    receipt: None,
                };
                client
                    .send(Message::Text(serde_json::to_string(&text).unwrap().into()))
                    .unwrap();
            }
            By::Talking => {
                mic(3000, 20).await;
                mic(30, 40).await;
            }
        }
        let mut interrupts = Vec::new();
        loop {
            match next_seen(seen, |_| true).await {
                Seen::Interrupt(id) => interrupts.push(id),
                Seen::Text(_) | Seen::SpeechEnd => return interrupts,
                Seen::Result(r) => panic!("{r:?}"),
                _ => {}
            }
        }
    };
    let put_out = |o: ModelOutput| {
        say.send(Message::Text(serde_json::to_string(&o).unwrap().into()))
            .unwrap()
    };
    let act = |id: &str, after_interrupt| {
        put_out(ModelOutput::Action {
            action_id: id.into(),
            action: Action::MouseMove {
                to: Point::new(1, 1),
            },
            frame_seq: None,
            crop: None,
            after_interrupt: Some(after_interrupt),
        })
    };

    assert!(turn("the middle", &mut seen).await.is_empty());
    assert_eq!(turn("no, the corner", &mut seen).await, [1]);
    act("old", 0);
    act("new", 1);
    loop {
        if let Ok(GatewayMsg::Action { action_id, .. }) = next_client(&mut crx).await {
            assert_eq!(action_id, "new");
            break;
        }
    }
    let done = ActionResult {
        action_id: "new".into(),
        status: ActionStatus::Done,
        error: None,
        ts_us: 1,
        after_frame_seq: None,
    };
    let done = ClientMsg::ActionResult(done);
    client
        .send(Message::Text(serde_json::to_string(&done).unwrap().into()))
        .unwrap();
    for (id, status) in [
        ("old", ActionStatus::Cancelled),
        ("new", ActionStatus::Done),
    ] {
        match next_seen(&mut seen, |s| matches!(s, Seen::Result(_))).await {
            Seen::Result(r) => assert_eq!((r.action_id.as_str(), r.status), (id, status)),
            _ => unreachable!(),
        }
    }

    // Once the model is done, the next turn cuts nothing short.
    put_out(ModelOutput::TurnDone {
        after_interrupt: None,
    });
    while !matches!(next_client(&mut crx).await, Ok(GatewayMsg::TurnDone)) {}
    assert!(turn("thanks", &mut seen).await.is_empty());

    // It answers that, and the user goes on before `turn_done` gets here. That one ends the turn
    // before the interrupt: the model still thinks about the new one.
    let turn_done = |after_interrupt| {
        put_out(ModelOutput::TurnDone {
            after_interrupt: Some(after_interrupt),
        })
    };
    assert_eq!(turn("wait", &mut seen).await, [2]);
    turn_done(1);
    // The gateway takes messages in order: once it refuses this one, it has got the other.
    act("late", 1);
    match next_seen(&mut seen, |s| matches!(s, Seen::Result(_))).await {
        Seen::Result(r) => assert_eq!(r.action_id, "late"),
        _ => unreachable!(),
    }
    assert_eq!(turn("something else", &mut seen).await, [3]);
    turn_done(3);
    // The user is told of the end of the last turn only.
    let mut cancels = 0;
    loop {
        match next_client(&mut crx).await {
            Ok(GatewayMsg::Cancel { .. }) => cancels += 1,
            Ok(GatewayMsg::TurnDone) => break,
            _ => {}
        }
    }
    assert_eq!(cancels, 2);
    assert!(turn("bye", &mut seen).await.is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn typing_interrupts_a_thinking_model() {
    a_thinking_model_is_interrupted(By::Typing).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn talking_interrupts_a_thinking_model() {
    a_thinking_model_is_interrupted(By::Talking).await;
}

/// Collects everything the gateway sends the client during `d`.
async fn drain_for<S>(crx: &mut S, d: Duration) -> Vec<Result<GatewayMsg, MediaPacket>>
where
    S: futures_util::Stream<Item = Result<Message, tokio_tungstenite::tungstenite::Error>> + Unpin,
{
    let mut out = Vec::new();
    let end = tokio::time::Instant::now() + d;
    while let Ok(Some(Ok(m))) = tokio::time::timeout_at(end, crx.next()).await {
        match m {
            Message::Text(t) => out.push(Ok(serde_json::from_str(&t).unwrap())),
            Message::Binary(b) => out.push(Err(MediaPacket::decode(&b).unwrap())),
            _ => {}
        }
    }
    out
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn echo_of_model_speech_does_not_barge_in() {
    let (model_url, mut seen, say, _) = fake_model().await;
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let gw = format!("ws://{}", l.local_addr().unwrap());
    tokio::spawn(serve(
        l,
        SessionConfig::new(BackendConfig::Ws { url: model_url }),
    ));
    let (ws, _) = tokio_tungstenite::connect_async(&gw).await.unwrap();
    let (mut ctx, mut crx) = ws.split();
    let hello = ClientMsg::Hello {
        app_lookup: false,
        audio_routes: false,
        voice_replies: false,
        strict_frame: false,
        protocol: PROTOCOL_VERSION,
        stream: StreamConfig {
            geometry: StreamGeometry::new(Size::new(100, 100), Size::new(100, 100)),
            max_fps: 1.0,
            idle_fps: 1.0,
            audio: Some(AudioFormat::default()),
            platform: "test".into(),
        },
        instructions: None,
    };
    ctx.send(Message::Text(serde_json::to_string(&hello).unwrap().into()))
        .await
        .unwrap();
    next_seen(&mut seen, |s| matches!(s, Seen::Start(_))).await;

    let mut seq = 0u32;
    let mut mic = async |amp: i16, n: usize| {
        for _ in 0..n {
            let c = AudioChunk {
                seq,
                ts_us: 0,
                sample_rate: 16_000,
                channels: 1,
                samples: (0..320)
                    .map(|i| if (i / 8) % 2 == 0 { amp } else { -amp })
                    .collect(),
            };
            seq += 1;
            ctx.send(Message::Binary(MediaPacket::AudioIn(c).encode().into()))
                .await
                .unwrap();
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    let speaking = |msgs: &[Result<GatewayMsg, MediaPacket>]| {
        msgs.iter()
            .any(|m| matches!(m, Ok(GatewayMsg::Vad { speaking: true, .. })))
    };

    mic(30, 20).await; // learn the noise floor
                       // The model talks for 600 ms; the client is (in effect) playing it.
    let speech = AudioChunk {
        seq: 0,
        ts_us: 0,
        sample_rate: 16_000,
        channels: 1,
        samples: vec![0; 9600],
    };
    say.send(Message::Binary(
        MediaPacket::AudioOut(speech).encode().into(),
    ))
    .unwrap();
    loop {
        if let Err(MediaPacket::AudioOut(_)) = next_client(&mut crx).await {
            break;
        }
    }
    // Its echo comes back through the mic at a moderate level: no barge-in.
    mic(400, 12).await;
    assert!(!speaking(
        &drain_for(&mut crx, Duration::from_millis(100)).await
    ));

    // Once playback (+ tail) is over, the same level is the user talking.
    tokio::time::sleep(Duration::from_millis(900)).await;
    mic(30, 5).await;
    mic(400, 12).await;
    assert!(speaking(
        &drain_for(&mut crx, Duration::from_millis(200)).await
    ));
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
        app_lookup: false,
        audio_routes: false,
        voice_replies: false,
        strict_frame: false,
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
        matches!(serde_json::from_str::<GatewayMsg>(&t).unwrap(), GatewayMsg::Error { message, .. } if message.contains("model backend unavailable"))
    );
}

fn wire(value: serde_json::Value) -> Message {
    Message::Text(value.to_string().into())
}

async fn collaboration_client(
    url: String,
    budget: u64,
    token_budget: u64,
    checkpoints: bool,
) -> tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>> {
    use serde_json::json;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let mut cfg = SessionConfig::new(BackendConfig::Ws { url });
    cfg.budget_seconds = budget;
    cfg.budget_tokens = token_budget;
    cfg.budget_checkpoints = checkpoints;
    tokio::spawn(serve(listener, cfg));
    let (mut client, _) = tokio_tungstenite::connect_async(format!("ws://{address}"))
        .await
        .unwrap();
    let size = json!({"width":100,"height":100});
    client
        .send(wire(json!({"type":"hello","protocol":1,"stream":{
            "geometry":{"screen":size,"stream":size},"max_fps":8.0,"idle_fps":1.0
        }})))
        .await
        .unwrap();
    assert!(matches!(
        next_client(&mut client).await,
        Ok(GatewayMsg::Welcome { .. })
    ));
    client
}

#[tokio::test]
async fn teach_even_an_uncooperative_model_cannot_use_the_desktop_or_tools() {
    use serde_json::json;
    let (url, mut seen, say, _) = fake_model().await;
    let mut client = collaboration_client(url, 0, 0, false).await;
    let typed = |text: &str| wire(json!({"type":"user_text","text":text,"ts_us":0}));
    let click = |id: &str, revision: u64| {
        wire(
            json!({"type":"action","action_id":id,"action":{"type":"click","at":{"x":10,"y":10}},"after_interrupt":revision}),
        )
    };
    let mark = |x, revision| {
        wire(
            json!({"type":"annotation","annotation":{"kind":"point","points":[{"x":x,"y":10}]},"after_interrupt":revision}),
        )
    };
    client
        .send(wire(json!({"type":"workspace_tools","tools":["write"]})))
        .await
        .unwrap();
    client.send(typed("/teach")).await.unwrap();
    assert!(matches!(
        next_client(&mut client).await,
        Ok(GatewayMsg::Cancel { .. })
    ));
    assert_eq!(
        next_client(&mut client).await.unwrap(),
        GatewayMsg::Preferences {
            teaching: true,
            model_speed: ModelSpeed::Balanced
        }
    );
    assert!(matches!(
        next_client(&mut client).await,
        Ok(GatewayMsg::AssistantText { .. })
    ));
    assert_eq!(
        next_client(&mut client).await.unwrap(),
        GatewayMsg::TurnDone
    );
    next_seen(&mut seen, |s| {
        matches!(s, Seen::Preferences(true, ModelSpeed::Balanced))
    })
    .await;
    client.send(typed("where?")).await.unwrap();
    next_seen(&mut seen, |s| matches!(s,Seen::Text(t) if t=="where?")).await;
    say.send(click("bad", 1)).unwrap();
    next_seen(
        &mut seen,
        |s| matches!(s,Seen::Result(r) if r.action_id=="bad" && r.status==ActionStatus::Blocked),
    )
    .await;
    say.send(wire(json!({"type":"workspace_call","req_id":"bad-tool","name":"write","args":{},"after_interrupt":1}))).unwrap();
    next_seen(&mut seen, |s| matches!(s, Seen::WorkspaceDenied)).await;
    say.send(mark(0, 0)).unwrap();
    say.send(mark(100, 1)).unwrap();
    say.send(mark(81, 1)).unwrap();
    assert!(
        matches!(next_client(&mut client).await,Ok(GatewayMsg::Annotation{annotation}) if annotation.points==vec![Point::new(81,10)])
    );
    client.send(typed("/clear")).await.unwrap();
    assert!(
        matches!(next_client(&mut client).await,Ok(GatewayMsg::Annotation{annotation}) if annotation.kind==AnnotationKind::Clear)
    );
    client.send(typed("/act")).await.unwrap();
    next_seen(&mut seen, |s| matches!(s, Seen::Preferences(false, _))).await;
    assert!(matches!(
        next_client(&mut client).await,
        Ok(GatewayMsg::Cancel { .. })
    ));
    assert_eq!(
        next_client(&mut client).await.unwrap(),
        GatewayMsg::Preferences {
            teaching: false,
            model_speed: ModelSpeed::Balanced
        }
    );
    assert!(matches!(
        next_client(&mut client).await,
        Ok(GatewayMsg::AssistantText { .. })
    ));
    assert_eq!(
        next_client(&mut client).await.unwrap(),
        GatewayMsg::TurnDone
    );
    client.send(typed("/speed fast")).await.unwrap();
    next_seen(&mut seen, |s| {
        matches!(s, Seen::Preferences(false, ModelSpeed::Fast))
    })
    .await;
    assert_eq!(
        next_client(&mut client).await.unwrap(),
        GatewayMsg::Preferences {
            teaching: false,
            model_speed: ModelSpeed::Fast
        }
    );
    assert!(matches!(
        next_client(&mut client).await,
        Ok(GatewayMsg::AssistantText { .. })
    ));
    assert_eq!(
        next_client(&mut client).await.unwrap(),
        GatewayMsg::TurnDone
    );
    client.send(typed("next")).await.unwrap();
    next_seen(&mut seen, |s| matches!(s,Seen::Text(t) if t=="next")).await;
    say.send(wire(
        json!({"type":"intent","intent":"send_message","after_interrupt":2}),
    ))
    .unwrap();
    say.send(click("review", 2)).unwrap();
    assert!(
        matches!(next_client(&mut client).await,Ok(GatewayMsg::ConfirmAction{reason,..}) if reason.contains("send"))
    );
    client
        .send(wire(
            json!({"type":"confirm_reply","action_id":"review","approved":false}),
        ))
        .await
        .unwrap();
    next_seen(
        &mut seen,
        |s| matches!(s,Seen::Result(r) if r.action_id=="review" && r.status==ActionStatus::Blocked),
    )
    .await;
    say.send(click("ordinary", 2)).unwrap();
    assert!(
        matches!(next_client(&mut client).await,Ok(GatewayMsg::Action{action_id,..}) if action_id=="ordinary")
    );
    client.close(None).await.unwrap();
}

#[tokio::test]
async fn only_the_current_voice_survives_repeated_interrupts() {
    use serde_json::json;
    let (url, mut seen, say, _) = fake_model().await;
    let mut client = collaboration_client(url, 0, 0, false).await;
    let typed = |n: u64| wire(json!({"type":"user_text","text":format!("test-{n}"),"ts_us":0}));
    let send_audio = |number: u32, id: Option<u64>| {
        let chunk = AudioChunk {
            seq: number,
            ts_us: 0,
            sample_rate: 24_000,
            channels: 1,
            samples: vec![777; 480],
        };
        let packet = match id {
            None => MediaPacket::AudioOut(chunk),
            Some(audio_epoch) => MediaPacket::TaggedAudioOut { audio_epoch, chunk },
        };
        say.send(Message::Binary(packet.encode().into())).unwrap();
    };
    client.send(typed(0)).await.unwrap();
    next_seen(&mut seen, |s| matches!(s, Seen::Text(_))).await;
    for id in 1..=3 {
        client.send(typed(id)).await.unwrap();
        next_seen(&mut seen, |s| matches!(s, Seen::Interrupt(n) if *n == id)).await;
        next_seen(&mut seen, |s| matches!(s, Seen::Text(_))).await;
        assert!(matches!(
            next_client(&mut client).await,
            Ok(GatewayMsg::Cancel { .. })
        ));
        // All of these arrive after the new input. Reopening the legacy
        // channel, even briefly, lets speech from the old answer through.
        // Request 1, then pairs of interrupt and request.
        let epoch = 2 * id + 1;
        send_audio(1, None);
        send_audio(2, Some(epoch - 2));
        send_audio(3, Some(epoch + 1));
        send_audio(4, None);
        send_audio(5, Some(epoch));
        assert!(matches!(next_client(&mut client).await,
            Err(MediaPacket::AudioOut(a)) if a.seq == 5 && a.samples == vec![777; 480]));
    }
    say.send(wire(json!({"type":"turn_done", "after_interrupt":3})))
        .unwrap();
    assert!(matches!(
        next_client(&mut client).await,
        Ok(GatewayMsg::TurnDone)
    ));
    // No active job or queued playback, so this turn needs no interrupt.
    tokio::time::sleep(Duration::from_millis(140)).await;
    client.send(typed(4)).await.unwrap();
    assert!(matches!(next_seen(&mut seen, |_| true).await, Seen::Text(t) if t == "test-4"));
    send_audio(6, Some(7));
    send_audio(7, Some(8));
    assert!(matches!(next_client(&mut client).await, Err(MediaPacket::AudioOut(a)) if a.seq == 7));
    client.close(None).await.unwrap();
}

#[tokio::test]
async fn late_final_transcript_cannot_clear_submission_risk_after_correction() {
    use serde_json::json;
    let (url, mut seen, say, _) = fake_model().await;
    let mut client = collaboration_client(url, 0, 0, false).await;
    let typed = |text: &str| wire(json!({"type":"user_text","text":text,"ts_us":0}));
    client.send(typed("提交申请")).await.unwrap();
    next_seen(&mut seen, |s| matches!(s, Seen::Text(t) if t == "提交申请")).await;
    client.send(typed("改用第二个地址")).await.unwrap();
    next_seen(&mut seen, |s| matches!(s, Seen::Interrupt(1))).await;
    next_seen(
        &mut seen,
        |s| matches!(s, Seen::Text(t) if t == "改用第二个地址"),
    )
    .await;
    assert!(matches!(
        next_client(&mut client).await,
        Ok(GatewayMsg::Cancel { reason, .. }) if reason == "new_user_text"
    ));

    // Transcripts have no generation. Even a late slash command is not a typed reset.
    for text in ["打开首页", "/reset"] {
        say.send(wire(
            json!({"type":"user_transcript","text":text,"is_final":true}),
        ))
        .unwrap();
        assert_eq!(
            next_client(&mut client).await.unwrap(),
            GatewayMsg::UserTranscript {
                text: text.into(),
                is_final: true
            }
        );
    }
    say.send(wire(
        json!({"type":"intent","intent":"navigate","after_interrupt":1}),
    ))
    .unwrap();
    say.send(wire(json!({
        "type":"action","action_id":"submit","after_interrupt":1,
        "action":{"type":"click","at":{"x":10,"y":10}}
    })))
    .unwrap();
    assert!(matches!(
        next_client(&mut client).await,
        Ok(GatewayMsg::ConfirmAction { action_id, action: Action::Click { .. }, reason })
            if action_id == "submit" && reason.contains("submit")
    ));
    client
        .send(wire(
            json!({"type":"confirm_reply","action_id":"submit","approved":false}),
        ))
        .await
        .unwrap();
    assert!(matches!(
        next_seen(&mut seen, |_| true).await,
        Seen::Result(r) if r.action_id == "submit" && r.status == ActionStatus::Blocked
    ));
    client.close(None).await.unwrap();
}

#[tokio::test]
async fn natural_language_guidance_blocks_uncooperative_workspace_writes_and_clicks() {
    use serde_json::json;
    let (url, mut seen, say, _) = fake_model().await;
    let mut client = collaboration_client(url, 0, 0, false).await;
    let typed = |text: &str| wire(json!({"type":"user_text","text":text,"ts_us":0}));
    let navigate = || wire(json!({"type":"intent","intent":"navigate","after_interrupt":0}));
    let write = |id: &str| {
        wire(json!({
            "type":"workspace_call","req_id":id,"name":"write","after_interrupt":0,
            "args":{"path":"notes.txt","content":"draft"}
        }))
    };
    client
        .send(wire(json!({"type":"workspace_tools","tools":["write"]})))
        .await
        .unwrap();
    let request = "只告诉我保存按钮在哪里，不要操作";
    client.send(typed(request)).await.unwrap();
    next_seen(&mut seen, |s| matches!(s, Seen::Text(t) if t == request)).await;

    say.send(navigate()).unwrap();
    say.send(write("denied")).unwrap();
    say.send(navigate()).unwrap();
    say.send(wire(json!({
        "type":"action","action_id":"click","after_interrupt":0,
        "action":{"type":"click","at":{"x":10,"y":10}}
    })))
    .unwrap();
    // The annotation must be the first client event, with neither a tool nor an action before it.
    say.send(wire(json!({
        "type":"annotation","after_interrupt":0,
        "annotation":{"kind":"point","points":[{"x":10,"y":10}]}
    })))
    .unwrap();
    assert!(matches!(
        next_client(&mut client).await,
        Ok(GatewayMsg::Annotation { annotation }) if annotation.points == [Point::new(10, 10)]
    ));
    assert!(matches!(
        next_seen(&mut seen, |_| true).await,
        Seen::WorkspaceDenied
    ));
    assert!(matches!(
        next_seen(&mut seen, |_| true).await,
        Seen::Result(r) if r.action_id == "click" && r.status == ActionStatus::Blocked
    ));

    // The same advertised tool is available to the next ordinary turn.
    say.send(wire(json!({"type":"turn_done","after_interrupt":0})))
        .unwrap();
    assert_eq!(
        next_client(&mut client).await.unwrap(),
        GatewayMsg::TurnDone
    );
    client.send(typed("保存草稿")).await.unwrap();
    next_seen(&mut seen, |s| matches!(s, Seen::Text(t) if t == "保存草稿")).await;
    say.send(write("ordinary")).unwrap();
    assert!(matches!(
        next_client(&mut client).await,
        Ok(GatewayMsg::WorkspaceCall { req_id, name, .. }) if req_id == "ordinary" && name == "write"
    ));
    client.close(None).await.unwrap();
}

#[tokio::test]
async fn desktop_delivery_receipts_are_ordered_before_pause_and_exclude_dropped_text() {
    use serde_json::json;
    let (url, mut seen, say, _) = fake_model().await;
    let mut client = collaboration_client(url, 0, 200, false).await;
    let submitted =
        |text: &str, id: u64| wire(json!({"type":"user_text","text":text,"ts_us":0,"receipt":id}));
    let accepted = |id: u64| json!({"type":"text_accepted","receipt":id});
    assert!(matches!(
        next_client(&mut client).await,
        Ok(GatewayMsg::TokenUsage { .. })
    ));
    assert!(matches!(
        next_client(&mut client).await,
        Ok(GatewayMsg::Usage { paused: false, .. })
    ));
    for (receipt, text) in [
        (9, "请清除标注。"),
        (10, "clear the annotations"),
        (11, "/clear"),
    ] {
        client.send(submitted(text, receipt)).await.unwrap();
    }
    client
        .send(submitted("look at the new sheet", 12))
        .await
        .unwrap();
    for receipt in 9..=11 {
        assert_eq!(
            serde_json::to_value(next_client(&mut client).await.unwrap()).unwrap(),
            accepted(receipt)
        );
        assert!(
            matches!(next_client(&mut client).await, Ok(GatewayMsg::Annotation { annotation }) if annotation.kind==AnnotationKind::Clear)
        );
    }
    // An idle clear must not close the stop controls for the queued question.
    assert_eq!(
        serde_json::to_value(next_client(&mut client).await.unwrap()).unwrap(),
        accepted(12)
    );
    next_seen(
        &mut seen,
        |s| matches!(s,Seen::Text(t) if t=="look at the new sheet"),
    )
    .await;
    say.send(wire(json!({"type":"token_usage","tokens":200})))
        .unwrap();
    assert!(matches!(
        next_client(&mut client).await,
        Ok(GatewayMsg::TokenUsage { tokens: 200, .. })
    ));
    assert!(
        matches!(next_client(&mut client).await, Ok(GatewayMsg::Cancel{reason,..}) if reason=="budget")
    );
    assert!(matches!(
        next_client(&mut client).await,
        Ok(GatewayMsg::Usage { paused: true, .. })
    ));
    client.send(submitted("different sheet", 13)).await.unwrap();
    client
        .send(wire(json!({"type":"ping","ts_us":81})))
        .await
        .unwrap();
    assert_eq!(
        next_client(&mut client).await,
        Ok(GatewayMsg::Pong { ts_us: 81 })
    );
    client.close(None).await.unwrap();
}

#[tokio::test]
async fn budget_requires_explicit_resume_and_rejects_stale_work() {
    use serde_json::json;
    let (url, mut seen, say, _) = fake_model().await;
    let mut client = collaboration_client(url, 2, 0, false).await;
    assert!(matches!(
        next_client(&mut client).await,
        Ok(GatewayMsg::Usage { paused: false, .. })
    ));
    let typed = |text: &str| wire(json!({"type":"user_text","text":text,"ts_us":0}));
    client.send(typed("long task")).await.unwrap();
    next_seen(&mut seen, |s| matches!(s,Seen::Text(t) if t=="long task")).await;
    assert!(
        matches!(next_client(&mut client).await,Ok(GatewayMsg::Cancel{reason,..}) if reason=="budget")
    );
    assert!(matches!(
        next_client(&mut client).await,
        Ok(GatewayMsg::Usage {
            paused: true,
            budget_s: 2,
            ..
        })
    ));
    next_seen(&mut seen, |s| matches!(s, Seen::Interrupt(1))).await;
    client.send(typed("continue_budget")).await.unwrap();
    client
        .send(Message::Binary(
            MediaPacket::Video(VideoFrame {
                seq: 2,
                ts_us: 0,
                width: 100,
                height: 100,
                jpeg: vec![1],
            })
            .encode()
            .into(),
        ))
        .await
        .unwrap();
    client
        .send(wire(json!({"type":"ping","ts_us":1234})))
        .await
        .unwrap();
    assert!(matches!(
        next_client(&mut client).await,
        Ok(GatewayMsg::Pong { ts_us: 1234 })
    ));
    client
        .send(wire(json!({"type":"continue_budget"})))
        .await
        .unwrap();
    assert!(matches!(
        next_client(&mut client).await,
        Ok(GatewayMsg::Usage {
            paused: false,
            budget_s: 4,
            ..
        })
    ));
    assert!(matches!(next_seen(&mut seen, |_| true).await, Seen::Resume));
    say.send(wire(
        json!({"type":"action","action_id":"late","action":{"type":"click"},"after_interrupt":0}),
    ))
    .unwrap();
    assert!(
        matches!(next_seen(&mut seen, |_|true).await,Seen::Result(r) if r.status==ActionStatus::Cancelled)
    );
    client.close(None).await.unwrap();
}

#[tokio::test]
async fn provider_tokens_pause_before_following_action_and_include_late_usage() {
    use serde_json::json;
    let (url, mut seen, say, _) = fake_model().await;
    let mut client = collaboration_client(url, 0, 200, false).await;
    let tokens = |tokens, budget_tokens| {
        Ok(GatewayMsg::TokenUsage {
            tokens,
            budget_tokens,
        })
    };
    assert_eq!(next_client(&mut client).await, tokens(0, 200));
    assert!(matches!(
        next_client(&mut client).await,
        Ok(GatewayMsg::Usage { paused: false, .. })
    ));
    client
        .send(wire(json!({"type":"user_text","text":"search","ts_us":0})))
        .await
        .unwrap();
    next_seen(&mut seen, |m| matches!(m, Seen::Text(_))).await;
    for n in [100, 120] {
        say.send(wire(json!({"type":"token_usage","tokens":n})))
            .unwrap();
    }
    say.send(wire(json!({"type":"action","action_id":"not-approved","action":{"type":"click","at":{"x":8,"y":9}},"after_interrupt":0}))).unwrap();
    say.send(wire(json!({"type":"token_usage","tokens":6})))
        .unwrap();
    assert_eq!(next_client(&mut client).await, tokens(100, 200));
    assert_eq!(next_client(&mut client).await, tokens(220, 200));
    assert!(matches!(
        next_client(&mut client).await,
        Ok(GatewayMsg::Cancel { .. })
    ));
    assert!(matches!(
        next_client(&mut client).await,
        Ok(GatewayMsg::Usage {
            paused: true,
            actions: 0,
            ..
        })
    ));
    assert_eq!(next_client(&mut client).await, tokens(226, 200));
    next_seen(&mut seen, |m| matches!(m, Seen::Interrupt(1))).await;
    client
        .send(wire(json!({"type":"continue_budget"})))
        .await
        .unwrap();
    assert_eq!(next_client(&mut client).await, tokens(226, 426));
    assert!(matches!(
        next_client(&mut client).await,
        Ok(GatewayMsg::Usage {
            paused: false,
            actions: 0,
            ..
        })
    ));
    next_seen(&mut seen, |m| matches!(m, Seen::Resume)).await;
    client.close(None).await.unwrap();
}

#[tokio::test]
async fn token_charge_before_a_final_answer_preserves_it_once_without_resuming_the_finished_turn() {
    use serde_json::json;
    let (url, mut seen, say, _) = fake_model().await;
    let mut client = collaboration_client(url, 0, 10, false).await;
    assert!(matches!(
        next_client(&mut client).await,
        Ok(GatewayMsg::TokenUsage { tokens: 0, .. })
    ));
    assert!(matches!(
        next_client(&mut client).await,
        Ok(GatewayMsg::Usage { paused: false, .. })
    ));
    let typed = |text: &str| wire(json!({"type":"user_text","text":text,"ts_us":0}));
    client.send(typed("read label")).await.unwrap();
    next_seen(&mut seen, |s| matches!(s, Seen::Text(_))).await;
    for event in [
        json!({"type":"token_usage","tokens":11}),
        json!({"type":"text","text":"incomplete","is_final":false}),
        json!({"type":"text","text":"the label is Save","is_final":true}),
        json!({"type":"text","text":"unexpected additional output","is_final":true}),
        json!({"type":"turn_done","after_interrupt":0}),
        json!({"type":"text","text":"another turn","is_final":true}),
        json!({"type":"token_usage","tokens":1}),
    ] {
        say.send(wire(event)).unwrap();
    }
    assert!(matches!(
        next_client(&mut client).await,
        Ok(GatewayMsg::TokenUsage { tokens: 11, .. })
    ));
    assert!(
        matches!(next_client(&mut client).await, Ok(GatewayMsg::Cancel {reason, ..}) if reason == "budget")
    );
    assert!(matches!(
        next_client(&mut client).await,
        Ok(GatewayMsg::Usage { paused: true, .. })
    ));
    assert_eq!(
        next_client(&mut client).await.unwrap(),
        GatewayMsg::AssistantText {
            text: "the label is Save".into(),
            is_final: true
        }
    );
    assert_eq!(
        next_client(&mut client).await.unwrap(),
        GatewayMsg::TurnDone
    );
    assert!(matches!(
        next_client(&mut client).await,
        Ok(GatewayMsg::TokenUsage { tokens: 12, .. })
    ));
    next_seen(&mut seen, |s| matches!(s, Seen::Interrupt(1))).await;
    client.send(typed("/teach")).await.unwrap();
    client
        .send(wire(json!({"type":"continue_budget"})))
        .await
        .unwrap();
    assert!(matches!(
        next_client(&mut client).await,
        Ok(GatewayMsg::TokenUsage {
            tokens: 12,
            budget_tokens: 22
        })
    ));
    assert!(matches!(
        next_client(&mut client).await,
        Ok(GatewayMsg::Usage { paused: false, .. })
    ));
    client.send(typed("next task")).await.unwrap();
    assert!(matches!(next_seen(&mut seen, |_|true).await, Seen::Text(t) if t=="next task"));
    client.close(None).await.unwrap();
}

#[tokio::test]
async fn optional_checkpoint_resumes_without_granting_an_extra_allowance() {
    use serde_json::json;
    let (url, mut seen, say, _) = fake_model().await;
    let mut c = collaboration_client(url, 0, 100, true).await;
    assert!(matches!(
        next_client(&mut c).await,
        Ok(GatewayMsg::TokenUsage { tokens: 0, .. })
    ));
    assert!(matches!(
        next_client(&mut c).await,
        Ok(GatewayMsg::Usage { paused: false, .. })
    ));
    c.send(wire(
        json!({"type":"user_text","text":"read file","ts_us":0}),
    ))
    .await
    .unwrap();
    next_seen(&mut seen, |m| matches!(m, Seen::Text(_))).await;
    say.send(wire(json!({"type":"token_usage","tokens":31})))
        .unwrap();
    assert!(matches!(
        next_client(&mut c).await,
        Ok(GatewayMsg::TokenUsage { tokens: 31, .. })
    ));
    assert!(matches!(
        next_client(&mut c).await,
        Ok(GatewayMsg::Usage { paused: false, .. })
    ));
    assert_eq!(
        next_client(&mut c).await.unwrap(),
        GatewayMsg::BudgetNotice {
            tokens: true,
            percent: 30
        }
    );
    for (delta, total, limit, revision) in [(20, 51, 100, 1), (52, 103, 203, 2)] {
        say.send(wire(json!({"type":"token_usage","tokens":delta})))
            .unwrap();
        assert_eq!(
            next_client(&mut c).await.unwrap(),
            GatewayMsg::TokenUsage {
                tokens: total,
                budget_tokens: 100
            }
        );
        assert!(
            matches!(next_client(&mut c).await, Ok(GatewayMsg::Cancel{reason,..}) if reason=="budget")
        );
        assert!(matches!(
            next_client(&mut c).await,
            Ok(GatewayMsg::Usage { paused: true, .. })
        ));
        assert!(matches!(next_seen(&mut seen, |_|true).await,Seen::Interrupt(id) if id==revision));
        c.send(wire(json!({"type":"continue_budget"})))
            .await
            .unwrap();
        assert_eq!(
            next_client(&mut c).await.unwrap(),
            GatewayMsg::TokenUsage {
                tokens: total,
                budget_tokens: limit
            }
        );
        assert!(matches!(
            next_client(&mut c).await,
            Ok(GatewayMsg::Usage { paused: false, .. })
        ));
        assert!(matches!(next_seen(&mut seen, |_| true).await, Seen::Resume));
    }
    c.close(None).await.unwrap();
}

#[tokio::test]
async fn caption_color_requests_change_only_the_subtitles_and_cannot_dispatch_a_click() {
    use serde_json::json;
    let (url, mut seen, say, _) = fake_model().await;
    let mut c = collaboration_client(url, 0, 0, false).await;
    next_seen(&mut seen, |m| matches!(m, Seen::Start(_))).await;
    let typed = |text: &str| wire(json!({"type":"user_text","text":text,"ts_us":0}));
    for (text, fg, bg) in [
        ("把字幕背景改成蓝色", Some([255; 3]), Some([0, 0, 255])),
        ("/caption reset", None, None),
    ] {
        c.send(typed(text)).await.unwrap();
        assert_eq!(
            next_client(&mut c).await.unwrap(),
            GatewayMsg::CaptionStyle {
                text_color: fg,
                background: bg
            }
        );
        assert!(matches!(
            next_client(&mut c).await,
            Ok(GatewayMsg::AssistantText { is_final: true, .. })
        ));
        assert_eq!(next_client(&mut c).await.unwrap(), GatewayMsg::TurnDone);
    }
    // No typed colour command was forwarded to the model.
    c.send(typed("read title")).await.unwrap();
    assert!(matches!(next_seen(&mut seen, |_|true).await,Seen::Text(text) if text=="read title"));
    say.send(wire(json!({"type":"turn_done","after_interrupt":0})))
        .unwrap();
    assert_eq!(next_client(&mut c).await.unwrap(), GatewayMsg::TurnDone);
    for seq in 0..80 {
        let amp = if (20..40).contains(&seq) { 3000 } else { 30 };
        let a = AudioChunk {
            seq,
            ts_us: seq as u64 * 20000,
            sample_rate: 16000,
            channels: 1,
            samples: (0..320)
                .map(|i| if (i / 8) % 2 == 0 { amp } else { -amp })
                .collect(),
        };
        c.send(Message::Binary(MediaPacket::AudioIn(a).encode().into()))
            .await
            .unwrap();
    }
    next_seen(&mut seen, |m| matches!(m, Seen::SpeechEnd)).await;
    for speech in [true, false] {
        assert!(
            matches!(next_client(&mut c).await,Ok(GatewayMsg::Vad{speaking,..}) if speaking==speech)
        );
    }
    say.send(wire(
        json!({"type":"user_transcript","text":"make captions red","is_final":true}),
    ))
    .unwrap();
    say.send(wire(json!({"type":"action","action_id":"late-click","action":{"type":"click","at":{"x":8,"y":9}},"after_interrupt":0}))).unwrap();
    assert!(matches!(
        next_client(&mut c).await,
        Ok(GatewayMsg::UserTranscript { .. })
    ));
    assert!(matches!(
        next_client(&mut c).await,
        Ok(GatewayMsg::Cancel { .. })
    ));
    assert_eq!(
        next_client(&mut c).await.unwrap(),
        GatewayMsg::CaptionStyle {
            text_color: Some([255, 0, 0]),
            background: Some([0; 3])
        }
    );
    assert!(matches!(
        next_client(&mut c).await,
        Ok(GatewayMsg::AssistantText { is_final: true, .. })
    ));
    assert_eq!(next_client(&mut c).await.unwrap(), GatewayMsg::TurnDone);
    assert!(
        matches!(next_seen(&mut seen, |s|matches!(s,Seen::Result(_))).await,Seen::Result(r) if r.status==ActionStatus::Cancelled)
    );
    c.close(None).await.unwrap();
}
