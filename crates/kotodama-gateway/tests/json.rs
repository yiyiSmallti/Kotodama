//! Start the gateway the way the app does, without a fixed port or a user config.

use std::io::{BufRead, BufReader, Write};
use std::net::SocketAddr;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use kotodama_proto::{ClientMsg, GatewayMsg, Size, StreamConfig, StreamGeometry, PROTOCOL_VERSION};
use serde_json::{json, Value};
use tokio::net::TcpStream;
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::{client::IntoClientRequest, Error, Message};
use tokio_tungstenite::{connect_async, MaybeTlsStream, WebSocketStream};

const WAIT: Duration = Duration::from_secs(10);
const TOKEN: &str = "test-9ab2ee81";

struct Gateway {
    child: Child,
    lines: mpsc::Receiver<String>,
    log: tempfile::NamedTempFile,
    _config: tempfile::NamedTempFile,
}

impl Drop for Gateway {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Gateway {
    fn start(model: &str, auth: bool) -> Self {
        let config = tempfile::NamedTempFile::new().unwrap();
        let log = tempfile::NamedTempFile::new().unwrap();
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_kotodama-gateway"));
        cmd.env_remove("KOTODAMA_TOKEN");
        if auth {
            cmd.env("KOTODAMA_TOKEN", TOKEN);
        }
        let mut child = cmd
            .args([
                "--json",
                "--quit-on-eof",
                "--listen",
                "127.0.0.1:0",
                "--model",
                model,
                "--config",
            ])
            .arg(config.path())
            .env("RUST_LOG", "trace")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(log.reopen().unwrap())
            .spawn()
            .unwrap();
        let out = child.stdout.take().unwrap();
        let (tx, lines) = mpsc::channel();
        let gateway = Self {
            child,
            lines,
            log,
            _config: config,
        };
        std::thread::spawn(move || {
            for line in BufReader::new(out).lines() {
                if tx.send(line.unwrap()).is_err() {
                    break;
                }
            }
        });
        assert_eq!(
            gateway.event(),
            json!({"type":"hello","v":1,"version":env!("CARGO_PKG_VERSION")})
        );
        gateway
    }

    fn event(&self) -> Value {
        let line = self.lines.recv_timeout(WAIT).unwrap();
        assert!(!line.contains(TOKEN));
        serde_json::from_str(&line).unwrap_or_else(|e| panic!("{e}: {line}"))
    }

    fn url(&self) -> String {
        let event = self.event();
        assert_eq!(event["type"], "listening");
        let addr: SocketAddr = event["addr"].as_str().unwrap().parse().unwrap();
        assert!(addr.ip().is_loopback());
        assert_ne!(addr.port(), 0);
        format!("ws://{addr}")
    }

    fn finish(mut self, success: bool) {
        drop(self.child.stdin.take());
        let last = self.event();
        if success {
            assert_eq!(last, json!({"type":"ended"}));
        } else {
            assert_eq!(last["type"], "ended");
            assert!(last["error"].is_string());
        }
        assert_eq!(
            self.lines.recv_timeout(WAIT),
            Err(mpsc::RecvTimeoutError::Disconnected)
        );
        assert_eq!(self.child.wait().unwrap().success(), success);
        let log = std::fs::read_to_string(self.log.path()).unwrap();
        assert!(log.contains("config:"));
        assert!(!log.contains(TOKEN));
    }
}

type Ws = WebSocketStream<MaybeTlsStream<TcpStream>>;

async fn connect(url: &str, auth: Option<&str>) -> Result<Ws, Error> {
    let mut request = url.into_client_request().unwrap();
    if let Some(value) = auth {
        request
            .headers_mut()
            .insert("Authorization", value.parse().unwrap());
    }
    timeout(WAIT, connect_async(request))
        .await
        .unwrap()
        .map(|(ws, _)| ws)
}

async fn hello(ws: &mut Ws) -> GatewayMsg {
    let msg = ClientMsg::Hello {
        app_lookup: false,
        audio_routes: false,
        voice_replies: false,
        strict_frame: false,
        protocol: PROTOCOL_VERSION,
        stream: StreamConfig {
            geometry: StreamGeometry::new(Size::new(640, 480), Size::new(640, 480)),
            max_fps: 8.0,
            idle_fps: 1.0,
            audio: None,
            platform: "test".into(),
        },
        instructions: None,
    };
    ws.send(Message::Text(serde_json::to_string(&msg).unwrap().into()))
        .await
        .unwrap();
    let first = timeout(WAIT, ws.next()).await.unwrap().unwrap().unwrap();
    serde_json::from_str(first.to_text().unwrap()).unwrap()
}

#[tokio::test]
async fn only_an_authenticated_handshake_starts_a_session() {
    let mut g = Gateway::start("mock", true);
    let url = g.url();
    writeln!(g.child.stdin.as_mut().unwrap(), r#"{{"type":"future"}}"#).unwrap();
    writeln!(g.child.stdin.as_mut().unwrap(), "not-json").unwrap();
    assert_eq!(g.event()["type"], "error");
    for header in [
        None,
        Some("Bearer test-9ab2ee80"),
        Some("Basic test-9ab2ee81"),
    ] {
        match connect(&url, header).await {
            Err(Error::Http(r)) => assert_eq!(r.status(), 401),
            _ => panic!("expected 401"),
        }
    }
    let mut ws = connect(&url, Some(&format!("Bearer {TOKEN}")))
        .await
        .unwrap();
    let GatewayMsg::Welcome { session_id, .. } = hello(&mut ws).await else {
        panic!("no welcome")
    };
    assert_eq!(
        g.event(),
        json!({"type":"session_started","session_id":session_id})
    );
    ws.close(None).await.unwrap();
    assert_eq!(
        g.event(),
        json!({"type":"session_ended","session_id":session_id})
    );
    g.finish(true);
}

#[tokio::test]
async fn a_model_failure_ends_only_its_session() {
    let g = Gateway::start("ws://127.0.0.1:0", false);
    let mut ws = connect(&g.url(), None).await.unwrap();
    let GatewayMsg::Error { message, .. } = hello(&mut ws).await else {
        panic!("expected model failure")
    };
    let start = g.event();
    assert_eq!(start["type"], "session_started");
    assert_eq!(g.event(), json!({"type":"model_failed","message":message}));
    let _ = ws.close(None).await;
    assert_eq!(
        g.event(),
        json!({"type":"session_ended","session_id":start["session_id"]})
    );
    g.finish(true);
}

#[test]
fn bad_settings_still_end_the_event_stream() {
    Gateway::start("invalid", false).finish(false);
}
