//! The workspace's other integration tests already ask Cargo to build both
//! binaries (CARGO_BIN_EXE_kotodama and CARGO_BIN_EXE_kotodama-gateway).
#![cfg(unix)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process;
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

use kotodama_app_core::{Command, Mode, Programs, Session, Speaker, State, Status};

const WAIT: Duration = Duration::from_secs(10);

fn binary(name: &str) -> PathBuf {
    let exe = std::env::current_exe().unwrap();
    let dir = exe
        .ancestors()
        .find(|p| p.ends_with("debug") || p.ends_with("release"))
        .unwrap();
    let path = dir.join(name);
    assert!(
        path.is_file(),
        "run cargo test --locked --workspace to build {}",
        path.display()
    );
    path
}

fn script(dir: &Path, name: &str, body: &str) -> PathBuf {
    let path = dir.join(name);
    fs::write(
        &path,
        format!(
            r#"#!/bin/sh
set -eu
echo $$ >> "$0.pids"
export RUST_LOG=info
test -n "$KOTODAMA_TOKEN"
for last do :; done
test "$last" = "${{0%/*}}/kotodama.toml"
{body}
"#
        ),
    )
    .unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
    path
}

struct App {
    session: Session,
    changed: mpsc::Receiver<()>,
    dir: tempfile::TempDir,
}

impl App {
    fn new(gateway: &str, client: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("kotodama.toml");
        fs::write(
            &config,
            "[client]\nscreen='synthetic'\nlive=false\nmic=false\nspeaker=false\nkill_switch=false\n\
             [gateway]\nmodel='mock'\n",
        ).unwrap();
        let programs = Programs {
            gateway: script(dir.path(), "gateway", gateway),
            client: script(dir.path(), "client", client),
        };
        let (session, changed) = Session::new(programs, config).unwrap();
        session.start(Mode::DryRun);
        Self {
            session,
            changed,
            dir,
        }
    }

    fn real() -> Self {
        // exec keeps the PID recorded by script. Forward every argument unchanged.
        let client = format!(
            r#"
test "$1" = --keep-off-pid
test "$2" = {}
test "$5" = --dry-run
test "$6 $7 $8" = "--json --quit-on-eof --config"
exec '{}' "$@"
"#,
            process::id(),
            binary("kotodama").display()
        );
        Self::new(&real_gateway(), &client)
    }

    fn wait(&self, ready: impl Fn(&State) -> bool) -> Arc<State> {
        let deadline = Instant::now() + WAIT;
        loop {
            let s = self.session.snapshot();
            if ready(&s) {
                return s;
            }
            assert!(s.status() != Status::Failed, "{s:?}");
            assert!(
                self.changed
                    .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                    .is_ok(),
                "{s:?}"
            );
        }
    }

    fn pids(&self, who: &str) -> Vec<u32> {
        fs::read_to_string(self.dir.path().join(format!("{who}.pids")))
            .unwrap()
            .lines()
            .map(|s| s.parse().unwrap())
            .collect()
    }

    fn crash_client(&self) {
        let pid = *self.pids("client").last().unwrap();
        assert!(process::Command::new("/bin/kill")
            .arg("-KILL")
            .arg(pid.to_string())
            .status()
            .unwrap()
            .success());
    }

    fn stop(&self) {
        self.session.stop();
        self.wait(|s| s.status() == Status::NotRunning);
        for pid in self.pids("client").into_iter().chain(self.pids("gateway")) {
            gone(pid);
        }
    }
}

fn real_gateway() -> String {
    format!(
        r#"test "$1 $2 $3 $4 $5" = "--listen 127.0.0.1:0 --json --quit-on-eof --config"
exec '{}' "$@""#,
        binary("kotodama-gateway").display()
    )
}

fn gone(pid: u32) {
    let output = process::Command::new("/bin/kill")
        .arg("-0")
        .arg(pid.to_string())
        .output()
        .unwrap();
    assert!(!output.status.success(), "process {pid} left behind");
}

#[test]
fn talk_to_mock_and_stop() {
    let app = App::real();
    app.session.send(Command::Say {
        text: "say hello".into(),
    });
    let s = app.wait(|s| {
        s.conversation
            .iter()
            .any(|l| l.speaker == Speaker::Model && l.is_final && l.text == "hello")
    });
    app.stop();
    assert_eq!(s.conversation[0].text, "say hello");
    assert!(s.session_id.is_some());
    assert_eq!(s.client_version.as_deref(), Some(env!("CARGO_PKG_VERSION")));
    assert_eq!(
        s.gateway_version.as_deref(),
        Some(env!("CARGO_PKG_VERSION"))
    );
    assert_eq!(s.retry, 0);
    assert!(app
        .session
        .snapshot()
        .logs
        .iter()
        .any(|l| l.contains("dry run:")));
}

#[test]
fn restart_then_stop_during_backoff() {
    let app = App::real();
    app.wait(|s| s.status() == Status::Idle);
    app.crash_client();
    let s = app.wait(|s| s.retry == 1 && s.status() == Status::Idle);
    assert_eq!(s.mode, Mode::DryRun);
    assert_eq!(app.pids("client").len(), 2);
    gone(app.pids("client")[0]);
    gone(app.pids("gateway")[0]);
    app.crash_client();
    app.wait(|s| s.retry == 2 && s.status() == Status::Starting);
    app.stop();
    assert_eq!(app.pids("gateway").len(), 2);
}

#[test]
fn failing_gateway_and_missing_client() {
    let app = App::new("echo 'cannot bind test port' >&2; exit 17", "exit 1");
    let s = app.wait(|s| s.status() == Status::Failed);
    assert!(
        s.error.as_ref().unwrap().contains("cannot bind test port"),
        "{s:?}"
    );
    assert_eq!(s.retry, 0);
    assert!(!app.dir.path().join("client.pids").exists());
    gone(app.pids("gateway")[0]);

    let dir = tempfile::tempdir().unwrap();
    let gateway = script(dir.path(), "gateway", &real_gateway());
    let config = dir.path().join("kotodama.toml");
    let programs = Programs {
        gateway,
        client: dir.path().join("missing"),
    };
    let (session, changed) = Session::new(programs, config).unwrap();
    let app = App {
        session,
        changed,
        dir,
    };
    app.session.start(Mode::DryRun);
    let s = app.wait(|s| s.status() == Status::Failed);
    assert!(s.error.as_ref().unwrap().contains("starting client"));
    gone(app.pids("gateway")[0]);
}

#[test]
fn incompatible_client_and_last_handle_dropped() {
    let app = App::new(
        &real_gateway(),
        r#"echo '{"type":"hello","v":999,"version":"test"}'"#,
    );
    let s = app.wait(|s| s.status() == Status::Failed);
    assert!(s.error.as_ref().unwrap().contains("protocol version 999"));
    gone(app.pids("client")[0]);
    gone(app.pids("gateway")[0]);

    let app = App::real();
    app.wait(|s| s.status() == Status::Idle);
    let pids = [app.pids("client")[0], app.pids("gateway")[0]];
    drop(app.session);
    loop {
        match app.changed.recv_timeout(WAIT) {
            Ok(()) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
            Err(_) => panic!("worker did not stop"),
        }
    }
    for pid in pids {
        gone(pid);
    }
}

#[test]
fn real_gateway_reports_bind_error() {
    let busy = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let gateway = format!(
        "test \"$1\" = --listen\ntest \"$2\" = 127.0.0.1:0\nshift 2\nexec '{}' --listen {} \"$@\"",
        binary("kotodama-gateway").display(),
        busy.local_addr().unwrap()
    );
    let app = App::new(&gateway, "exit 1");
    let s = app.wait(|s| s.status() == Status::Failed);
    assert!(s.error.as_ref().unwrap().contains("os error"), "{s:?}");
    assert_eq!(app.pids("gateway").len(), 1);
    gone(app.pids("gateway")[0]);
}

const GATEWAY: &str = r#"
echo '{"type":"hello","v":1,"version":"test"}'
echo '{"type":"listening","addr":"127.0.0.1:1234"}'
read -r line || echo 'gateway EOF' >&2
"#;

#[test]
fn repeated_crash_stops_after_three_retries() {
    let app = App::new(
        GATEWAY,
        r#"
echo '{"type":"hello","v":1,"version":"test"}'
echo '{"type":"connected","session_id":"s"}'
echo '{"type":"ended","error":"connection lost"}'
"#,
    );
    let s = app.wait(|s| s.status() == Status::Failed);
    assert_eq!(s.retry, 3);
    assert!(s.error.as_ref().unwrap().contains("connection lost"));
    assert_eq!(app.pids("client").len(), 4);
    assert_eq!(app.pids("gateway").len(), 4);
    for pid in app.pids("client").into_iter().chain(app.pids("gateway")) {
        gone(pid);
    }
}

#[test]
fn tool_reply_and_orderly_shutdown() {
    let app = App::new(
        GATEWAY,
        r#"
echo '{"type":"hello","v":1,"version":"test"}'
echo '{"type":"future"}'
echo '{"type":"connected","session_id":"s"}'
echo '{"type":"tool_confirm","number":42,"name":"write","args":{},"root":"/tmp","timeout_s":30}'
read -r line
echo "$line" >&2
echo '{"type":"tool_settled","number":42}'
read -r line
test "$line" = '{"type":"quit"}'
echo 'client quit' >&2
"#,
    );
    app.wait(|s| s.status() == Status::WaitingForConfirmation);
    app.session.send(Command::ToolReply {
        number: 42,
        approved: false,
    });
    app.wait(|s| s.status() == Status::Idle);
    app.stop();
    let state = app.session.snapshot();
    let reply = state
        .logs
        .iter()
        .find_map(|l| serde_json::from_str::<serde_json::Value>(l.strip_prefix("client: ")?).ok())
        .unwrap();
    assert_eq!(
        reply,
        serde_json::json!({"type":"tool_reply","number":42,"approved":false})
    );
    assert!(state.logs.iter().any(|l| l.ends_with("client quit")));
    assert!(state.logs.iter().any(|l| l.ends_with("gateway EOF")));
}
