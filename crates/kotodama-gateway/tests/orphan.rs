//! With `--quit-on-eof`, the gateway does not outlive the program that started it, however that
//! one ends.

use std::io::Read;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use kotodama_proto::record::{SessionMeta, META_FILE};
use kotodama_proto::*;
use tokio::net::TcpStream;
use tokio::time::{sleep, timeout};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

const DIR: &str = "KOTODAMA_TEST_ORPHAN_DIR";
const ADDR: &str = "KOTODAMA_TEST_ORPHAN_ADDR";

fn gateway(dir: &Path, addr: &str) -> Command {
    let config = dir.join("kotodama.toml");
    std::fs::write(&config, "").unwrap();
    let mut c = Command::new(env!("CARGO_BIN_EXE_kotodama-gateway"));
    c.args(["--listen", addr, "--model", "mock", "--config"])
        .arg(config)
        .env_remove("KOTODAMA_TOKEN")
        .arg("--record")
        .arg(dir.join("sessions"));
    c
}

/// Not a test of its own: the other tests run it as the program that starts the gateway, and kill
/// it.
#[test]
fn stands_in_for_the_app() {
    let (Ok(dir), Ok(addr)) = (std::env::var(DIR), std::env::var(ADDR)) else {
        return;
    };
    let mut gateway = gateway(Path::new(&dir), &addr)
        .arg("--quit-on-eof")
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    // Waiting closes the pipe if it is still in there.
    let _pipe = gateway.stdin.take();
    gateway.wait().unwrap();
}

/// Starts the stand-in, whose output the gateway shares.
fn app(dir: &Path, addr: &str) -> Child {
    Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "stands_in_for_the_app", "--nocapture"])
        .env(DIR, dir)
        .env(ADDR, addr)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap()
}

/// Kills the app as a crash would, without a chance to clean up. Gives what tells when nobody
/// holds its output any more, that is, when the gateway is gone, too.
fn crash(mut app: Child) -> tokio::task::JoinHandle<()> {
    let mut out = app.stdout.take().unwrap();
    app.kill().unwrap();
    app.wait().unwrap();
    tokio::task::spawn_blocking(move || {
        let _ = out.read_to_end(&mut Vec::new());
    })
}

/// An address where nobody listens.
fn free() -> String {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    l.local_addr().unwrap().to_string()
}

type Ws = WebSocketStream<MaybeTlsStream<TcpStream>>;

/// Starts a session as soon as the gateway is up.
async fn session(addr: &str) -> Ws {
    let call = async {
        loop {
            match tokio_tungstenite::connect_async(format!("ws://{addr}")).await {
                Ok((ws, _)) => return ws,
                Err(_) => sleep(Duration::from_millis(50)).await,
            }
        }
    };
    let mut ws = timeout(Duration::from_secs(20), call)
        .await
        .expect("the gateway never came up");
    let hello = ClientMsg::Hello {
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
    ws.send(Message::Text(serde_json::to_string(&hello).unwrap().into()))
        .await
        .unwrap();
    let first = timeout(Duration::from_secs(5), ws.next()).await.unwrap();
    assert!(matches!(first, Some(Ok(Message::Text(_)))), "{first:?}");
    ws
}

fn meta(dir: &Path) -> SessionMeta {
    let mut all = std::fs::read_dir(dir.join("sessions")).unwrap();
    let file = all.next().unwrap().unwrap().path().join(META_FILE);
    serde_json::from_slice(&std::fs::read(file).unwrap()).unwrap()
}

#[tokio::test]
async fn finishes_the_recording_when_the_app_crashes() {
    let (dir, addr) = (tempfile::tempdir().unwrap(), free());
    let app = app(dir.path(), &addr);
    let mut ws = session(&addr).await;
    let gone = crash(app);
    // As the client does, which loses the app at the same time.
    sleep(Duration::from_millis(500)).await;
    ws.close(None).await.unwrap();
    timeout(Duration::from_secs(4), gone)
        .await
        .expect("the gateway is still there")
        .unwrap();
    assert!(meta(dir.path()).duration_us.is_some());
}

#[tokio::test]
async fn ends_even_if_a_client_stays() {
    let (dir, addr) = (tempfile::tempdir().unwrap(), free());
    let app = app(dir.path(), &addr);
    let _ws = session(&addr).await;
    let gone = crash(app);
    timeout(Duration::from_secs(20), gone)
        .await
        .expect("the gateway is still there")
        .unwrap();
}

#[tokio::test]
async fn goes_on_without_the_flag() {
    let (dir, addr) = (tempfile::tempdir().unwrap(), free());
    let mut g = gateway(dir.path(), &addr)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    let _ws = session(&addr).await;
    sleep(Duration::from_millis(500)).await;
    let ended = g.try_wait().unwrap();
    let _ = g.kill();
    let _ = g.wait();
    assert_eq!(ended, None);
}
