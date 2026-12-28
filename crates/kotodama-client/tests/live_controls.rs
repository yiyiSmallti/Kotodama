//! Mac live controls over loopback. No native features, settings, recording,
//! model service or hardware. From the repository root:
//! cargo test --offline --manifest-path crates/*client/Cargo.toml --test live_controls -- live_controls_

use std::sync::{mpsc as sync, Arc};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use kotodama_client::audio::{CHUNK_SAMPLES, SAMPLE_RATE};
use kotodama_client::capture::{microphone_channel, MicSender, SyntheticScreen};
use kotodama_client::input::DryRunDriver;
use kotodama_client::playback::{self, Outlet};
use kotodama_client::watch::Watch;
use kotodama_client::{run, ClientConfig, ClientIo, UserInput};
use kotodama_gateway::{run_session, BackendConfig, MockConfig, SessionConfig};
use kotodama_proto::app::Command;
use kotodama_proto::{
    Action, ActionResult, ActionStatus, AudioChunk, ClientMsg, GatewayMsg, MediaPacket,
    MouseButton, Point, PROTOCOL_VERSION,
};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, watch};
use tokio::time::timeout;
use tokio_tungstenite::{accept_async, tungstenite::Message, WebSocketStream};

// Exercise the CLI's real JSON command adapter without starting main or probing permissions.
#[path = "../src/app.rs"]
#[allow(dead_code)]
mod app;

const LIMIT: Duration = Duration::from_secs(8);
type Socket = WebSocketStream<TcpStream>;

struct Display {
    click: mpsc::UnboundedSender<sync::Sender<()>>,
    results: mpsc::UnboundedSender<ActionResult>,
    mic: watch::Sender<(bool, bool)>,
    speaker: watch::Sender<(bool, bool)>,
}

impl Watch for Display {
    // Hold the dry-run executor immediately before injection, independently
    // of how quickly the model, network and test runner are scheduled.
    fn make_way(&self, _: Point) -> bool {
        let (tx, rx) = sync::channel();
        self.click.send(tx).is_ok() && rx.recv_timeout(LIMIT).is_ok()
    }

    fn result(&self, result: &ActionResult) {
        let _ = self.results.send(result.clone());
    }

    fn microphone(&self, available: bool, on: bool) {
        self.mic.send_replace((available, on));
    }

    fn speaker(&self, available: bool, on: bool) {
        self.speaker.send_replace((available, on));
    }
}

struct Desktop {
    user: mpsc::Sender<UserInput>,
    events: mpsc::UnboundedReceiver<GatewayMsg>,
    click: mpsc::UnboundedReceiver<sync::Sender<()>>,
    results: mpsc::UnboundedReceiver<ActionResult>,
    mic: MicSender,
    outlet: Outlet,
    input: watch::Receiver<(bool, bool)>,
    output: watch::Receiver<(bool, bool)>,
    task: tokio::task::JoinHandle<anyhow::Result<()>>,
}

impl Desktop {
    async fn connect() -> (Self, Socket) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let cfg = ClientConfig {
            gateway_url: format!("ws://{}", listener.local_addr().unwrap()),
            platform: "macos".into(),
            kill_switch: false,
            ..Default::default()
        };
        let (user, commands) = mpsc::channel(8);
        let (tx, events) = mpsc::unbounded_channel();
        let (click_tx, click) = mpsc::unbounded_channel();
        let (result_tx, results) = mpsc::unbounded_channel();
        let (mic_tx, input) = watch::channel((false, false));
        let (speaker, output) = watch::channel((false, false));
        let display = app::App {
            island: Arc::new(Display {
                click: click_tx,
                results: result_tx,
                mic: mic_tx,
                speaker,
            }),
            events: Default::default(),
        };
        let (mic, mut live_mic) = microphone_channel(16);
        mic.opened();
        display.bind_mic(&mut live_mic);
        let (player, mut outlet) = playback::pair();
        outlet.open(SAMPLE_RATE);
        let io = ClientIo {
            live_mic: Some(live_mic),
            player: Some(player),
            watch: Arc::new(display),
            ..ClientIo::new(commands, tx)
        };
        let task = tokio::spawn(run(
            cfg,
            Box::new(SyntheticScreen::new(320, 180)),
            Box::new(|| Ok(Box::new(DryRunDriver::default()))),
            io,
        ));
        let (tcp, _) = listener.accept().await.unwrap();
        tcp.set_nodelay(true).unwrap();
        let ws = accept_async(tcp).await.unwrap();
        assert_eq!(*input.borrow(), (true, true));
        assert_eq!(*output.borrow(), (true, true));
        (
            Self {
                user,
                events,
                click,
                results,
                mic,
                outlet,
                input,
                output,
                task,
            },
            ws,
        )
    }

    async fn command(&self, cmd: Command) {
        let line = serde_json::to_vec(&cmd).unwrap();
        let input = app::input(&line)
            .unwrap()
            .expect("unrecognized CLI command");
        self.user.send(input).await.unwrap();
    }

    async fn listen(&mut self, on: bool) {
        self.command(Command::Listen { on }).await;
        self.input
            .wait_for(|&state| state == (true, on))
            .await
            .unwrap();
    }

    async fn speaker(&mut self, on: bool) {
        self.command(Command::Speaker { on }).await;
        self.output
            .wait_for(|&state| state == (true, on))
            .await
            .unwrap();
    }

    async fn quit(self) {
        self.command(Command::Quit).await;
        self.task.await.unwrap().unwrap();
    }
}

#[tokio::test]
async fn live_controls_preserve_in_flight_and_following_actions() {
    timeout(LIMIT, async {
        let (mut d, ws) = Desktop::connect().await;
        let config = SessionConfig::new(BackendConfig::Mock(MockConfig::default()));
        let gateway = tokio::spawn(run_session(ws, config, "controls".into()));
        assert!(matches!(
            d.events.recv().await,
            Some(GatewayMsg::Welcome {
                audio_routes: true,
                ..
            })
        ));
        d.command(Command::Say {
            text: "click 12 14; move 30 31; say finished".into(),
        })
        .await;
        let release = d.click.recv().await.unwrap();
        d.listen(false).await;
        d.speaker(false).await;
        d.speaker(true).await;
        assert_eq!(*d.input.borrow(), (true, false));
        release.send(()).unwrap();

        // TurnDone alone can precede the executor's last receipt.
        let mut actions = vec![];
        let mut finished = false;
        loop {
            match d.events.recv().await.unwrap() {
                GatewayMsg::Action { action_id, .. } => actions.push(action_id),
                GatewayMsg::AssistantText {
                    text,
                    is_final: true,
                } => {
                    assert_eq!(text, "finished");
                    finished = true;
                }
                GatewayMsg::TurnDone => break,
                GatewayMsg::Usage { .. } | GatewayMsg::Pong { .. } => {}
                other => panic!("unexpected gateway event: {other:?}"),
            }
        }
        assert!(finished);
        assert_eq!(actions.len(), 2);
        for id in actions {
            let result = d.results.recv().await.unwrap();
            assert_eq!(result.action_id, id);
            assert_eq!(result.status, ActionStatus::Done, "{result:?}");
        }
        d.quit().await;
        assert_eq!(gateway.await.unwrap().unwrap().interrupts, 0);
    })
    .await
    .expect("live controls stalled the mock task");
}

// Ignore only keepalives and synthetic video. An extra Stop, route update,
// or even a silent PCM packet while capture is off must fail the next check.
enum Uplink {
    Control(ClientMsg),
    Audio(Vec<i16>),
}

async fn next(ws: &mut Socket) -> Uplink {
    loop {
        match ws.next().await.unwrap().unwrap() {
            Message::Text(text) => match serde_json::from_str(&text).unwrap() {
                ClientMsg::Ping { .. } => {}
                msg => return Uplink::Control(msg),
            },
            Message::Binary(bytes) => match MediaPacket::decode(&bytes).unwrap() {
                MediaPacket::Video(_) => {}
                MediaPacket::AudioIn(a) => return Uplink::Audio(a.samples),
                other => panic!("unexpected packet: {other:?}"),
            },
            other => panic!("unexpected message: {other:?}"),
        }
    }
}

async fn control(ws: &mut Socket) -> ClientMsg {
    match next(ws).await {
        Uplink::Control(msg) => msg,
        Uplink::Audio(samples) => {
            panic!("unexpected microphone packet ({} samples)", samples.len())
        }
    }
}

async fn microphone(ws: &mut Socket, mic: &MicSender, sample: i16) {
    mic.send(mic.epoch(), vec![sample; CHUNK_SAMPLES]);
    match next(ws).await {
        Uplink::Audio(samples) => assert_eq!(samples, vec![sample; CHUNK_SAMPLES]),
        Uplink::Control(msg) => panic!("expected live microphone PCM, got {msg:?}"),
    }
}

async fn send(ws: &mut Socket, msg: &GatewayMsg) {
    ws.send(Message::Text(serde_json::to_string(msg).unwrap().into()))
        .await
        .unwrap();
}

async fn deliver(ws: &mut Socket, d: &mut Desktop, msg: GatewayMsg) {
    send(ws, &msg).await;
    assert_eq!(d.events.recv().await.unwrap(), msg);
}

async fn speech(ws: &mut Socket, d: &mut Desktop, seq: u32, sample: i16) {
    let packet = MediaPacket::AudioOut(AudioChunk {
        seq,
        ts_us: seq as u64 * 200_000,
        sample_rate: SAMPLE_RATE,
        channels: 1,
        samples: vec![sample; CHUNK_SAMPLES * 10],
    });
    ws.send(Message::Binary(packet.encode().into()))
        .await
        .unwrap();
    // Pong shares the ordered WebSocket reader with PCM, unlike a timer.
    deliver(ws, d, GatewayMsg::Pong { ts_us: seq.into() }).await;
}

fn silent(outlet: &mut Outlet) {
    let mut buf = [1.0; CHUNK_SAMPLES * 12];
    assert_eq!(outlet.pull(&mut buf), (0.0, false));
    assert!(buf.iter().all(|&x| x == 0.0), "leaked or replayed speech");
}

async fn peer() -> (Desktop, Socket) {
    let (mut d, mut ws) = Desktop::connect().await;
    assert!(matches!(
        control(&mut ws).await,
        ClientMsg::Hello {
            audio_routes: true,
            voice_replies: true,
            ..
        }
    ));
    deliver(
        &mut ws,
        &mut d,
        GatewayMsg::Welcome {
            protocol: PROTOCOL_VERSION,
            session_id: "pcm".into(),
            audio_routes: true,
            strict_frame: false,
        },
    )
    .await;
    (d, ws)
}

fn input(on: bool) -> ClientMsg {
    ClientMsg::AudioRoute {
        input: Some(on),
        output: None,
    }
}

fn output(on: bool) -> ClientMsg {
    ClientMsg::AudioRoute {
        input: None,
        output: Some(on),
    }
}

#[tokio::test]
async fn live_controls_isolate_pcm_across_mute_and_recovery() {
    timeout(LIMIT, async {
        let (mut d, mut ws) = peer().await;
        let before = d.mic.epoch();
        microphone(&mut ws, &d.mic, 1234).await;
        d.command(Command::Say {
            text: "read the status".into(),
        })
        .await;
        assert!(matches!(control(&mut ws).await, ClientMsg::UserText { .. }));
        d.listen(false).await;
        assert_eq!(control(&mut ws).await, input(false));
        let muted = d.mic.epoch();
        d.mic.send(before, vec![9000; CHUNK_SAMPLES]);
        d.mic.send(muted, vec![8000; CHUNK_SAMPLES]);

        // Muting capture leaves playback audible. Keep most of it queued.
        speech(&mut ws, &mut d, 1, 12000).await;
        let mut out = [0.0; CHUNK_SAMPLES];
        d.outlet.pull(&mut out);
        assert!(out[CHUNK_SAMPLES - 1] > 0.25);
        d.speaker(false).await;
        assert_eq!(control(&mut ws).await, output(false));
        silent(&mut d.outlet);
        speech(&mut ws, &mut d, 2, 12000).await;
        silent(&mut d.outlet);

        d.listen(true).await;
        assert_eq!(control(&mut ws).await, input(true));
        assert_eq!(*d.output.borrow(), (true, false));
        d.mic.send(before, vec![9000; CHUNK_SAMPLES]);
        d.mic.send(muted, vec![8000; CHUNK_SAMPLES]);
        microphone(&mut ws, &d.mic, 2345).await;
        d.speaker(true).await;
        assert_eq!(control(&mut ws).await, output(true));
        speech(&mut ws, &mut d, 3, 12000).await;
        silent(&mut d.outlet);
        send(&mut ws, &GatewayMsg::AudioRouteAck).await;
        speech(&mut ws, &mut d, 4, 12000).await;
        silent(&mut d.outlet);
        deliver(&mut ws, &mut d, GatewayMsg::TurnDone).await;

        // A fresh request clears the interrupted-reply state. The separate
        // acknowledgement must still keep old, in-flight audio off the card.
        d.speaker(false).await;
        assert_eq!(control(&mut ws).await, output(false));
        microphone(&mut ws, &d.mic, 3456).await;
        d.speaker(true).await;
        assert_eq!(control(&mut ws).await, output(true));
        d.command(Command::Say {
            text: "next request".into(),
        })
        .await;
        assert!(matches!(control(&mut ws).await, ClientMsg::UserText { .. }));
        speech(&mut ws, &mut d, 5, 12000).await;
        silent(&mut d.outlet);
        send(&mut ws, &GatewayMsg::AudioRouteAck).await;
        speech(&mut ws, &mut d, 6, -12000).await;
        d.outlet.pull(&mut out);
        assert!(out.iter().all(|&x| x <= 0.0) && out[CHUNK_SAMPLES - 1] < -0.25);

        d.quit().await;
    })
    .await
    .expect("audio control or PCM did not arrive");
}

#[tokio::test]
async fn live_controls_stop_cancels_running_and_queued_work_while_muted() {
    timeout(LIMIT, async {
        let (mut d, mut ws) = peer().await;
        // Withhold both AudioRouteAck and Cancel. Stop must work locally
        // even while the gateway is still processing the output change.
        let action = |id: &str, action| GatewayMsg::Action {
            action_id: id.into(),
            action,
            strict_frame: false,
            frame_seq: None,
            crop: None,
        };
        let click = Action::Click {
            at: Some(Point::new(12, 14)),
            button: MouseButton::Left,
            count: 1,
            modifiers: vec![],
        };
        deliver(&mut ws, &mut d, action("running", click)).await;
        let release = d.click.recv().await.unwrap();
        deliver(
            &mut ws,
            &mut d,
            action(
                "queued",
                Action::Wait {
                    duration_ms: 30_000,
                },
            ),
        )
        .await;
        d.listen(false).await;
        assert_eq!(control(&mut ws).await, input(false));
        d.speaker(false).await;
        assert_eq!(control(&mut ws).await, output(false));
        d.command(Command::Stop).await;
        assert!(matches!(
            control(&mut ws).await,
            ClientMsg::Stop { reason: None, .. }
        ));
        release.send(()).unwrap();
        for id in ["running", "queued"] {
            let ClientMsg::ActionResult(r) = control(&mut ws).await else {
                panic!("missing cancellation for {id}")
            };
            assert_eq!(r.action_id, id);
            assert_eq!(r.status, ActionStatus::Cancelled);
        }
        d.quit().await;
    })
    .await
    .expect("local stop waited for the gateway");
}
