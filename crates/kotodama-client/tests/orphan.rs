//! With `--quit-on-eof`, the client does not outlive the program that started it, however that one
//! ends.

use std::io::Read;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use futures_util::StreamExt;
use tokio::net::{TcpListener, TcpStream};
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::Message;

const URL: &str = "KOTODAMA_TEST_ORPHAN_URL";

/// Not a test of its own: the other tests run it as the program that starts the client, and kill it.
#[test]
fn stands_in_for_the_app() {
    let Ok(url) = std::env::var(URL) else { return };
    let config = tempfile::NamedTempFile::new().unwrap();
    let mut client = Command::new(env!("CARGO_BIN_EXE_kotodama"))
        .args(["--screen", "synthetic", "--quit-on-eof", "--gateway", &url])
        .arg("--config")
        .arg(config.path())
        .env_remove("KOTODAMA_TOKEN")
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    // Waiting closes the pipe if it is still in there.
    let _pipe = client.stdin.take();
    client.wait().unwrap();
}

/// Starts the stand-in, whose output the client shares.
fn app(l: &TcpListener) -> Child {
    Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "stands_in_for_the_app", "--nocapture"])
        .env(URL, format!("ws://{}", l.local_addr().unwrap()))
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap()
}

/// Kills the app as a crash would, without a chance to clean up. Gives what tells when nobody
/// holds its output any more, that is, when the client is gone, too.
fn crash(mut app: Child) -> tokio::task::JoinHandle<Duration> {
    let mut out = app.stdout.take().unwrap();
    app.kill().unwrap();
    app.wait().unwrap();
    let start = Instant::now();
    tokio::task::spawn_blocking(move || {
        let _ = out.read_to_end(&mut Vec::new());
        start.elapsed()
    })
}

async fn caller(l: &TcpListener) -> TcpStream {
    let c = timeout(Duration::from_secs(20), l.accept()).await;
    c.expect("the client never called").unwrap().0
}

#[tokio::test]
async fn ends_in_order_when_the_app_crashes() {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let app = app(&l);
    let mut ws = tokio_tungstenite::accept_async(caller(&l).await)
        .await
        .unwrap();
    // It streams, and goes on doing so while the app lives.
    for _ in 0..5 {
        ws.next().await.unwrap().unwrap();
    }
    let gone = crash(app);
    let bye = async {
        loop {
            match ws.next().await {
                Some(Ok(Message::Close(_))) => return,
                Some(Ok(_)) => {}
                other => panic!("no goodbye: {other:?}"),
            }
        }
    };
    timeout(Duration::from_secs(10), bye).await.unwrap();
    timeout(Duration::from_secs(10), gone)
        .await
        .expect("the client is still there")
        .unwrap();
}

#[tokio::test]
async fn ends_even_if_the_session_hangs() {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let app = app(&l);
    // Takes the call and says nothing, so the client waits for the handshake.
    let _silent = caller(&l).await;
    let gone = crash(app);
    let took = timeout(Duration::from_secs(20), gone)
        .await
        .expect("the client is still there")
        .unwrap();
    // It did have its chance to end in order.
    assert!(took > Duration::from_secs(4), "{took:?}");
}
