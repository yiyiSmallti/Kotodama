//! A client learns why the gateway ends a session, even while it is still sending.

use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use kotodama_gateway::{serve, BackendConfig, SessionConfig};
use kotodama_proto::*;
use tokio::net::TcpListener;
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::Message;

/// Says hello, goes on sending pictures, and reads only later. Gives what it was told.
async fn told(protocol: u32) -> String {
    // Nobody listens there any more.
    let gone = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}", gone.local_addr().unwrap());
    drop(gone);
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(serve(l, SessionConfig::new(BackendConfig::Ws { url })));

    let (ws, _) = tokio_tungstenite::connect_async(format!("ws://{addr}"))
        .await
        .unwrap();
    let (mut tx, mut rx) = ws.split();
    let hello = ClientMsg::Hello {
        app_lookup: false,
        audio_routes: false,
        voice_replies: false,
        strict_frame: false,
        protocol,
        stream: StreamConfig {
            geometry: StreamGeometry::new(Size::new(640, 480), Size::new(640, 480)),
            max_fps: 8.0,
            idle_fps: 1.0,
            audio: None,
            platform: "test".into(),
        },
        instructions: None,
    };
    tx.send(Message::Text(serde_json::to_string(&hello).unwrap().into()))
        .await
        .unwrap();
    let sending = tokio::spawn(async move {
        while tx
            .send(Message::Binary(vec![0; 20_000].into()))
            .await
            .is_ok()
        {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    });
    tokio::time::sleep(Duration::from_millis(300)).await;

    let first = timeout(Duration::from_secs(5), rx.next()).await.unwrap();
    // Closed in order, not reset: a reset may take the message with it, as it does on Windows.
    let then = timeout(Duration::from_secs(5), rx.next()).await.unwrap();
    assert!(matches!(then, Some(Ok(Message::Close(_)))), "{then:?}");
    sending.abort();
    let Some(Ok(Message::Text(t))) = first else {
        panic!("not told why: {first:?}");
    };
    match serde_json::from_str(&t).unwrap() {
        GatewayMsg::Error { message, .. } => message,
        m => panic!("{m:?}"),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_client_hears_that_the_model_is_gone() {
    let m = told(PROTOCOL_VERSION).await;
    assert!(m.starts_with("model backend unavailable"), "{m}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_client_hears_that_its_protocol_is_wrong() {
    let m = told(PROTOCOL_VERSION + 1).await;
    assert!(m.contains("not supported"), "{m}");
}
