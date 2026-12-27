//! A loopback peer controls exactly when a capture or Stop acknowledgement finishes.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst};
use std::sync::Arc;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use kotodama_client::capture::{ScreenSource, SyntheticScreen};
use kotodama_client::input::DryRunDriver;
use kotodama_client::takeover::{InputProbe, InputSample, TakeoverConfig};
use kotodama_client::watch::Watch;
use kotodama_client::{run, ClientConfig, ClientIo, UserInput};
use kotodama_media::{decode_jpeg, RawFrame};
use kotodama_proto::{
    Action, ActionResult, ActionStatus, ClientMsg, GatewayMsg, MediaPacket, Rect, Size, STOP_MUTED,
};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, oneshot};
use tokio::time::timeout;
use tokio_tungstenite::{accept_async, tungstenite::Message, WebSocketStream};

const WAIT: Duration = Duration::from_secs(5);

#[derive(Default)]
struct Inputs {
    escape: AtomicBool,
    typed: AtomicUsize,
}

impl Watch for Inputs {
    fn typed(&self) {
        self.typed.fetch_add(1, SeqCst);
    }
}

struct Probe(Arc<Inputs>);
impl InputProbe for Probe {
    fn sample(&mut self) -> Option<InputSample> {
        let mut s = InputSample::default();
        s.theirs.escape = self.0.escape.swap(false, SeqCst);
        Some(s)
    }
}

struct Peer {
    ws: WebSocketStream<TcpStream>,
    user: mpsc::Sender<UserInput>,
    inputs: Arc<Inputs>,
    client: tokio::task::JoinHandle<anyhow::Result<()>>,
}

impl Peer {
    async fn start(screen: impl ScreenSource + 'static) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let cfg = ClientConfig {
            gateway_url: format!("ws://{}", listener.local_addr().unwrap()),
            idle_fps: 0.01,
            takeover: TakeoverConfig {
                hold_ms: 0,
                ..Default::default()
            },
            ..Default::default()
        };
        let (user, rx) = mpsc::channel(16);
        let inputs = Arc::new(Inputs::default());
        let probe = inputs.clone();
        let io = ClientIo {
            watch: inputs.clone(),
            takeover_probe: Some(Box::new(move || Ok(Box::new(Probe(probe))))),
            ..ClientIo::new(rx, mpsc::unbounded_channel().0)
        };
        let client = tokio::spawn(run(
            cfg,
            Box::new(screen),
            Box::new(|| Ok(Box::new(DryRunDriver::new(false)))),
            io,
        ));
        let (tcp, _) = listener.accept().await.unwrap();
        tcp.set_nodelay(true).unwrap();
        let ws = accept_async(tcp).await.unwrap();
        let mut peer = Self {
            ws,
            user,
            inputs,
            client,
        };
        assert!(matches!(peer.read().await, ClientMsg::Hello { .. }));
        peer
    }

    async fn read(&mut self) -> ClientMsg {
        loop {
            if let Message::Text(t) = self.ws.next().await.unwrap().unwrap() {
                let msg = serde_json::from_str(&t).unwrap();
                if !matches!(msg, ClientMsg::Ping { .. }) {
                    return msg;
                }
            }
        }
    }

    async fn video(&mut self) -> kotodama_proto::VideoFrame {
        loop {
            if let Message::Binary(b) = self.ws.next().await.unwrap().unwrap() {
                if let MediaPacket::Video(f) = MediaPacket::decode(&b).unwrap() {
                    return f;
                }
            }
        }
    }

    async fn send(&mut self, msg: GatewayMsg) {
        self.ws
            .send(Message::Text(serde_json::to_string(&msg).unwrap().into()))
            .await
            .unwrap();
    }

    async fn cancel(&mut self, reason: &str) {
        self.send(GatewayMsg::Cancel {
            reason: reason.into(),
            action_ids: vec![],
        })
        .await;
    }

    async fn action(&mut self, id: &str, expected: ActionStatus) -> ActionResult {
        self.send(GatewayMsg::Action {
            strict_frame: false,
            action_id: id.into(),
            action: Action::TypeText { text: id.into() },
            frame_seq: None,
            crop: (id == "crop").then(|| "missing".into()),
        })
        .await;
        let ClientMsg::ActionResult(r) = self.read().await else {
            panic!("missing result")
        };
        assert_eq!((r.action_id.as_str(), r.status), (id, expected));
        r
    }

    async fn quit(self) {
        self.user.send(UserInput::Quit).await.unwrap();
        self.client.await.unwrap().unwrap();
    }
}

struct SlowScreen {
    first: bool,
    started: Option<oneshot::Sender<()>>,
    release: std::sync::mpsc::Receiver<()>,
}
impl ScreenSource for SlowScreen {
    fn size(&self) -> Size {
        Size::new(32, 32)
    }
    fn capture(&mut self) -> anyhow::Result<RawFrame> {
        // The first and third frames are identical. Only a forced refresh
        // should send the third one before the 100-second idle interval.
        let red = if std::mem::take(&mut self.first) {
            0
        } else if let Some(started) = self.started.take() {
            started.send(()).unwrap();
            self.release.recv_timeout(WAIT)?;
            255
        } else {
            0
        };
        Ok(RawFrame::solid(32, 32, [red, 0, 0]))
    }
}

#[tokio::test]
async fn resuming_refreshes_a_static_screen_after_the_command() {
    timeout(WAIT, async {
        let (started, ready) = oneshot::channel();
        let (finish, release) = std::sync::mpsc::channel();
        let mut p = Peer::start(SlowScreen {
            first: true,
            started: Some(started),
            release,
        })
        .await;
        let first = p.video().await;
        ready.await.unwrap();
        p.user
            .send(UserInput::Submit {
                text: "继续执行".into(),
                receipt: 23,
            })
            .await
            .unwrap();
        let ClientMsg::UserText {
            ts_us,
            receipt: Some(23),
            ..
        } = p.read().await
        else {
            panic!("missing resume");
        };
        finish.send(()).unwrap();
        let typed = p.video().await;
        assert_eq!(typed.seq, first.seq + 1);
        assert!(typed.ts_us > ts_us);
        assert_eq!(typed.jpeg, first.jpeg, "the in-flight red frame is stale");

        p.send(GatewayMsg::UserTranscript {
            text: "继续。".into(),
            is_final: false,
        })
        .await;
        assert!(timeout(Duration::from_millis(250), p.video())
            .await
            .is_err());
        p.send(GatewayMsg::UserTranscript {
            text: "继续。".into(),
            is_final: true,
        })
        .await;
        let spoken = p.video().await;
        assert_eq!(spoken.seq, typed.seq + 1);
        assert_eq!(spoken.jpeg, first.jpeg);

        // A pause or just mentioning the command must leave idle pacing alone.
        for text in ["暂停", "继续执行是什么意思？"] {
            p.user.send(UserInput::Text(text.into())).await.unwrap();
            assert!(matches!(p.read().await, ClientMsg::UserText { .. }));
            assert!(timeout(Duration::from_millis(250), p.video())
                .await
                .is_err());
        }
        p.user.send(UserInput::Text("resume".into())).await.unwrap();
        assert!(matches!(
            p.read().await,
            ClientMsg::UserText { receipt: None, .. }
        ));
        assert_eq!(p.video().await.seq, spoken.seq + 1);
        p.quit().await;
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn an_in_flight_screenshot_cannot_satisfy_a_post_action_frame_floor() {
    timeout(WAIT, async {
        let (started, ready) = oneshot::channel();
        let (finish, release) = std::sync::mpsc::channel();
        let mut p = Peer::start(SlowScreen {
            first: true,
            started: Some(started),
            release,
        })
        .await;
        ready.await.unwrap();
        let first = p.action("one", ActionStatus::Done).await;
        let last = p.action("two", ActionStatus::Done).await;
        p.send(GatewayMsg::RequestCrop {
            req_id: "old".into(),
            rect: Rect::new(0, 0, 8, 8),
            frame_seq: last.after_frame_seq,
        })
        .await;
        assert!(matches!(p.read().await, ClientMsg::CropFailed { req_id, .. } if req_id == "old"));
        finish.send(()).unwrap();
        loop {
            if let Message::Binary(b) = p.ws.next().await.unwrap().unwrap() {
                let MediaPacket::Video(f) = MediaPacket::decode(&b).unwrap() else {
                    panic!()
                };
                assert_eq!(Some(f.seq), first.after_frame_seq);
                assert_eq!(Some(f.seq), last.after_frame_seq);
                assert!(f.ts_us > last.ts_us);
                assert!(decode_jpeg(&f.jpeg).unwrap().get_pixel(0, 0)[0] < 10);
                break;
            }
        }
        p.send(GatewayMsg::RequestCrop {
            req_id: "fresh".into(),
            rect: Rect::new(0, 0, 8, 8),
            frame_seq: last.after_frame_seq,
        })
        .await;
        assert!(matches!(p.read().await, ClientMsg::Crop(info)
            if info.req_id == "fresh" && info.ts_us > last.ts_us && info.frame_seq == last.after_frame_seq));
        p.quit().await;
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn late_actions_are_cancelled_once_and_never_replayed_on_resume() {
    use ActionStatus::{Cancelled, Done};
    timeout(WAIT, async {
        let mut p = Peer::start(SyntheticScreen::new(32, 32)).await;
        for _ in 0..2 {
            p.user.send(UserInput::Stop).await.unwrap();
            assert!(matches!(p.read().await, ClientMsg::Stop { reason: None, .. }));
        }
        p.send(GatewayMsg::TurnDone).await;
        p.cancel("barge_in").await;
        p.send(GatewayMsg::Cancel { reason: "user_stop".into(), action_ids: vec!["old".into()] }).await;
        p.action("crop", Cancelled).await;
        p.cancel("user_stop").await;
        p.action("second pending", Cancelled).await;
        p.cancel("user_stop").await;
        p.action("resumed", Done).await;

        p.user.send(UserInput::Listen(false)).await.unwrap();
        assert!(matches!(p.read().await, ClientMsg::Stop { reason: Some(r), .. } if r == STOP_MUTED));
        p.action("muted", Cancelled).await;
        p.user.send(UserInput::Text("next".into())).await.unwrap();
        assert!(matches!(p.read().await, ClientMsg::UserText { .. }));
        p.action("before mute ack", Cancelled).await;
        p.cancel(STOP_MUTED).await;
        p.action("typed turn", Done).await;

        p.user.send(UserInput::Listen(false)).await.unwrap();
        assert!(matches!(p.read().await, ClientMsg::Stop { reason: Some(r), .. } if r == STOP_MUTED));
        p.cancel(STOP_MUTED).await;
        p.user.send(UserInput::Text("/clear".into())).await.unwrap();
        assert!(matches!(p.read().await, ClientMsg::UserText { .. }));
        p.action("still muted", Cancelled).await;
        for (receipt, text) in [(1, "clear annotations"), (2, "把字幕背景改成蓝色")] {
            p.user.send(UserInput::Submit { text: text.into(), receipt }).await.unwrap();
            assert!(matches!(p.read().await, ClientMsg::UserText { text: got, receipt: Some(id), .. }
                if got == text && id == receipt));
            p.send(GatewayMsg::TextAccepted { receipt }).await;
            p.action(text, Cancelled).await;
        }
        p.user.send(UserInput::Listen(true)).await.unwrap();
        // /clear is an ordered barrier and never starts a new turn.
        p.user.send(UserInput::Text("/clear".into())).await.unwrap();
        assert!(matches!(p.read().await, ClientMsg::UserText { .. }));
        p.action("unmuted", Done).await;

        p.inputs.escape.store(true, SeqCst);
        assert!(matches!(p.read().await, ClientMsg::Stop { reason: Some(r), .. } if r == "physical_takeover"));
        p.action("zero hold", Cancelled).await;
        p.cancel("physical_takeover").await;
        p.action("new turn", Done).await;
        assert_eq!(p.inputs.typed.load(SeqCst), 4);
        p.quit().await;
    }).await.unwrap();
}
