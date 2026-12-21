//! End-to-end: real gateway (mock model, recording on) + real client
//! (synthetic screen, dry-run input) over localhost WebSockets.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use kotodama_client::capture::SyntheticScreen;
use kotodama_client::input::{Dir, DryRunDriver, InputDriver};
use kotodama_client::takeover::{InputProbe, InputSample, TakeoverConfig};
use kotodama_client::{run, ClientConfig, ClientIo, UserInput};
use kotodama_gateway::{serve, BackendConfig, MockConfig, SessionConfig};
use kotodama_proto::record::{self, RecordEvent, SessionMeta};
use kotodama_proto::{GatewayMsg, MouseButton, Point};
use tokio::sync::mpsc;
use tokio::time::timeout;

/// Fake physical devices: the driver moves the cursor like the OS would.
type Devices = Arc<Mutex<InputSample>>;

struct Shared(Arc<Mutex<DryRunDriver>>, Devices);
impl InputDriver for Shared {
    fn move_to(&mut self, p: Point) -> anyhow::Result<()> {
        self.1.lock().unwrap().cursor = (p.x, p.y);
        self.0.lock().unwrap().move_to(p)
    }
    fn button(&mut self, b: MouseButton, d: Dir) -> anyhow::Result<()> {
        self.0.lock().unwrap().button(b, d)
    }
    fn scroll(&mut self, dx: i32, dy: i32) -> anyhow::Result<()> {
        self.0.lock().unwrap().scroll(dx, dy)
    }
    fn key(&mut self, k: &str, d: Dir) -> anyhow::Result<()> {
        self.0.lock().unwrap().key(k, d)
    }
    fn text(&mut self, s: &str) -> anyhow::Result<()> {
        self.0.lock().unwrap().text(s)
    }
}

struct Probe(Devices);
impl InputProbe for Probe {
    fn sample(&mut self) -> Option<InputSample> {
        Some(*self.0.lock().unwrap())
    }
}

struct Harness {
    devices: Devices,
    user: mpsc::Sender<UserInput>,
    audio: mpsc::Sender<Vec<i16>>,
    events: mpsc::UnboundedReceiver<GatewayMsg>,
    log: Arc<Mutex<DryRunDriver>>,
    client: tokio::task::JoinHandle<anyhow::Result<()>>,
    record_root: tempfile::TempDir,
}

impl Harness {
    async fn start() -> Self {
        let record_root = tempfile::tempdir().unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let mut cfg = SessionConfig::new(BackendConfig::Mock(MockConfig {
            step_delay: Duration::from_millis(5),
        }));
        cfg.record_dir = Some(record_root.path().to_path_buf());
        tokio::spawn(serve(listener, cfg));

        let log = Arc::new(Mutex::new(DryRunDriver::new(false)));
        let l2 = log.clone();
        let devices: Devices = Arc::new(Mutex::new(InputSample {
            cursor: (0, 0),
            escape_down: false,
        }));
        let (d2, d3) = (devices.clone(), devices.clone());
        let (user, user_rx) = mpsc::channel(16);
        let (audio, audio_rx) = mpsc::channel(256);
        let (ev_tx, events) = mpsc::unbounded_channel();
        let cfg = ClientConfig {
            gateway_url: format!("ws://{addr}"),
            max_edge: 960,
            max_pixels: 960 * 540,
            max_fps: 20.0,
            idle_fps: 2.0,
            takeover: TakeoverConfig {
                hold_ms: 300,
                ..Default::default()
            },
            ..Default::default()
        };
        let client = tokio::spawn(run(
            cfg,
            Box::new(SyntheticScreen::new(1920, 1080)),
            Box::new(move || Ok(Box::new(Shared(l2, d2)) as Box<dyn InputDriver>)),
            ClientIo {
                audio: Some(audio_rx),
                user: user_rx,
                events: ev_tx,
                takeover_probe: Some(Box::new(move || {
                    Ok(Box::new(Probe(d3)) as Box<dyn InputProbe>)
                })),
                takeovers: None,
            },
        ));
        let mut h = Self {
            devices,
            user,
            audio,
            events,
            log,
            client,
            record_root,
        };
        h.wait_for(|m| matches!(m, GatewayMsg::Welcome { .. }))
            .await;
        h
    }

    async fn wait_for(&mut self, pred: impl Fn(&GatewayMsg) -> bool) -> GatewayMsg {
        timeout(Duration::from_secs(5), async {
            loop {
                let m = self.events.recv().await.expect("client closed");
                if pred(&m) {
                    return m;
                }
            }
        })
        .await
        .unwrap_or_else(|_| panic!("timed out waiting for gateway message"))
    }

    async fn say(&self, text: &str) {
        self.user.send(UserInput::Text(text.into())).await.unwrap();
    }

    async fn audio(&self, amp: i16, chunks: usize) {
        for _ in 0..chunks {
            let c: Vec<i16> = (0..320)
                .map(|i| if (i / 8) % 2 == 0 { amp } else { -amp })
                .collect();
            self.audio.send(c).await.unwrap();
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    async fn quit(self) -> (Vec<String>, tempfile::TempDir) {
        self.user.send(UserInput::Quit).await.unwrap();
        timeout(Duration::from_secs(5), self.client)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let log = self.log.lock().unwrap().log.clone();
        (log, self.record_root)
    }
}

async fn wait_until(f: impl Fn() -> bool) {
    timeout(Duration::from_secs(5), async {
        while !f() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("condition not reached");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn actions_flow_through_and_get_recorded() {
    let mut h = Harness::start().await;
    // Stream is 960x540 for a 1920x1080 screen, so (100, 50) maps to (200, 100).
    h.say("click 100 50; type hello; key ctrl+s; say done")
        .await;
    h.wait_for(|m| matches!(m, GatewayMsg::AssistantText { text, .. } if text == "done"))
        .await;
    h.wait_for(|m| matches!(m, GatewayMsg::TurnDone)).await;
    let log = h.log.clone();
    wait_until(|| log.lock().unwrap().log.len() >= 6).await;
    assert_eq!(
        log.lock().unwrap().log,
        vec![
            "move 200 100",
            "button left click",
            "text hello",
            "key ctrl press",
            "key s click",
            "key ctrl release"
        ]
    );

    // Actions don't wait for video, so on a slow machine the session can get
    // here before the first frame reached the gateway: wait for one.
    let frames_dir = |root: &std::path::Path| {
        std::fs::read_dir(root)
            .ok()?
            .next()?
            .ok()
            .map(|d| d.path().join(record::FRAMES_DIR))
    };
    let rec = h.record_root.path().to_path_buf();
    wait_until(|| {
        frames_dir(&rec)
            .and_then(|d| std::fs::read_dir(d).ok())
            .is_some_and(|mut d| d.next().is_some())
    })
    .await;
    // Give the recorder a moment to see the action results.
    tokio::time::sleep(Duration::from_millis(100)).await;
    let (_, root) = h.quit().await;
    tokio::time::sleep(Duration::from_millis(200)).await;

    let session_dir = std::fs::read_dir(root.path())
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let meta: SessionMeta =
        serde_json::from_slice(&std::fs::read(session_dir.join(record::META_FILE)).unwrap())
            .unwrap();
    let lat = meta.latency.expect("latency written at close");
    assert_eq!(lat.action_roundtrip.count, 3);
    assert_eq!(lat.speech_end_to_action.count, 1);
    assert!(lat.frames_in > 0);
    assert_eq!(meta.stream.geometry.stream.width, 960);

    let events: Vec<RecordEvent> = std::fs::read_to_string(session_dir.join(record::EVENTS_FILE))
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    let count = |f: fn(&RecordEvent) -> bool| events.iter().filter(|e| f(e)).count();
    assert_eq!(count(|e| matches!(e, RecordEvent::ModelAction { .. })), 3);
    assert_eq!(count(|e| matches!(e, RecordEvent::ActionResult { .. })), 3);
    assert!(count(|e| matches!(e, RecordEvent::Frame { .. })) > 0);
    // Every recorded frame exists on disk.
    for e in &events {
        if let RecordEvent::Frame { file, .. } = e {
            assert!(session_dir.join(file).exists(), "{file}");
        }
    }
    let gw: Vec<u64> = events.iter().map(RecordEvent::gw_us).collect();
    assert!(
        gw.windows(2).all(|w| w[0] <= w[1]),
        "events are time-ordered"
    );
}

fn only_session_dir(root: &std::path::Path) -> std::path::PathBuf {
    std::fs::read_dir(root)
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path()
}

fn read_events(dir: &std::path::Path) -> Vec<RecordEvent> {
    std::fs::read_to_string(dir.join(record::EVENTS_FILE))
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn crop_roundtrip_and_exact_click() {
    let mut h = Harness::start().await;
    // Let a frame through so the client has something to crop.
    tokio::time::sleep(Duration::from_millis(150)).await;
    // Stream (100,50)+(200x100) is screen (200,100)+(400x200): a 400x200 crop at 1:1.
    // (11,21) in the crop is screen (211,121) — unreachable on the 2x stream grid.
    h.say("crop 100 50 200 100; cclick 11 21; cclick 500 5; type after")
        .await;
    h.wait_for(|m| matches!(m, GatewayMsg::TurnDone)).await;
    let log = h.log.clone();
    wait_until(|| log.lock().unwrap().log.len() >= 3).await;
    assert_eq!(
        log.lock().unwrap().log,
        vec!["move 211 121", "button left click", "text after"],
        "the click outside the crop is blocked"
    );

    tokio::time::sleep(Duration::from_millis(100)).await;
    let (_, root) = h.quit().await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    let dir = only_session_dir(root.path());
    let meta: SessionMeta =
        serde_json::from_slice(&std::fs::read(dir.join(record::META_FILE)).unwrap()).unwrap();
    assert_eq!(meta.latency.unwrap().crop_roundtrip.count, 1);

    let events = read_events(&dir);
    let crop = events
        .iter()
        .find_map(|e| match e {
            RecordEvent::Crop { info, file, .. } => Some((info.clone(), file.clone())),
            _ => None,
        })
        .expect("crop recorded");
    assert_eq!((crop.0.width, crop.0.height, crop.0.scale), (400, 200, 1.0));
    assert_eq!(
        crop.0.screen_rect,
        kotodama_proto::Rect::new(200, 100, 400, 200)
    );
    let img = kotodama_media::decode_jpeg(&std::fs::read(dir.join(&crop.1)).unwrap()).unwrap();
    assert_eq!((img.width(), img.height()), (400, 200));

    let stream_click = events.iter().find_map(|e| match e {
        RecordEvent::ModelAction {
            crop: Some(_),
            stream_action: Some(a),
            ..
        } => Some(a.points()),
        _ => None,
    });
    assert_eq!(stream_click, Some(vec![Point::new(106, 61)]));
    assert!(events.iter().any(|e| matches!(
        e,
        RecordEvent::Verdict { reason: Some(r), .. } if r.contains("outside crop")
    )));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn escalation_reaches_the_client_and_the_recording() {
    let mut h = Harness::start().await;
    h.say("escalate login needs 2FA").await;
    match h
        .wait_for(|m| matches!(m, GatewayMsg::Escalate { .. }))
        .await
    {
        GatewayMsg::Escalate { reason, context } => {
            assert_eq!(reason, "login needs 2FA");
            assert!(context.unwrap().get("frame_seq").is_some());
        }
        _ => unreachable!(),
    }
    tokio::time::sleep(Duration::from_millis(100)).await;
    let (_, root) = h.quit().await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    let events = read_events(&only_session_dir(root.path()));
    assert!(events
        .iter()
        .any(|e| matches!(e, RecordEvent::Escalate { reason, .. } if reason == "login needs 2FA")));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn physical_takeover_stops_the_model_locally() {
    let mut h = Harness::start().await;
    // The executor's own cursor moves are not mistaken for the user.
    h.say("click 100 50; drag 10 10 300 200").await;
    h.wait_for(|m| matches!(m, GatewayMsg::TurnDone)).await;
    let log = h.log.clone();
    wait_until(|| log.lock().unwrap().log.len() >= 4).await;
    tokio::time::sleep(Duration::from_millis(200)).await;

    h.say("wait 5000; type should-not-run").await;
    h.wait_for(|m| matches!(m, GatewayMsg::Action { .. })).await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    // The user grabs the mouse.
    let t0 = std::time::Instant::now();
    h.devices.lock().unwrap().cursor.0 += 40;
    h.wait_for(|m| matches!(m, GatewayMsg::Cancel { reason, .. } if reason == "physical_takeover"))
        .await;
    assert!(t0.elapsed() < Duration::from_secs(1));

    // While the user keeps the mouse, new actions are refused...
    h.say("type during-hold").await;
    h.wait_for(|m| matches!(m, GatewayMsg::TurnDone)).await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    // ...and once they let go, the model can act again.
    tokio::time::sleep(Duration::from_millis(400)).await;
    h.say("type after").await;
    wait_until(|| log.lock().unwrap().log.iter().any(|l| l == "text after")).await;

    // Esc works too.
    h.say("wait 5000").await;
    h.wait_for(|m| matches!(m, GatewayMsg::Action { .. })).await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    h.devices.lock().unwrap().escape_down = true;
    h.wait_for(|m| matches!(m, GatewayMsg::Cancel { reason, .. } if reason == "physical_takeover"))
        .await;

    let (log, _) = h.quit().await;
    assert!(!log.iter().any(|l| l.contains("should-not-run")), "{log:?}");
    assert!(!log.iter().any(|l| l.contains("during-hold")), "{log:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn risky_action_needs_confirmation() {
    let mut h = Harness::start().await;
    h.say("type sudo reboot").await;
    let id = match h
        .wait_for(|m| matches!(m, GatewayMsg::ConfirmAction { .. }))
        .await
    {
        GatewayMsg::ConfirmAction {
            action_id, reason, ..
        } => {
            assert!(reason.contains("sudo"), "{reason}");
            action_id
        }
        _ => unreachable!(),
    };
    assert!(
        h.log.lock().unwrap().log.is_empty(),
        "nothing runs before approval"
    );
    h.user
        .send(UserInput::Confirm {
            action_id: id,
            approved: false,
        })
        .await
        .unwrap();

    h.say("type sudo ls").await;
    let id = match h
        .wait_for(|m| matches!(m, GatewayMsg::ConfirmAction { .. }))
        .await
    {
        GatewayMsg::ConfirmAction { action_id, .. } => action_id,
        _ => unreachable!(),
    };
    h.user
        .send(UserInput::Confirm {
            action_id: id,
            approved: true,
        })
        .await
        .unwrap();
    let log = h.log.clone();
    wait_until(|| !log.lock().unwrap().log.is_empty()).await;
    assert_eq!(log.lock().unwrap().log, vec!["text sudo ls"]);

    // Blocked outright: never even asked.
    h.say("key ctrl+alt+delete; type after").await;
    wait_until(|| log.lock().unwrap().log.len() >= 2).await;
    assert_eq!(log.lock().unwrap().log, vec!["text sudo ls", "text after"]);
    h.quit().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn speech_barges_in_and_cancels_queued_actions() {
    let mut h = Harness::start().await;
    h.audio(30, 15).await; // let the VAD learn the noise floor
    h.say("wait 5000; type should-not-run").await;
    h.wait_for(|m| matches!(m, GatewayMsg::Action { .. })).await;

    let t0 = std::time::Instant::now();
    h.audio(9000, 10).await; // user starts talking over the model
    h.wait_for(|m| matches!(m, GatewayMsg::Vad { speaking: true, .. }))
        .await;
    h.wait_for(|m| matches!(m, GatewayMsg::Cancel { reason, .. } if reason == "barge_in"))
        .await;
    assert!(
        t0.elapsed() < Duration::from_secs(2),
        "barge-in took {:?}",
        t0.elapsed()
    );

    // Silence ends the turn; the mock replies to the speech.
    h.audio(30, 30).await;
    h.wait_for(|m| {
        matches!(
            m,
            GatewayMsg::Vad {
                speaking: false,
                ..
            }
        )
    })
    .await;
    h.wait_for(|m| matches!(m, GatewayMsg::AssistantText { text, .. } if text.contains("heard")))
        .await;

    tokio::time::sleep(Duration::from_millis(100)).await;
    let (log, _) = h.quit().await;
    assert!(!log.iter().any(|l| l.contains("should-not-run")), "{log:?}");
}
