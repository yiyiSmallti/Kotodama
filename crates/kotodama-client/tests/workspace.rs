//! An advertised desktop directory through the actual gateway and external model wire.
use futures_util::{SinkExt, StreamExt};
use kotodama_client::capture::SyntheticScreen;
use kotodama_client::input::DryRunDriver;
use kotodama_client::workspace::Workspace;
use kotodama_client::{run, ClientConfig, ClientIo, UserInput};
use kotodama_gateway::{serve, BackendConfig, SessionConfig};
use kotodama_proto::ModelInput;
use serde_json::json;
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message;

#[tokio::test]
async fn workspace_round_trip_and_unsolicited_shell_denial() {
    tokio::time::timeout(std::time::Duration::from_secs(10), round_trip())
        .await
        .unwrap();
}

async fn round_trip() {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(tmp.path().join("sample.txt"), "desk contents").unwrap();
    let model = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let gateway = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let cfg = ClientConfig {
        workspace: Some(Workspace::new(tmp.path(), false, false).unwrap()),
        gateway_url: format!("ws://{}", gateway.local_addr().unwrap()),
        ..Default::default()
    };
    tokio::spawn(serve(
        gateway,
        SessionConfig::new(BackendConfig::Ws {
            url: format!("ws://{}", model.local_addr().unwrap()),
        }),
    ));
    let (tx, rx) = mpsc::channel(4);
    let (events, _) = mpsc::unbounded_channel();
    let client = tokio::spawn(run(
        cfg,
        Box::new(SyntheticScreen::new(320, 240)),
        Box::new(|| Ok(Box::new(DryRunDriver::new(false)))),
        ClientIo::new(rx, events),
    ));
    let mut socket = tokio_tungstenite::accept_async(model.accept().await.unwrap().0)
        .await
        .unwrap();
    tx.send(UserInput::Text("read sample".into()))
        .await
        .unwrap();
    let mut received = false;
    let mut advertised = false;
    let mut called = false;
    while let Some(Ok(message)) = socket.next().await {
        let Message::Text(body) = message else {
            continue;
        };
        match serde_json::from_str::<ModelInput>(&body).unwrap() {
            ModelInput::WorkspaceTools { tools } => {
                assert_eq!(tools, ["ls", "find", "grep", "read"]);
                advertised = true;
            }
            ModelInput::UserText { .. } => received = true,
            ModelInput::WorkspaceResult { req_id, result } if req_id == "read1" => {
                assert_eq!(result["text"], "desk contents");
                socket.send(Message::Text(json!({"type":"workspace_call","name":"bash","req_id":"deny","args":{"command":"true"},"after_interrupt":0}).to_string().into())).await.unwrap();
            }
            ModelInput::WorkspaceResult { req_id, result } => {
                assert_eq!(req_id, "deny");
                assert!(result["error"].is_string());
                tx.send(UserInput::Quit).await.unwrap();
                client.await.unwrap().unwrap();
                return;
            }
            _ => {}
        }
        if received && advertised && !called {
            called = true;
            socket.send(Message::Text(json!({"type":"workspace_call","name":"read","req_id":"read1","args":{"path":"sample.txt"},"after_interrupt":0}).to_string().into())).await.unwrap();
        }
    }
    panic!("model connection closed unexpectedly");
}
