//! A loopback gateway talking to the real client and the app's JSON subprocess.

use std::io::{BufRead, BufReader, Write};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use kotodama_client::audio::{CHUNK_SAMPLES, SAMPLE_RATE};
use kotodama_client::capture::{microphone_channel, MicReceiver, ScreenSource, SyntheticScreen};
use kotodama_client::input::{Dir, InputDriver};
use kotodama_client::playback::{self, Outlet};
use kotodama_client::takeover::{InputProbe, InputSample, ProbeFactory};
use kotodama_client::watch::Watch;
use kotodama_client::workspace::Workspace;
use kotodama_client::{run, ClientConfig, ClientIo, UserInput};
use kotodama_media::RawFrame;
use kotodama_proto::{
    Action, ActionSpeed, ActionStatus, Annotation, AnnotationKind, AudioChunk, ClientMsg,
    GatewayMsg, MediaPacket, ModelSpeed, MouseButton, Point, Rect, Size, PROTOCOL_VERSION,
    STOP_MUTED,
};
use serde_json::{json, Value};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, Notify};
use tokio::time::timeout;
use tokio_tungstenite::{tungstenite::Message, WebSocketStream};

const WAIT: Duration = Duration::from_secs(10);
type Ws = WebSocketStream<TcpStream>;

async fn send(ws: &mut Ws, msg: &GatewayMsg) {
    ws.send(Message::Text(serde_json::to_string(msg).unwrap().into()))
        .await
        .unwrap();
}

async fn control(ws: &mut Ws) -> ClientMsg {
    timeout(WAIT, async {
        loop {
            if let Message::Text(text) = ws.next().await.unwrap().unwrap() {
                let msg = serde_json::from_str(&text).unwrap();
                if !matches!(msg, ClientMsg::Ping { .. }) {
                    return msg;
                }
            }
        }
    })
    .await
    .expect("client control message")
}

async fn connect(listener: TcpListener, workspace: bool, routes: bool) -> Ws {
    let (tcp, _) = timeout(WAIT, listener.accept()).await.unwrap().unwrap();
    tcp.set_nodelay(true).unwrap();
    let mut ws = timeout(WAIT, tokio_tungstenite::accept_async(tcp))
        .await
        .unwrap()
        .unwrap();
    assert!(
        matches!(control(&mut ws).await, ClientMsg::Hello { audio_routes, .. }
        if !routes || audio_routes)
    );
    if workspace {
        assert!(
            matches!(control(&mut ws).await, ClientMsg::WorkspaceTools { tools }
            if tools.contains(&"write".into()))
        );
    }
    send(
        &mut ws,
        &GatewayMsg::Welcome {
            audio_routes: routes,
            strict_frame: false,
            protocol: PROTOCOL_VERSION,
            session_id: "local".into(),
        },
    )
    .await;
    ws
}

fn usage(paused: bool) -> GatewayMsg {
    GatewayMsg::Usage {
        elapsed_s: 60,
        budget_s: if paused { 60 } else { 120 },
        actions: 7,
        paused,
    }
}

fn action(id: &str, action: Action) -> GatewayMsg {
    GatewayMsg::Action {
        strict_frame: false,
        action_id: id.into(),
        action,
        frame_seq: None,
        crop: None,
    }
}

#[derive(Default)]
struct Display {
    marks: Mutex<Vec<Annotation>>,
    listening: Mutex<Vec<bool>>,
    speaker: Mutex<Vec<(bool, bool)>>,
    sent: AtomicUsize,
    thinking: AtomicBool,
    island: Mutex<Vec<&'static str>>,
    working: Mutex<Vec<bool>>,
}

impl Watch for Display {
    fn told(&self, msg: &GatewayMsg) {
        if matches!(msg, GatewayMsg::Cancel { .. } | GatewayMsg::TurnDone) {
            self.thinking.store(false, Ordering::SeqCst);
        }
        if let GatewayMsg::Annotation { annotation } = msg {
            self.marks.lock().unwrap().push(annotation.clone());
        }
    }

    fn listening(&self, on: bool) {
        self.listening.lock().unwrap().push(on);
    }

    fn speaker(&self, available: bool, on: bool) {
        self.speaker.lock().unwrap().push((available, on));
    }

    fn sent(&self) {
        self.thinking.store(true, Ordering::SeqCst);
        self.sent.fetch_add(1, Ordering::SeqCst);
    }

    fn island_stop(&self, muted: bool) {
        self.island
            .lock()
            .unwrap()
            .push(if muted { "muted" } else { "stopped" });
    }

    fn text_after_stop(&self) {
        self.island.lock().unwrap().push("followup");
    }

    fn working(&self, on: bool) {
        self.working.lock().unwrap().push(on);
    }
}

struct Screen {
    image: SyntheticScreen,
    captures: Arc<AtomicUsize>,
    delay: Option<DelayedFrame>,
}

struct DelayedFrame {
    started: tokio::sync::oneshot::Sender<()>,
    release: std::sync::mpsc::Receiver<()>,
}

impl ScreenSource for Screen {
    fn size(&self) -> Size {
        self.image.size()
    }

    fn capture(&mut self) -> anyhow::Result<RawFrame> {
        self.captures.fetch_add(1, Ordering::SeqCst);
        if let Some(delay) = self.delay.take() {
            let size = self.size();
            let old = RawFrame::solid(size.width, size.height, [255, 0, 0]);
            let _ = delay.started.send(());
            delay.release.recv_timeout(WAIT)?;
            return Ok(old);
        }
        self.image.capture()
    }
}

// Observe the actual driver boundary, including any unexpected mouse injections.
struct Input(mpsc::UnboundedSender<String>);

impl InputDriver for Input {
    fn move_to(&mut self, p: Point) -> anyhow::Result<()> {
        Ok(self.0.send(format!("move {p:?}"))?)
    }
    fn button(&mut self, b: MouseButton, d: Dir) -> anyhow::Result<()> {
        Ok(self.0.send(format!("button {b:?} {d:?}"))?)
    }
    fn scroll(&mut self, dx: i32, dy: i32) -> anyhow::Result<()> {
        Ok(self.0.send(format!("scroll {dx} {dy}"))?)
    }
    fn key(&mut self, k: &str, d: Dir) -> anyhow::Result<()> {
        Ok(self.0.send(format!("key {k} {d:?}"))?)
    }
    fn text(&mut self, s: &str) -> anyhow::Result<usize> {
        self.0.send(format!("text {s}"))?;
        Ok(s.chars().count())
    }
}

#[derive(Default)]
struct AudioSetup {
    pcm: bool,
    live: Option<MicReceiver>,
    no_speaker: bool,
    negotiate: bool,
}

struct Client {
    ws: Ws,
    user: mpsc::Sender<UserInput>,
    audio: mpsc::Sender<Vec<i16>>,
    outlet: Outlet,
    events: mpsc::UnboundedReceiver<GatewayMsg>,
    display: Arc<Display>,
    captures: Arc<AtomicUsize>,
    input: mpsc::UnboundedReceiver<String>,
    task: tokio::task::JoinHandle<anyhow::Result<()>>,
}

impl Client {
    async fn start() -> Self {
        Self::with(true, None).await
    }

    async fn with(mic: bool, root: Option<&std::path::Path>) -> Self {
        Self::session(
            AudioSetup {
                pcm: mic,
                ..Default::default()
            },
            root,
            None,
            None,
        )
        .await
    }

    async fn routed(audio: AudioSetup) -> Self {
        Self::session(
            AudioSetup {
                negotiate: true,
                ..audio
            },
            None,
            None,
            None,
        )
        .await
    }

    async fn session(
        sound: AudioSetup,
        root: Option<&std::path::Path>,
        delay: Option<DelayedFrame>,
        takeover_probe: Option<ProbeFactory>,
    ) -> Self {
        let workspace = root.map(|dir| {
            let mut tools = Workspace::new(dir, true, false).unwrap();
            tools.dry_run = true;
            tools
        });
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let (user, user_rx) = mpsc::channel(8);
        let (audio, audio_rx) = mpsc::channel(8);
        let (player, mut outlet) = playback::pair();
        outlet.open(SAMPLE_RATE);
        let (tx, events) = mpsc::unbounded_channel();
        let (driver, input) = mpsc::unbounded_channel();
        let display = Arc::new(Display::default());
        let captures = Arc::new(AtomicUsize::new(0));
        let task = tokio::spawn(run(
            ClientConfig {
                workspace,
                gateway_url: format!("ws://{}", listener.local_addr().unwrap()),
                max_edge: 160,
                max_fps: 20.0,
                idle_fps: 20.0,
                action_speed: ActionSpeed::Deliberate,
                ..Default::default()
            },
            Box::new(Screen {
                image: SyntheticScreen::new(320, 180),
                captures: captures.clone(),
                delay,
            }),
            Box::new(move || Ok(Box::new(Input(driver)))),
            ClientIo {
                audio: sound.pcm.then_some(audio_rx),
                live_mic: sound.live,
                player: (!sound.no_speaker).then_some(player),
                takeover_probe,
                watch: display.clone(),
                ..ClientIo::new(user_rx, tx)
            },
        ));
        let ws = connect(listener, root.is_some(), sound.negotiate).await;
        let mut c = Self {
            ws,
            user,
            audio,
            outlet,
            events,
            display,
            captures,
            input,
            task,
        };
        assert!(matches!(c.event().await, GatewayMsg::Welcome { .. }));
        c
    }

    async fn event(&mut self) -> GatewayMsg {
        timeout(WAIT, self.events.recv()).await.unwrap().unwrap()
    }

    async fn deliver(&mut self, msg: GatewayMsg) {
        send(&mut self.ws, &msg).await;
        assert_eq!(self.event().await, msg);
    }

    async fn text(&mut self, text: &str) {
        self.user.send(UserInput::Text(text.into())).await.unwrap();
        assert!(matches!(control(&mut self.ws).await,
            ClientMsg::UserText {text: got, ..} if got == text));
    }

    async fn cancel(&mut self, reason: &str) {
        self.deliver(GatewayMsg::Cancel {
            action_ids: vec![],
            reason: reason.into(),
        })
        .await;
    }

    async fn clear(&mut self, text: &str) {
        let working = self.display.working.lock().unwrap().clone();
        let sent = self.display.sent.load(Ordering::SeqCst);
        self.text(text).await;
        self.deliver(GatewayMsg::Annotation {
            annotation: Annotation::default(),
        })
        .await;
        assert_eq!(self.display.sent.load(Ordering::SeqCst), sent);
        assert_eq!(*self.display.working.lock().unwrap(), working);
    }

    async fn resume(&mut self) {
        self.user.send(UserInput::ContinueBudget).await.unwrap();
        assert_eq!(control(&mut self.ws).await, ClientMsg::ContinueBudget);
        self.deliver(usage(false)).await;
    }

    async fn quit(mut self) {
        self.user.send(UserInput::Quit).await.unwrap();
        timeout(WAIT, self.task).await.unwrap().unwrap().unwrap();
        if let Ok(input) = self.input.try_recv() {
            panic!("unexpected driver input: {input}");
        }
    }
}

#[tokio::test]
async fn annotations_reach_the_display_without_operating_the_mouse() {
    let mut c = Client::start().await;
    let point = Annotation {
        id: "save".into(),
        kind: AnnotationKind::Point,
        points: vec![Point::new(159, 89)],
        text: "保存".into(),
        color: "#16A085".into(),
        ttl_ms: 2500,
    };
    let clear = Annotation {
        id: point.id.clone(),
        ..Default::default()
    };
    c.deliver(GatewayMsg::Annotation {
        annotation: point.clone(),
    })
    .await;
    // Inside the synthetic screen, but just outside its 160x90 stream.
    send(
        &mut c.ws,
        &GatewayMsg::Annotation {
            annotation: Annotation {
                points: vec![Point::new(160, 89)],
                ..point.clone()
            },
        },
    )
    .await;
    c.deliver(GatewayMsg::Annotation {
        annotation: clear.clone(),
    })
    .await;
    assert_eq!(*c.display.marks.lock().unwrap(), [point, clear]);
    // Drain the executor before quitting, so shutdown cannot cancel and hide
    // a mouse action accidentally submitted for an annotation.
    c.deliver(action("fence", Action::Wait { duration_ms: 0 }))
        .await;
    assert!(
        matches!(control(&mut c.ws).await, ClientMsg::ActionResult(r)
        if r.action_id == "fence" && r.status == ActionStatus::Done)
    );
    c.quit().await;
}

fn tool(id: &str, name: &str) -> GatewayMsg {
    GatewayMsg::WorkspaceCall {
        req_id: id.into(),
        name: name.into(),
        args: if name == "write" {
            json!({"path":"dry-run.txt","content":"test"})
        } else {
            json!({})
        },
        after_interrupt: 1,
    }
}

fn review(id: &str) -> GatewayMsg {
    GatewayMsg::ConfirmAction {
        action_id: id.into(),
        action: Action::TypeText {
            text: "sample".into(),
        },
        reason: "review".into(),
    }
}

#[tokio::test]
async fn clear_only_erases_marks_and_preserves_approvals() {
    let dir = tempfile::tempdir().unwrap();
    let mut c = Client::with(false, Some(dir.path())).await;
    send(&mut c.ws, &tool("write1", "write")).await;
    c.deliver(GatewayMsg::Pong { ts_us: 1 }).await;
    c.clear("/clear").await;
    c.clear("请把屏幕上的标注清掉。").await;
    let caption = "把字幕背景改成蓝色";
    c.user
        .send(UserInput::Submit {
            text: caption.into(),
            receipt: 7,
        })
        .await
        .unwrap();
    assert!(matches!(control(&mut c.ws).await,
        ClientMsg::UserText { text, receipt: Some(7), .. } if text == caption));
    c.deliver(GatewayMsg::TextAccepted { receipt: 7 }).await;
    c.deliver(GatewayMsg::CaptionStyle {
        text_color: Some([255; 3]),
        background: Some([0, 0, 255]),
    })
    .await;
    c.deliver(GatewayMsg::AssistantText {
        text: "字幕配色已更新".into(),
        is_final: true,
    })
    .await;
    c.text("/caption reset").await;
    assert_eq!(c.display.sent.load(Ordering::SeqCst), 0);
    c.user
        .send(UserInput::WorkspaceReply {
            number: 1,
            approved: true,
        })
        .await
        .unwrap();
    assert_eq!(
        control(&mut c.ws).await,
        ClientMsg::WorkspaceResult {
            req_id: "write1".into(),
            result: json!({"dry_run":true}),
        }
    );
    c.deliver(review("pending")).await;
    c.clear("  /clear\n").await;
    c.clear("Please clear the annotations!").await;
    c.text("make captions red").await;
    c.user
        .send(UserInput::Confirm {
            action_id: "pending".into(),
            approved: false,
        })
        .await
        .unwrap();
    assert_eq!(
        control(&mut c.ws).await,
        ClientMsg::ConfirmReply {
            action_id: "pending".into(),
            approved: false,
        }
    );
    assert_eq!(c.display.sent.load(Ordering::SeqCst), 0);
    for text in [
        "/clear later",
        "click clear annotations",
        "make captions red and save",
    ] {
        c.text(text).await;
    }
    assert_eq!(c.display.sent.load(Ordering::SeqCst), 3);
    c.quit().await;
    assert!(!dir.path().join("dry-run.txt").exists());
}

#[tokio::test]
async fn budget_resume_keeps_workspace_available_without_enabling_the_microphone() {
    let dir = tempfile::tempdir().unwrap();
    for mic in [false, true] {
        let mut c = Client::with(mic, Some(dir.path())).await;
        c.deliver(usage(true)).await;
        c.resume().await;
        send(&mut c.ws, &tool("read1", "ls")).await;
        assert_eq!(
            control(&mut c.ws).await,
            ClientMsg::WorkspaceResult {
                req_id: "read1".into(),
                result: json!({"dry_run":true}),
            }
        );
        if mic {
            check_audio(&mut c, 0).await;
        }
        c.quit().await;
    }
}

#[tokio::test]
async fn island_input_marks_the_first_typed_turn_even_before_cancel_arrives() {
    for muted in [true, false] {
        let mut c = Client::with(true, None).await;
        c.user.send(UserInput::IslandStop { muted }).await.unwrap();
        let ClientMsg::Stop { reason, .. } = control(&mut c.ws).await else {
            panic!("missing stop");
        };
        assert_eq!(reason.as_deref(), muted.then_some(STOP_MUTED));
        let cause = if muted { "muted" } else { "stopped" };
        c.clear("/clear").await;
        c.clear("清除标注").await;
        c.text("make captions red").await;
        assert_eq!(*c.display.island.lock().unwrap(), [cause]);
        check_audio(&mut c, if muted { 0 } else { 1234 }).await;
        for prompt in ["new question", "correction"] {
            c.text(prompt).await;
            assert_eq!(*c.display.island.lock().unwrap(), [cause, "followup"]);
        }
        c.cancel(reason.as_deref().unwrap_or("user_stop")).await;
        assert!(
            c.display.thinking.load(Ordering::SeqCst),
            "the old cancel hid the new turn's stop control"
        );
        // The first question made the gateway busy. It interrupts that turn
        // before starting the correction, even with no model output yet.
        c.cancel("new_user_text").await;
        assert!(
            c.display.thinking.load(Ordering::SeqCst),
            "the correction lost its thinking indicator and stop control"
        );
        check_audio(&mut c, if muted { 0 } else { 1234 }).await;
        c.deliver(GatewayMsg::TurnDone).await;
        assert!(!c.display.thinking.load(Ordering::SeqCst));
        c.deliver(usage(true)).await;
        c.resume().await;
        assert_eq!(*c.display.island.lock().unwrap(), [cause, "followup"]);
        c.quit().await;
    }
}

#[tokio::test]
async fn a_second_stop_or_pause_disarms_the_deferred_thinking_indicator() {
    for reason in ["user_stop", STOP_MUTED, "budget"] {
        let mut c = Client::with(true, None).await;
        c.user.send(UserInput::Stop).await.unwrap();
        assert!(matches!(control(&mut c.ws).await, ClientMsg::Stop { .. }));
        c.text("question").await;
        c.text("correction").await;
        if reason == "budget" {
            c.cancel("budget").await;
            c.deliver(usage(true)).await;
        } else {
            c.user
                .send(UserInput::IslandStop {
                    muted: reason == STOP_MUTED,
                })
                .await
                .unwrap();
            assert!(matches!(control(&mut c.ws).await, ClientMsg::Stop { .. }));
        }
        c.cancel("user_stop").await;
        assert!(!c.display.thinking.load(Ordering::SeqCst));
        if reason == "budget" {
            c.resume().await;
            assert!(c.display.island.lock().unwrap().is_empty());
        } else {
            c.cancel("new_user_text").await;
            assert!(!c.display.thinking.load(Ordering::SeqCst));
            c.deliver(action(
                "late",
                Action::MouseMove {
                    to: Point::new(1, 1),
                },
            ))
            .await;
            assert!(matches!(control(&mut c.ws).await,
                ClientMsg::ActionResult(r) if r.action_id == "late" && r.status == ActionStatus::Cancelled));
            c.cancel(reason).await;
            assert!(!c.display.thinking.load(Ordering::SeqCst));
        }
        c.quit().await;
    }
}

#[tokio::test]
async fn changing_preferences_does_not_start_a_replacement_turn() {
    let mut c = Client::start().await;
    c.text("question").await;
    c.text("/teach").await;
    c.cancel("mode_change").await;
    assert!(!c.display.thinking.load(Ordering::SeqCst));
    c.quit().await;
}

#[tokio::test]
async fn muting_interrupts_the_turn_and_stop_preserves_the_mic_setting() {
    let dir = tempfile::tempdir().unwrap();
    let mut c = Client::with(true, Some(dir.path())).await;
    c.user.send(UserInput::Stop).await.unwrap();
    assert!(matches!(
        control(&mut c.ws).await,
        ClientMsg::Stop { reason: None, .. }
    ));
    check_audio(&mut c, 1234).await;
    c.user.send(UserInput::Listen(false)).await.unwrap();
    assert!(matches!(control(&mut c.ws).await,
        ClientMsg::Stop { reason: Some(reason), .. } if reason == STOP_MUTED));
    c.clear("/clear").await;
    send(&mut c.ws, &tool("late", "ls")).await;
    assert!(matches!(control(&mut c.ws).await,
        ClientMsg::WorkspaceResult { req_id, result } if req_id == "late" && result["error"].is_string()));
    c.user
        .send(UserInput::Text("list files".into()))
        .await
        .unwrap();
    assert!(matches!(
        control(&mut c.ws).await,
        ClientMsg::UserText { .. }
    ));
    send(&mut c.ws, &tool("typed", "ls")).await;
    assert!(matches!(control(&mut c.ws).await,
        ClientMsg::WorkspaceResult { req_id, result } if req_id == "typed" && result["dry_run"] == true));
    check_audio(&mut c, 0).await;
    assert!(matches!(
        timeout(WAIT, media(&mut c.ws)).await.unwrap(),
        MediaPacket::Video(_)
    ));
    c.user.send(UserInput::Stop).await.unwrap();
    assert!(matches!(
        control(&mut c.ws).await,
        ClientMsg::Stop { reason: None, .. }
    ));
    check_audio(&mut c, 0).await;
    assert_eq!(*c.display.listening.lock().unwrap(), [true, false]);
    c.quit().await;
}

#[tokio::test]
async fn stop_releases_a_held_key_and_cancels_the_queue_without_a_gateway_reply() {
    let mut c = Client::start().await;
    let hold = Action::HoldKey {
        combo: "a".into(),
        duration_ms: 30_000,
    };
    let queued = Action::MouseMove {
        to: Point::new(10, 20),
    };
    c.deliver(action("slow", hold)).await;
    c.deliver(action("queued", queued)).await;
    // Wait for injection, not merely the working notification at submission.
    assert_eq!(
        timeout(WAIT, c.input.recv()).await.unwrap().unwrap(),
        "key a Press"
    );
    assert_eq!(*c.display.working.lock().unwrap(), [true]);
    c.clear("/clear").await;
    timeout(Duration::from_secs(1), async {
        c.user.send(UserInput::Stop).await.unwrap();
        assert_eq!(c.input.recv().await.unwrap(), "key a Release");
        assert!(matches!(
            control(&mut c.ws).await,
            ClientMsg::Stop { reason: None, .. }
        ));
        for id in ["slow", "queued"] {
            let ClientMsg::ActionResult(r) = control(&mut c.ws).await else {
                panic!("missing cancellation for {id}");
            };
            assert_eq!(r.action_id, id);
            assert_eq!(r.status, ActionStatus::Cancelled);
        }
    })
    .await
    .expect("stop must interrupt the 30-second hold locally");
    c.quit().await;
}

async fn media(ws: &mut Ws) -> MediaPacket {
    loop {
        match ws.next().await.unwrap().unwrap() {
            Message::Binary(b) => return MediaPacket::decode(&b).unwrap(),
            Message::Text(t) => assert!(matches!(
                serde_json::from_str::<ClientMsg>(&t).unwrap(),
                ClientMsg::Ping { .. }
            )),
            m => panic!("unexpected WebSocket message {m:?}"),
        }
    }
}

async fn check_audio(c: &mut Client, expected: i16) {
    c.audio.send(vec![1234; CHUNK_SAMPLES]).await.unwrap();
    timeout(WAIT, async {
        loop {
            if let MediaPacket::AudioIn(chunk) = media(&mut c.ws).await {
                assert_eq!(chunk.samples, vec![expected; CHUNK_SAMPLES]);
                return;
            }
        }
    })
    .await
    .expect("microphone packet");
}

fn input_route(on: bool) -> ClientMsg {
    ClientMsg::AudioRoute {
        input: Some(on),
        output: None,
    }
}

fn output_route(on: bool) -> ClientMsg {
    ClientMsg::AudioRoute {
        input: None,
        output: Some(on),
    }
}

async fn speech(c: &mut Client, audible: bool) {
    let audio = MediaPacket::AudioOut(AudioChunk {
        seq: 0,
        ts_us: 0,
        sample_rate: SAMPLE_RATE,
        channels: 1,
        samples: vec![8000; CHUNK_SAMPLES * 10],
    });
    c.ws.send(Message::Binary(audio.encode().into()))
        .await
        .unwrap();
    // The session processes Pong only after handling the preceding PCM.
    c.deliver(GatewayMsg::Pong { ts_us: 0 }).await;
    let mut out = [0.0; CHUNK_SAMPLES];
    assert_eq!(c.outlet.pull(&mut out).1, audible);
    if audible {
        assert!(out.last().unwrap().abs() > 0.1);
    } else {
        assert!(out.iter().all(|&s| s == 0.0));
    }
}

#[tokio::test]
async fn routed_mute_keeps_playback_review_and_actions_alive() {
    let mut c = Client::routed(AudioSetup {
        pcm: true,
        ..Default::default()
    })
    .await;
    c.text("task").await;
    c.deliver(GatewayMsg::ConfirmAction {
        action_id: "review".into(),
        action: Action::Wait { duration_ms: 5 },
        reason: "review".into(),
    })
    .await;
    speech(&mut c, true).await;
    c.user
        .send(UserInput::IslandStop { muted: true })
        .await
        .unwrap();
    assert_eq!(control(&mut c.ws).await, input_route(false));
    assert!(c.display.island.lock().unwrap().is_empty());
    assert!(c.display.thinking.load(Ordering::SeqCst));
    assert!(c.outlet.pull(&mut [0.; CHUNK_SAMPLES]).1);
    // Drain the old reply before proving fresh audio still reaches the outlet.
    c.outlet.pull(&mut [0.; CHUNK_SAMPLES * 30]);
    speech(&mut c, true).await;
    c.user
        .send(UserInput::Confirm {
            action_id: "review".into(),
            approved: true,
        })
        .await
        .unwrap();
    assert_eq!(
        control(&mut c.ws).await,
        ClientMsg::ConfirmReply {
            action_id: "review".into(),
            approved: true,
        }
    );
    c.deliver(action("confirmed", Action::Wait { duration_ms: 10 }))
        .await;
    assert!(
        matches!(control(&mut c.ws).await, ClientMsg::ActionResult(r)
        if r.action_id == "confirmed" && r.status == ActionStatus::Done)
    );
    c.user.send(UserInput::Listen(true)).await.unwrap();
    assert_eq!(control(&mut c.ws).await, input_route(true));
    check_audio(&mut c, 1234).await;
    c.user
        .send(UserInput::IslandStop { muted: false })
        .await
        .unwrap();
    assert!(matches!(
        control(&mut c.ws).await,
        ClientMsg::Stop { reason: None, .. }
    ));
    assert_eq!(*c.display.island.lock().unwrap(), ["stopped"]);
    c.quit().await;
}

#[tokio::test]
async fn routed_pcm_without_a_speaker_revokes_old_audio_and_sends_no_silence() {
    let mut c = Client::routed(AudioSetup {
        pcm: true,
        no_speaker: true,
        ..Default::default()
    })
    .await;
    check_audio(&mut c, 1234).await;
    c.user.send(UserInput::Listen(false)).await.unwrap();
    assert_eq!(control(&mut c.ws).await, input_route(false));
    c.user.send(UserInput::Listen(false)).await.unwrap();
    // More than the channel capacity ensures the muted source is being drained.
    timeout(WAIT, async {
        for _ in 0..10 {
            c.audio.send(vec![9876; CHUNK_SAMPLES]).await.unwrap();
        }
        for _ in 0..2 {
            assert!(matches!(media(&mut c.ws).await, MediaPacket::Video(_)));
        }
    })
    .await
    .unwrap();
    c.user.send(UserInput::Listen(true)).await.unwrap();
    assert_eq!(control(&mut c.ws).await, input_route(true));
    c.user.send(UserInput::Listen(true)).await.unwrap();
    check_audio(&mut c, 1234).await;
    // Drop the file producer. A stale unmute must not claim a new input.
    c.audio = mpsc::channel(1).0;
    assert_eq!(control(&mut c.ws).await, input_route(false));
    c.user.send(UserInput::Listen(true)).await.unwrap();
    c.text("continue without audio").await;
    assert_eq!(c.display.listening.lock().unwrap().last(), Some(&false));
    assert!(c.display.island.lock().unwrap().is_empty());
    c.quit().await;
}

#[tokio::test]
async fn routed_speaker_cuts_immediately_and_waits_for_a_new_reply_and_ack() {
    let mut c = Client::routed(AudioSetup::default()).await;
    c.text("old").await;
    speech(&mut c, true).await;
    c.user.send(UserInput::Speaker(false)).await.unwrap();
    assert_eq!(control(&mut c.ws).await, output_route(false));
    let mut out = [1.; CHUNK_SAMPLES];
    assert_eq!(c.outlet.pull(&mut out), (0.0, false));
    assert!(out.iter().all(|&s| s == 0.0));
    c.user.send(UserInput::Speaker(false)).await.unwrap();
    speech(&mut c, false).await;
    c.user.send(UserInput::Speaker(true)).await.unwrap();
    assert_eq!(control(&mut c.ws).await, output_route(true));
    c.user.send(UserInput::Speaker(true)).await.unwrap();
    c.deliver(GatewayMsg::TurnDone).await;
    c.text("new").await;
    speech(&mut c, false).await;
    send(&mut c.ws, &GatewayMsg::AudioRouteAck).await;
    speech(&mut c, true).await;
    // Reverse the order. Ack alone must never resume an interrupted reply.
    c.user.send(UserInput::Speaker(false)).await.unwrap();
    assert_eq!(control(&mut c.ws).await, output_route(false));
    send(&mut c.ws, &GatewayMsg::AudioRouteAck).await;
    c.user.send(UserInput::Speaker(true)).await.unwrap();
    assert_eq!(control(&mut c.ws).await, output_route(true));
    speech(&mut c, false).await;
    c.deliver(GatewayMsg::TurnDone).await;
    speech(&mut c, true).await;
    assert!(c.display.island.lock().unwrap().is_empty());
    c.quit().await;
}

#[tokio::test]
async fn legacy_speaker_control_is_local_and_never_stops_capture_or_work() {
    let mut c = Client::start().await;
    c.text("read this").await;
    speech(&mut c, true).await;
    for on in [false, true] {
        c.user.send(UserInput::Speaker(on)).await.unwrap();
        // Neither a route notice nor a Stop may precede this control.
        c.text("/clear").await;
        check_audio(&mut c, 1234).await;
        speech(&mut c, false).await;
    }
    assert!(c.display.island.lock().unwrap().is_empty());
    c.deliver(GatewayMsg::TurnDone).await;
    c.text("new reply").await;
    speech(&mut c, true).await;
    c.quit().await;
}

#[tokio::test]
async fn routed_budget_resume_never_reenables_either_endpoint() {
    let mut c = Client::routed(AudioSetup {
        pcm: true,
        ..Default::default()
    })
    .await;
    c.deliver(usage(true)).await;
    assert_eq!(control(&mut c.ws).await, input_route(false));
    c.user.send(UserInput::Speaker(false)).await.unwrap();
    assert_eq!(control(&mut c.ws).await, output_route(false));
    send(&mut c.ws, &GatewayMsg::AudioRouteAck).await;
    c.user.send(UserInput::Listen(true)).await.unwrap();
    c.resume().await;
    c.text("kept quiet").await;
    speech(&mut c, false).await;
    assert_eq!(*c.display.listening.lock().unwrap(), [true, false]);
    assert!(c.display.island.lock().unwrap().is_empty());
    c.user.send(UserInput::Listen(true)).await.unwrap();
    assert_eq!(control(&mut c.ws).await, input_route(true));
    check_audio(&mut c, 1234).await;
    c.user.send(UserInput::Speaker(true)).await.unwrap();
    assert_eq!(control(&mut c.ws).await, output_route(true));
    c.text("now audible").await;
    speech(&mut c, true).await;
    c.quit().await;
}

#[tokio::test]
async fn routed_devices_cannot_override_manual_switches_on_reconnect() {
    let (tx, rx) = microphone_channel(8);
    tx.opened();
    let mut c = Client::routed(AudioSetup {
        live: Some(rx),
        ..Default::default()
    })
    .await;
    c.user.send(UserInput::Listen(false)).await.unwrap();
    assert_eq!(control(&mut c.ws).await, input_route(false));
    c.user.send(UserInput::Speaker(false)).await.unwrap();
    assert_eq!(control(&mut c.ws).await, output_route(false));
    send(&mut c.ws, &GatewayMsg::AudioRouteAck).await;
    tx.closed();
    c.outlet.close();
    timeout(WAIT, async {
        while c.display.speaker.lock().unwrap().last() != Some(&(false, false))
            || c.display.listening.lock().unwrap().len() < 3
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    tx.opened();
    c.outlet.open(SAMPLE_RATE);
    timeout(WAIT, async {
        while c.display.speaker.lock().unwrap().last() != Some(&(true, false))
            || c.display.listening.lock().unwrap().len() < 4
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(tx.epoch() & 1, 1);
    assert_eq!(
        *c.display.listening.lock().unwrap(),
        [true, false, false, false]
    );
    assert_eq!(
        *c.display.speaker.lock().unwrap(),
        [(true, true), (true, false), (false, false), (true, false)]
    );
    c.text("still silent").await;
    speech(&mut c, false).await;
    c.user.send(UserInput::Listen(true)).await.unwrap();
    assert_eq!(control(&mut c.ws).await, input_route(true));
    tx.send(tx.epoch(), vec![456; CHUNK_SAMPLES]);
    timeout(WAIT, async {
        loop {
            if let MediaPacket::AudioIn(chunk) = media(&mut c.ws).await {
                assert_eq!(chunk.samples, vec![456; CHUNK_SAMPLES]);
                break;
            }
        }
    })
    .await
    .unwrap();
    c.user.send(UserInput::Speaker(true)).await.unwrap();
    assert_eq!(control(&mut c.ws).await, output_route(true));
    c.text("new reply").await;
    speech(&mut c, true).await;
    c.quit().await;
}

#[tokio::test]
async fn a_capture_started_before_the_pause_cannot_be_the_resume_frame() {
    let (started, ready) = tokio::sync::oneshot::channel();
    let (finish, release) = std::sync::mpsc::channel();
    let mut c = Client::session(
        AudioSetup::default(),
        None,
        Some(DelayedFrame { started, release }),
        None,
    )
    .await;
    timeout(WAIT, ready).await.unwrap().unwrap();
    c.deliver(usage(true)).await;
    c.resume().await;
    finish.send(()).unwrap();
    let MediaPacket::Video(frame) = timeout(WAIT, media(&mut c.ws)).await.unwrap() else {
        panic!("expected a fresh frame");
    };
    let rgb = kotodama_media::decode_jpeg(&frame.jpeg).unwrap();
    assert!(rgb.get_pixel(0, 0)[0] < 100, "sent the pre-pause red frame");
    assert!(c.captures.load(Ordering::SeqCst) >= 2);
    c.quit().await;
}

fn crop(id: &str) -> GatewayMsg {
    GatewayMsg::RequestCrop {
        req_id: id.into(),
        rect: Rect::new(0, 0, 3, 3),
        frame_seq: None,
    }
}

#[tokio::test]
async fn resume_invalidates_previous_crop_coordinates() {
    let mut c = Client::start().await;
    for _ in 0..2 {
        assert!(matches!(
            timeout(WAIT, media(&mut c.ws)).await.unwrap(),
            MediaPacket::Video(_)
        ));
    }
    c.deliver(crop("old")).await;
    assert!(matches!(control(&mut c.ws).await, ClientMsg::Crop(info) if info.req_id == "old"));
    timeout(WAIT, async {
        while !matches!(media(&mut c.ws).await, MediaPacket::Crop(_)) {}
    })
    .await
    .unwrap();
    c.deliver(usage(true)).await;
    c.resume().await;
    c.deliver(GatewayMsg::Action {
        strict_frame: false,
        action_id: "stale".into(),
        action: Action::MouseMove {
            to: Point::new(1, 1),
        },
        frame_seq: None,
        crop: Some("old".into()),
    })
    .await;
    assert!(matches!(control(&mut c.ws).await,
        ClientMsg::ActionResult(r) if r.action_id == "stale" && r.status == ActionStatus::Failed));
    c.quit().await;
}

#[tokio::test]
async fn budget_pause_silences_audio_and_waits_for_the_gateway_to_resume_video() {
    let mut c = Client::start().await;
    assert!(matches!(
        timeout(WAIT, media(&mut c.ws)).await.unwrap(),
        MediaPacket::Video(_)
    ));
    check_audio(&mut c, 1234).await;
    // Leave speech queued at the in-memory speaker when the pause arrives.
    let speech = MediaPacket::AudioOut(AudioChunk {
        seq: 0,
        ts_us: 0,
        sample_rate: SAMPLE_RATE,
        channels: 1,
        samples: vec![8000; CHUNK_SAMPLES * 10],
    });
    c.ws.send(Message::Binary(speech.encode().into()))
        .await
        .unwrap();
    c.deliver(GatewayMsg::TurnDone).await;
    let mut out = [0.0; CHUNK_SAMPLES];
    c.outlet.pull(&mut out);
    assert!(out.last().unwrap().abs() > 0.1);
    c.deliver(usage(true)).await;
    // Allow the output ramp to fade, then check the remaining queued sound is gone.
    c.outlet.pull(&mut out);
    c.outlet.pull(&mut out);
    assert!(out.last().unwrap().abs() < 0.001);
    assert_eq!(*c.display.listening.lock().unwrap(), [true, false]);
    c.user.send(UserInput::Listen(true)).await.unwrap();
    c.user.send(UserInput::ContinueBudget).await.unwrap();
    assert_eq!(control(&mut c.ws).await, ClientMsg::ContinueBudget);
    // Even after the user has requested more budget, wait for the gateway's reply.
    c.ws.send(Message::Binary(speech.encode().into()))
        .await
        .unwrap();
    c.deliver(GatewayMsg::Pong { ts_us: 2 }).await;
    c.outlet.pull(&mut out);
    assert!(
        out.iter().all(|v| v.abs() < 0.001),
        "played speech while paused"
    );
    let before = c.captures.load(Ordering::SeqCst);
    c.audio.send(vec![9876; CHUNK_SAMPLES]).await.unwrap();
    assert!(
        timeout(Duration::from_millis(250), media(&mut c.ws))
            .await
            .is_err(),
        "sent media while paused"
    );
    assert_eq!(c.captures.load(Ordering::SeqCst), before);
    c.deliver(usage(false)).await;
    assert!(matches!(
        timeout(WAIT, media(&mut c.ws)).await.unwrap(),
        MediaPacket::Video(_)
    ));
    check_audio(&mut c, 0).await;
    c.user.send(UserInput::Listen(true)).await.unwrap();
    c.user.send(UserInput::Text("ready".into())).await.unwrap();
    assert!(
        matches!(control(&mut c.ws).await, ClientMsg::UserText { text, .. } if text == "ready")
    );
    assert_eq!(*c.display.listening.lock().unwrap(), [true, false, true]);
    check_audio(&mut c, 1234).await;
    c.quit().await;
}

#[derive(Clone, Default)]
struct EscapeProbe {
    down: Arc<AtomicBool>,
    polled: Arc<Notify>,
}

impl InputProbe for EscapeProbe {
    fn sample(&mut self) -> Option<InputSample> {
        let mut sample = InputSample::default();
        sample.theirs.escape = self.down.load(Ordering::SeqCst);
        self.polled.notify_one();
        Some(sample)
    }
}

impl EscapeProbe {
    async fn start(&self) -> Client {
        let probe = self.clone();
        Client::session(
            AudioSetup::default(),
            None,
            None,
            Some(Box::new(move || Ok(Box::new(probe)))),
        )
        .await
    }
}

#[tokio::test]
async fn escape_stops_a_correction_before_the_first_reply() {
    let probe = EscapeProbe::default();
    let mut c = probe.start().await;
    c.text("first question").await;
    c.text("correction").await;
    c.cancel("new_user_text").await;
    probe.down.store(true, Ordering::SeqCst);
    assert!(matches!(control(&mut c.ws).await,
        ClientMsg::Stop { reason: Some(reason), .. } if reason == "physical_takeover"));
    c.cancel("physical_takeover").await;
    assert!(!c.display.thinking.load(Ordering::SeqCst));
    c.quit().await;
}

#[tokio::test]
async fn paused_final_text_reaches_the_client_without_rearming_takeover() {
    let probe = EscapeProbe::default();
    probe.down.store(true, Ordering::SeqCst);
    let mut c = probe.start().await;
    c.deliver(usage(true)).await;
    let reply = GatewayMsg::AssistantText {
        text: "已完成".into(),
        is_final: true,
    };
    send(&mut c.ws, &reply).await;
    let pong = GatewayMsg::Pong { ts_us: 42 };
    send(&mut c.ws, &pong).await;
    assert_eq!(c.event().await, reply);
    assert_eq!(c.event().await, pong);

    // Give the real detector a full poll with Esc held before TurnDone could
    // hide an erroneously opened turn. One notification may already be pending.
    for _ in 0..3 {
        timeout(WAIT, probe.polled.notified()).await.unwrap();
    }
    assert!(
        timeout(Duration::from_millis(100), control(&mut c.ws))
            .await
            .is_err(),
        "Esc stopped a turn while paused"
    );
    c.deliver(GatewayMsg::TurnDone).await;
    assert!(c.display.working.lock().unwrap().is_empty());

    // Same text and key in a running session must still trigger the kill switch.
    c.resume().await;
    c.deliver(reply).await;
    assert!(matches!(control(&mut c.ws).await,
        ClientMsg::Stop { reason: Some(reason), .. } if reason == "physical_takeover"));
    c.quit().await;
}

#[tokio::test]
async fn paused_gateway_cannot_restart_the_session_or_request_work() {
    let dir = tempfile::tempdir().unwrap();
    let mut c = Client::with(true, Some(dir.path())).await;
    c.deliver(usage(true)).await;
    for msg in [
        usage(false),
        review("late"),
        action(
            "paused",
            Action::MouseMove {
                to: Point::new(5, 10),
            },
        ),
        tool("blocked", "ls"),
        crop("blocked"),
        GatewayMsg::Annotation {
            annotation: Annotation::default(),
        },
        GatewayMsg::AssistantText {
            text: "partial".into(),
            is_final: false,
        },
        GatewayMsg::Vad {
            speaking: true,
            ts_us: 2,
        },
    ] {
        send(&mut c.ws, &msg).await;
    }
    c.deliver(GatewayMsg::TokenUsage {
        tokens: 20,
        budget_tokens: 100,
    })
    .await;
    assert!(c.display.marks.lock().unwrap().is_empty());
    assert!(c.display.working.lock().unwrap().is_empty());
    c.user
        .send(UserInput::Confirm {
            action_id: "late".into(),
            approved: true,
        })
        .await
        .unwrap();
    c.user
        .send(UserInput::Text("ignored".into()))
        .await
        .unwrap();
    c.user
        .send(UserInput::Submit {
            text: "清除标注".into(),
            receipt: 73,
        })
        .await
        .unwrap();
    c.user
        .send(UserInput::Text("/caption reset".into()))
        .await
        .unwrap();
    c.user.send(UserInput::Stop).await.unwrap();
    assert!(matches!(
        control(&mut c.ws).await,
        ClientMsg::Stop { reason: None, .. }
    ));
    c.cancel("user_stop").await;
    c.user.send(UserInput::ContinueBudget).await.unwrap();
    c.user.send(UserInput::ContinueBudget).await.unwrap();
    assert_eq!(control(&mut c.ws).await, ClientMsg::ContinueBudget);
    assert!(timeout(Duration::from_millis(150), media(&mut c.ws))
        .await
        .is_err());
    c.deliver(usage(false)).await;
    assert_eq!(c.display.sent.load(Ordering::SeqCst), 0);
    c.text("next task").await;
    assert_eq!(c.display.sent.load(Ordering::SeqCst), 1);
    c.quit().await;
}

struct JsonApp {
    child: Child,
    lines: std::sync::mpsc::Receiver<String>,
}

impl Drop for JsonApp {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl JsonApp {
    async fn start() -> (Self, Ws) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let config = tempfile::NamedTempFile::new().unwrap();
        let child = Command::new(env!("CARGO_BIN_EXE_kotodama"))
            .env_remove("KOTODAMA_TOKEN")
            .env("RUST_LOG", "warn")
            .args([
                "--json",
                "--quit-on-eof",
                "--screen",
                "synthetic",
                "--dry-run",
                "--no-speaker",
                "--no-kill-switch",
                "--overlay",
                "off",
                "--max-edge",
                "160",
                "--gateway",
                &format!("ws://{}", listener.local_addr().unwrap()),
                "--config",
            ])
            .arg(config.path())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let (tx, lines) = std::sync::mpsc::channel();
        let mut app = Self { child, lines };
        let out = app.child.stdout.take().unwrap();
        std::thread::spawn(move || {
            for line in BufReader::new(out).lines() {
                if tx.send(line.unwrap()).is_err() {
                    break;
                }
            }
        });
        let ws = connect(listener, false, false).await;
        assert_eq!(app.event()["type"], "hello");
        let mut mic = app.event();
        while mic["type"] == "permission" {
            mic = app.event();
        }
        assert_eq!(mic, json!({"type":"mic","available":false,"on":false}));
        assert_eq!(
            app.event(),
            json!({"type":"speaker","available":false,"on":false})
        );
        assert_eq!(
            app.event(),
            json!({"type":"connected","session_id":"local"})
        );
        (app, ws)
    }

    fn event(&self) -> Value {
        serde_json::from_str(&self.lines.recv_timeout(WAIT).unwrap()).unwrap()
    }

    fn command(&mut self, msg: Value) {
        writeln!(self.child.stdin.as_mut().unwrap(), "{msg}").unwrap();
    }

    fn quit(mut self) {
        self.command(json!({"type":"quit"}));
        assert_eq!(self.event(), json!({"type":"ended"}));
        assert_eq!(
            self.lines.recv_timeout(WAIT),
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected)
        );
        assert!(self.child.wait().unwrap().success());
    }
}

#[tokio::test]
async fn desktop_submission_is_acknowledged_only_by_the_gateway() {
    let (mut app, mut ws) = JsonApp::start().await;
    app.command(json!({"type":"submit","text":"look only","receipt":71}));
    assert!(
        matches!(control(&mut ws).await, ClientMsg::UserText { text, receipt:Some(71), .. } if text == "look only")
    );
    send(&mut ws, &GatewayMsg::TextAccepted { receipt: 71 }).await;
    assert_eq!(app.event(), json!({"type":"text_accepted","receipt":71}));
    send(&mut ws, &usage(true)).await;
    assert_eq!(app.event()["type"], "mic");
    assert_eq!(app.event()["type"], "usage");
    app.command(json!({"type":"submit","text":"blocked","receipt":72}));
    app.command(json!({"type":"continue_budget"}));
    assert_eq!(control(&mut ws).await, ClientMsg::ContinueBudget);
    send(&mut ws, &usage(false)).await;
    assert_eq!(app.event()["type"], "usage");
    app.quit();
}

#[tokio::test]
async fn json_preferences_and_final_reply_survive_a_budget_pause() {
    let (mut app, mut ws) = JsonApp::start().await;
    app.command(json!({"type":"say","text":"/speed thorough"}));
    assert!(
        matches!(control(&mut ws).await, ClientMsg::UserText { text, .. } if text == "/speed thorough")
    );

    // The preference change was accepted, but the pause reached the UI first.
    send(&mut ws, &usage(true)).await;
    send(
        &mut ws,
        &GatewayMsg::Preferences {
            teaching: true,
            model_speed: ModelSpeed::Thorough,
        },
    )
    .await;
    send(
        &mut ws,
        &GatewayMsg::AssistantText {
            text: "draft".into(),
            is_final: false,
        },
    )
    .await;
    send(
        &mut ws,
        &GatewayMsg::AssistantText {
            text: "已切换".into(),
            is_final: true,
        },
    )
    .await;
    send(&mut ws, &GatewayMsg::TurnDone).await;
    // A trailing report makes a dropped event fail immediately.
    send(
        &mut ws,
        &GatewayMsg::TokenUsage {
            tokens: 12,
            budget_tokens: 10,
        },
    )
    .await;
    assert_eq!(
        app.event(),
        json!({"type":"mic","available":false,"on":false})
    );
    assert_eq!(app.event()["paused"], true);
    assert_eq!(
        app.event(),
        json!({"type":"preferences","teaching":true,"model_speed":"thorough"})
    );
    assert_eq!(
        app.event(),
        json!({"type":"model_text","text":"已切换","final":true})
    );
    assert_eq!(app.event(), json!({"type":"turn_done"}));
    assert_eq!(app.event()["type"], "token_usage");
    app.command(json!({"type":"say","text":"/act"}));
    app.command(json!({"type":"continue_budget"}));
    assert_eq!(control(&mut ws).await, ClientMsg::ContinueBudget);
    app.quit();
}

#[tokio::test]
async fn json_review_labels_and_budget_commands_round_trip() {
    let (mut app, mut ws) = JsonApp::start().await;

    let reason = "may make a payment or place an order";
    send(
        &mut ws,
        &GatewayMsg::ConfirmAction {
            action_id: "order".into(),
            action: Action::Click {
                at: Some(Point::new(12, 34)),
                button: MouseButton::Left,
                count: 1,
                modifiers: vec![],
            },
            reason: reason.into(),
        },
    )
    .await;
    let review = app.event();
    assert_eq!(review["type"], "confirm");
    assert_eq!(review["action_id"], "order");
    assert_eq!(review["reason"], reason);
    assert_eq!(review["question"], "这一步可能会付款或下单。点击这里？");
    assert_eq!(review["yes"], "点击");
    assert_eq!(review["no"], "不点");
    // A resume outside a pause must not reach the gateway.
    app.command(json!({"type":"continue_budget"}));
    app.command(json!({"type":"confirm","action_id":"order","approved":false}));
    assert_eq!(
        control(&mut ws).await,
        ClientMsg::ConfirmReply {
            action_id: "order".into(),
            approved: false,
        }
    );
    assert_eq!(app.event(), json!({"type":"settled","action_id":"order"}));

    send(
        &mut ws,
        &GatewayMsg::ConfirmAction {
            action_id: "private".into(),
            action: Action::TypeText {
                text: "sample-value".into(),
            },
            reason: "may enter credentials or other sensitive data".into(),
        },
    )
    .await;
    let review = app.event();
    assert_eq!(review["type"], "confirm");
    assert_eq!(
        review["question"],
        "这一步可能会输入密码或其他敏感信息，是否允许？"
    );
    assert_eq!(review["yes"], "允许");
    assert_eq!(review["no"], "取消");

    send(
        &mut ws,
        &GatewayMsg::TokenUsage {
            tokens: 350,
            budget_tokens: 500,
        },
    )
    .await;
    assert_eq!(
        app.event(),
        json!({"type":"token_usage","tokens":350,"budget_tokens":500})
    );
    send(&mut ws, &usage(true)).await;
    assert_eq!(app.event(), json!({"type":"settled","action_id":"private"}));
    assert_eq!(
        app.event(),
        json!({"type":"mic","available":false,"on":false})
    );
    assert_eq!(
        app.event(),
        json!({"type":"usage","elapsed_s":60,"budget_s":60,"actions":7,"paused":true})
    );
    app.command(json!({"type":"confirm","action_id":"private","approved":true}));
    app.command(json!({"type":"say","text":"blocked while paused"}));
    app.command(json!({"type":"continue_budget"}));
    assert_eq!(control(&mut ws).await, ClientMsg::ContinueBudget);
    send(&mut ws, &usage(false)).await;
    assert_eq!(
        app.event(),
        json!({"type":"usage","elapsed_s":60,"budget_s":120,"actions":7,"paused":false})
    );
    app.quit();
}
