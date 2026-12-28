//! The app at one end of the client, a gateway we can question at the other.

use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use kotodama_proto::{Action, ClientMsg, GatewayMsg};
use serde_json::{json, Value};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::handshake::server::{ErrorResponse, Request, Response};
use tokio_tungstenite::{tungstenite::Message, WebSocketStream};

const TOKEN: &str = "test-client-5b8bc8";
const WAIT: Duration = Duration::from_secs(10);

struct Client {
    child: Child,
    lines: mpsc::Receiver<String>,
    _config: tempfile::NamedTempFile,
    log: tempfile::NamedTempFile,
}

impl Drop for Client {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Client {
    fn start(url: &str, auth: bool, workspace: Option<&Path>) -> Self {
        let log = tempfile::NamedTempFile::new().unwrap();
        let config = tempfile::NamedTempFile::new().unwrap();
        let mut command = Command::new(env!("CARGO_BIN_EXE_kotodama"));
        command.env_remove("KOTODAMA_TOKEN");
        if let Some(root) = workspace {
            command
                .arg("--workspace")
                .arg(root)
                .arg("--workspace-write");
        }
        if auth {
            command
                .env("KOTODAMA_TOKEN", TOKEN)
                .env("RUST_LOG", "trace");
        }
        let mut child = command
            .args([
                "--json",
                "--quit-on-eof",
                "--keep-off-pid",
                "7",
                "--keep-off-pid",
                "8",
                "--screen",
                "synthetic",
                "--dry-run",
                "--no-speaker",
                "--gateway",
                url,
                "--config",
            ])
            .arg(config.path())
            .stderr(log.reopen().unwrap())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let out = child.stdout.take().unwrap();
        let (tx, lines) = mpsc::channel();
        let client = Self {
            child,
            lines,
            _config: config,
            log,
        };
        std::thread::spawn(move || {
            for line in BufReader::new(out).lines() {
                if tx.send(line.unwrap()).is_err() {
                    break;
                }
            }
        });
        assert_eq!(
            client.event(),
            json!({"type":"hello","v":1,"version":env!("CARGO_PKG_VERSION")})
        );
        client
    }

    fn event(&self) -> Value {
        let line = self.lines.recv_timeout(WAIT).unwrap();
        assert!(!line.contains(TOKEN));
        serde_json::from_str(&line).unwrap_or_else(|e| panic!("{e}: {line}"))
    }

    fn command(&mut self, command: Value) {
        writeln!(self.child.stdin.as_mut().unwrap(), "{command}").unwrap();
    }

    fn finish(&mut self) {
        assert_eq!(self.event(), json!({"type":"ended"}));
        self.exited(true);
    }

    fn exited(&mut self, success: bool) {
        assert_eq!(
            self.lines.recv_timeout(WAIT),
            Err(mpsc::RecvTimeoutError::Disconnected)
        );
        assert_eq!(self.child.wait().unwrap().success(), success);
        let log = std::fs::read_to_string(self.log.path()).unwrap();
        assert!(!log.contains(TOKEN), "token in log");
    }

    fn ready(&self) {
        #[cfg(target_os = "macos")]
        for name in ["screen", "accessibility", "microphone"] {
            let event = self.event();
            assert_eq!(event["type"], "permission");
            assert_eq!(event["name"], name);
            assert!(event["granted"].is_boolean());
        }
        assert_eq!(
            self.event(),
            json!({"type":"mic","available":false,"on":false})
        );
        assert_eq!(
            self.event(),
            json!({"type":"speaker","available":false,"on":false})
        );
    }
}

type Ws = WebSocketStream<TcpStream>;

async fn send(ws: &mut Ws, msg: GatewayMsg) {
    ws.send(Message::Text(serde_json::to_string(&msg).unwrap().into()))
        .await
        .unwrap();
}

/// Skip video and heartbeats, but never skip an answer.
async fn read(ws: &mut Ws) -> ClientMsg {
    timeout(WAIT, async {
        loop {
            if let Message::Text(t) = ws.next().await.unwrap().unwrap() {
                let msg = serde_json::from_str(&t).unwrap();
                if !matches!(msg, ClientMsg::Ping { .. }) {
                    return msg;
                }
            }
        }
    })
    .await
    .unwrap()
}

async fn connected() -> (Client, Ws) {
    connect(None).await
}

async fn connect(workspace: Option<&Path>) -> (Client, Ws) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let client = Client::start(
        &format!("ws://{}", listener.local_addr().unwrap()),
        false,
        workspace,
    );
    let (tcp, _) = timeout(WAIT, listener.accept()).await.unwrap().unwrap();
    let mut ws = timeout(WAIT, tokio_tungstenite::accept_async(tcp))
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(read(&mut ws).await, ClientMsg::Hello { .. }));
    if workspace.is_some() {
        assert!(
            matches!(read(&mut ws).await, ClientMsg::WorkspaceTools { tools } if tools.contains(&"write".into()))
        );
    }
    send(
        &mut ws,
        GatewayMsg::Welcome {
            audio_routes: false,
            strict_frame: false,
            session_id: "s".into(),
            protocol: 1,
        },
    )
    .await;
    client.ready();
    assert_eq!(client.event(), json!({"type":"connected","session_id":"s"}));
    (client, ws)
}

fn question(id: &str) -> GatewayMsg {
    GatewayMsg::ConfirmAction {
        action_id: id.into(),
        action: Action::TypeText { text: "字".into() },
        reason: "先问".into(),
    }
}

#[tokio::test]
async fn say_is_never_an_answer() {
    let (mut client, mut ws) = connected().await;
    send(&mut ws, question("a")).await;
    assert_eq!(
        client.event(),
        json!({"type":"confirm","action_id":"a",
        "action":{"type":"type_text","text":"字"},"reason":"先问",
        "question":"输入「字」？","yes":"输入","no":"不输"})
    );
    for text in [" 你好\n下一行\n", "y", "好", "/quit"] {
        client.command(json!({"type":"say","text":text,"extra":true}));
        let msg = read(&mut ws).await;
        assert!(
            matches!(&msg, ClientMsg::UserText { text: got, .. } if got == text),
            "{msg:?}"
        );
    }
    client.command(json!({"type":"confirm","action_id":"a","approved":false}));
    assert_eq!(
        read(&mut ws).await,
        ClientMsg::ConfirmReply {
            action_id: "a".into(),
            approved: false
        }
    );
    assert_eq!(client.event(), json!({"type":"settled","action_id":"a"}));
    client.command(json!({"type":"quit"}));
    client.finish();
}

#[tokio::test]
async fn questions_close_once() {
    let (mut client, mut ws) = connected().await;
    send(&mut ws, question("a")).await;
    assert_eq!(client.event()["action_id"], "a");
    send(&mut ws, question("b")).await;
    assert_eq!(client.event(), json!({"type":"settled","action_id":"a"}));
    assert_eq!(client.event()["action_id"], "b");
    for (id, approved) in [("a", true), ("b", false), ("b", true)] {
        client.command(json!({"type":"confirm","action_id":id,"approved":approved}));
    }
    assert_eq!(
        read(&mut ws).await,
        ClientMsg::ConfirmReply {
            action_id: "b".into(),
            approved: false
        }
    );
    assert_eq!(client.event(), json!({"type":"settled","action_id":"b"}));
    send(&mut ws, question("c")).await;
    assert_eq!(client.event()["action_id"], "c");
    send(
        &mut ws,
        GatewayMsg::Cancel {
            action_ids: vec![],
            reason: "cut".into(),
        },
    )
    .await;
    assert_eq!(client.event(), json!({"type":"settled","action_id":"c"}));
    assert_eq!(client.event(), json!({"type":"cancelled","reason":"cut"}));
    client.command(json!({"type":"confirm","action_id":"c","approved":true}));
    client.command(json!({"type":"stop"}));
    assert!(matches!(
        read(&mut ws).await,
        ClientMsg::Stop { reason: None, .. }
    ));
    send(&mut ws, question("d")).await;
    assert_eq!(client.event()["action_id"], "d");
    drop(client.child.stdin.take());
    assert_eq!(client.event(), json!({"type":"settled","action_id":"d"}));
    client.finish();
}

#[tokio::test]
async fn bad_lines_do_not_end_the_session() {
    let (mut client, mut ws) = connected().await;
    client.command(json!({"type":"future","more":[1,2]}));
    client
        .child
        .stdin
        .as_mut()
        .unwrap()
        .write_all(b"{\n\xff\n")
        .unwrap();
    client.command(json!({"type":"say"}));
    client.command(json!(["quit"]));
    for _ in 0..4 {
        let event = client.event();
        assert_eq!(event["type"], "error");
        assert!(event["message"].is_string());
    }
    client.command(json!({"type":"listen","on":false}));
    assert_eq!(
        client.event(),
        json!({"type":"mic","available":false,"on":false})
    );
    assert!(matches!(read(&mut ws).await, ClientMsg::Stop { reason: Some(r), .. } if r=="muted"));
    assert_eq!(client.event(), json!({"type":"island_stop","muted":true}));
    send(
        &mut ws,
        GatewayMsg::UserTranscript {
            text: "你好".into(),
            is_final: false,
        },
    )
    .await;
    send(
        &mut ws,
        GatewayMsg::AssistantText {
            text: "第一行\n第二行".into(),
            is_final: true,
        },
    )
    .await;
    send(&mut ws, GatewayMsg::TurnDone).await;
    assert_eq!(
        client.event(),
        json!({"type":"user_text","text":"你好","final":false})
    );
    assert_eq!(
        client.event(),
        json!({"type":"model_text","text":"第一行\n第二行","final":true})
    );
    assert_eq!(client.event(), json!({"type":"turn_done"}));
    client.command(json!({"type":"quit"}));
    client.finish();
}

#[tokio::test]
async fn speaker_commands_without_an_output_report_unavailable_and_leave_review_open() {
    let (mut client, mut ws) = connected().await;
    send(&mut ws, question("audio")).await;
    assert_eq!(client.event()["action_id"], "audio");
    for on in [false, true] {
        client.command(json!({"type":"speaker","on":on}));
        assert_eq!(
            client.event(),
            json!({"type":"speaker","available":false,"on":false})
        );
    }
    client.command(json!({"type":"confirm","action_id":"audio","approved":true}));
    assert_eq!(
        read(&mut ws).await,
        ClientMsg::ConfirmReply {
            action_id: "audio".into(),
            approved: true,
        }
    );
    assert_eq!(
        client.event(),
        json!({"type":"settled","action_id":"audio"})
    );
    client.command(json!({"type":"quit"}));
    client.finish();
}

#[tokio::test]
async fn actions_report_work_and_results() {
    let (mut client, mut ws) = connected().await;
    let action = Action::Wait { duration_ms: 20 };
    send(
        &mut ws,
        GatewayMsg::Action {
            strict_frame: false,
            action_id: "a".into(),
            action: action.clone(),
            frame_seq: None,
            crop: None,
        },
    )
    .await;
    assert_eq!(
        client.event(),
        json!({"type":"action","action_id":"a","action":action})
    );
    assert_eq!(client.event(), json!({"type":"working","on":true}));
    assert_eq!(
        client.event(),
        json!({"type":"action_result","action_id":"a","status":"done","error":null})
    );
    assert_eq!(client.event(), json!({"type":"working","on":false}));
    send(
        &mut ws,
        GatewayMsg::Action {
            strict_frame: false,
            action_id: "b".into(),
            action,
            frame_seq: None,
            crop: Some("gone".into()),
        },
    )
    .await;
    assert_eq!(client.event()["action_id"], "b");
    let failure = client.event();
    assert_eq!(failure["type"], "action_result");
    assert_eq!(failure["status"], "failed");
    assert!(failure["error"].as_str().unwrap().contains("gone"));
    client.command(json!({"type":"quit"}));
    client.finish();
}

#[tokio::test]
async fn bearer_is_sent_but_never_logged_even_at_trace() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut client = Client::start(
        &format!("ws://{}", listener.local_addr().unwrap()),
        true,
        None,
    );
    client.ready();
    let (tcp, _) = timeout(WAIT, listener.accept()).await.unwrap().unwrap();
    let deny = |req: &Request, _: Response| {
        assert_eq!(req.headers()["authorization"], format!("Bearer {TOKEN}"));
        let mut response = ErrorResponse::new(None);
        *response.status_mut() = tokio_tungstenite::tungstenite::http::StatusCode::UNAUTHORIZED;
        Err(response)
    };
    let result = timeout(WAIT, tokio_tungstenite::accept_hdr_async(tcp, deny))
        .await
        .unwrap();
    assert!(result.is_err());
    let end = client.event();
    assert_eq!(end["type"], "ended");
    assert!(end["error"].as_str().unwrap().contains("401"));
    client.exited(false);
}

#[tokio::test]
async fn quitting_reports_the_last_cancellation_before_ended() {
    let (mut client, mut ws) = connected().await;
    send(
        &mut ws,
        GatewayMsg::Action {
            strict_frame: false,
            action_id: "long".into(),
            action: Action::Wait { duration_ms: 30000 },
            frame_seq: None,
            crop: None,
        },
    )
    .await;
    assert_eq!(client.event()["type"], "action");
    assert_eq!(client.event(), json!({"type":"working","on":true}));
    client.command(json!({"type":"quit"}));
    let result = client.event();
    assert_eq!(result["type"], "action_result");
    assert_eq!(result["status"], "cancelled");
    assert_eq!(client.event(), json!({"type":"working","on":false}));
    client.finish();
}

async fn ask_to_write(ws: &mut Ws, client: &Client, root: &Path, number: u64) {
    let args = json!({"path":"test","content":"一\n二"});
    send(
        ws,
        GatewayMsg::WorkspaceCall {
            req_id: number.to_string(),
            name: "write".into(),
            args: args.clone(),
            after_interrupt: 0,
        },
    )
    .await;
    assert_eq!(
        client.event(),
        json!({"type":"tool_confirm","number":number,
        "name":"write","args":args,"root":root.canonicalize().unwrap(),"timeout_s":30})
    );
}

#[tokio::test]
async fn tool_replies_are_numbered_and_count_once() {
    let tmp = tempfile::tempdir().unwrap();
    let (mut client, mut ws) = connect(Some(tmp.path())).await;
    for (number, approved) in [(1, false), (2, true)] {
        ask_to_write(&mut ws, &client, tmp.path(), number).await;
        for (n, yes) in [
            (number - 1, !approved),
            (number + 1, !approved),
            (number, approved),
            (number, !approved),
        ] {
            client.command(json!({"type":"tool_reply","number":n,"approved":yes}));
        }
        assert_eq!(
            client.event(),
            json!({"type":"tool_settled","number":number})
        );
        let ClientMsg::WorkspaceResult { req_id, result } = read(&mut ws).await else {
            panic!()
        };
        assert_eq!(req_id, number.to_string());
        if approved {
            assert_eq!(result, json!({"dry_run":true}));
        } else {
            assert!(result["error"].is_string());
        }
    }
    client.command(json!({"type":"quit"}));
    client.finish();
    assert!(!tmp.path().join("test").exists());
}

#[tokio::test]
async fn tool_questions_close_on_interrupt_and_exit() {
    let tmp = tempfile::tempdir().unwrap();
    let (mut client, mut ws) = connect(Some(tmp.path())).await;
    ask_to_write(&mut ws, &client, tmp.path(), 1).await;
    // A new turn cancels the old one. Even the terminal command is just text.
    client.command(json!({"type":"say","text":"/allow-tool 1"}));
    assert!(matches!(read(&mut ws).await,ClientMsg::UserText {text,..} if text=="/allow-tool 1"));
    assert_eq!(client.event(), json!({"type":"tool_settled","number":1}));
    ask_to_write(&mut ws, &client, tmp.path(), 2).await;
    send(
        &mut ws,
        GatewayMsg::Cancel {
            action_ids: vec![],
            reason: "cut".into(),
        },
    )
    .await;
    assert_eq!(client.event(), json!({"type":"tool_settled","number":2}));
    assert_eq!(client.event(), json!({"type":"cancelled","reason":"cut"}));
    client.command(json!({"type":"tool_reply","number":2,"approved":true}));
    client.command(json!({"type":"stop"}));
    assert!(matches!(read(&mut ws).await, ClientMsg::Stop { .. }));
    ask_to_write(&mut ws, &client, tmp.path(), 3).await;
    drop(client.child.stdin.take());
    assert_eq!(client.event(), json!({"type":"tool_settled","number":3}));
    client.finish();
}

#[cfg(not(feature = "native"))]
#[tokio::test]
async fn keep_off_without_window_apis_fails_closed() {
    let (mut client, mut ws) = connected().await;
    send(
        &mut ws,
        GatewayMsg::Action {
            strict_frame: false,
            action_id: "a".into(),
            action: Action::TypeText {
                text: "test".into(),
            },
            frame_seq: None,
            crop: None,
        },
    )
    .await;
    assert_eq!(client.event()["type"], "action");
    assert_eq!(client.event()["type"], "working");
    let result = client.event();
    assert_eq!(result["status"], "failed");
    assert!(result["error"].as_str().unwrap().contains("no window API"));
    assert_eq!(client.event(), json!({"type":"working","on":false}));
    client.command(json!({"type":"quit"}));
    client.finish();
}
