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
if [ "$last" != "${{0%/*}}/kotodama.toml" ]; then
    test "${{0##*/}}" = client
    test "$(wc -l < "$0.pids")" -gt 1
    test "$5" = --dry-run
    test -f "$last"
fi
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
        Self::configured(gateway, client, "mic=false", Mode::DryRun)
    }

    fn configured(gateway: &str, client: &str, audio: &str, mode: Mode) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("kotodama.toml");
        fs::write(
            &config,
            format!("[client]\nscreen='synthetic'\nlive=false\n{audio}\nspeaker=false\nkill_switch=false\n\
             [gateway]\nmodel='mock'\n"),
        ).unwrap();
        let programs = Programs {
            gateway: script(dir.path(), "gateway", gateway),
            client: script(dir.path(), "client", client),
        };
        let (session, changed) = Session::new(programs, config).unwrap();
        session.start(mode);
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

// Only shell stand-ins. No socket, audio file, microphone or desktop is used.
const CONNECTED: &str = r#"
echo '{"type":"hello","v":1,"version":"test"}'
echo '{"type":"connected","session_id":"first"}'
"#;
const LOST: &str = r#"echo '{"type":"ended","error":"connection lost"}'"#;

fn expect_audio_restart(app: &App, retry: usize, gateways: usize) {
    let state = app.wait(|s| s.status() == Status::Failed);
    let message = state.error.as_deref().unwrap();
    assert!(message.contains("手动重新开始会话"), "{message}");
    assert!(!message.contains("private.wav"));
    assert_eq!(state.retry, retry);
    assert_eq!(app.pids("gateway").len(), gateways);
    assert_eq!(app.pids("client").len(), 1);
}

fn disconnect_after_disabling_audio(source: &str) {
    let client = format!(
        r#"{CONNECTED}
echo '{{"type":"mic","available":false,"on":false}}'
printf '[client]\nmic=false\n' > "$last"
{LOST}"#
    );
    let app = App::configured(GATEWAY, &client, source, Mode::DryRun);
    expect_audio_restart(&app, 0, 1);
}

#[test]
fn reconnect_remembers_initial_mic_even_if_disabled_before_disconnect() {
    disconnect_after_disabling_audio("mic=true");
}

#[test]
fn reconnect_remembers_initial_audio_file_even_if_removed_before_disconnect() {
    disconnect_after_disabling_audio("audio_file='private.wav'");
}

#[test]
fn reconnect_remembers_an_audio_source_reported_by_the_first_client() {
    let client = format!(
        r#"{CONNECTED}
echo '{{"type":"mic","available":true,"on":true}}'
echo '{{"type":"mic","available":false,"on":false}}'
{LOST}"#
    );
    let app = App::new(GATEWAY, &client);
    expect_audio_restart(&app, 0, 1);
}

#[test]
fn reconnect_paused_mic_stays_stopped_and_keeps_the_last_allowance() {
    let client = format!(
        r#"{CONNECTED}
echo '{{"type":"usage","elapsed_s":60,"budget_s":60,"actions":2,"paused":true}}'
{LOST}"#
    );
    let app = App::configured(GATEWAY, &client, "mic=true", Mode::DryRun);
    expect_audio_restart(&app, 0, 1);
    let usage = app.session.snapshot().usage.unwrap();
    assert!(usage.paused);
    assert_eq!(
        (usage.elapsed_s, usage.budget_s, usage.actions),
        (60, 60, 2)
    );
}

#[test]
fn reconnect_checks_new_audio_before_launching_a_second_gateway() {
    for source in ["mic=true", "audio_file=\"private.wav\""] {
        let client = format!(
            r#"{CONNECTED}
printf '[client]\n{source}\n' > "$last"
{LOST}"#
        );
        let app = App::new(GATEWAY, &client);
        expect_audio_restart(&app, 1, 1);
    }
}

#[test]
fn reconnect_rechecks_audio_after_gateway_start_before_launching_the_client() {
    for source in ["mic=true", "audio_file=\"private.wav\""] {
        let gateway = format!(
            r#"
if [ -f "$0.started" ]; then
    printf '[client]\n{source}\n' > "$last"
fi
: > "$0.started"
{GATEWAY}"#
        );
        let app = App::new(&gateway, &format!("{CONNECTED}{LOST}"));
        expect_audio_restart(&app, 1, 2);
    }
}

fn text_reconnect(edit: &str) -> App {
    let client = format!(
        r#"
if [ "$5" = --live ]; then
    {CONNECTED}
    {LOST}
    exit 0
fi
test "$5" = --dry-run
test "$last" != "${{0%/*}}/kotodama.toml"
{edit}
grep -q '^mic = false$' "$last"
grep -q '^speaker = false$' "$last"
grep -q '^kill_switch = false$' "$last"
if grep -qE 'audio_file|\[gateway\]|private-token' "$last"; then exit 1; fi
echo "$last" > "$0.retry-path"
{CONNECTED}
read -r line
"#
    );
    App::configured(
        GATEWAY,
        &client,
        "mic=false\ngateway='ws://localhost/?key=private-token'",
        Mode::Live,
    )
}

#[test]
fn reconnect_text_only_uses_checked_dry_run_settings_and_cleans_up() {
    let app = text_reconnect("");
    let state = app.wait(|s| s.retry == 1 && s.status() == Status::Idle);
    assert_eq!(state.mode, Mode::DryRun);
    assert_eq!(app.pids("client").len(), 2);
    let path = fs::read_to_string(app.dir.path().join("client.retry-path")).unwrap();
    assert!(!Path::new(path.trim()).exists());
    app.stop();
}

#[test]
fn reconnect_late_audio_edit_never_reaches_client_or_publishes_connected() {
    for source in ["mic=true", "audio_file=\"private.wav\""] {
        let app = text_reconnect(&format!(
            r#"printf '[client]\n{source}\n' > "${{0%/*}}/kotodama.toml""#
        ));
        let state = app.wait(|s| {
            assert!(!(s.retry > 0 && s.session_id.is_some()));
            s.status() == Status::Failed
        });
        assert!(state.error.as_deref().unwrap().contains("手动重新开始会话"));
        assert_eq!(state.retry, 1);
        assert_eq!(app.pids("client").len(), 2);
        let path = fs::read_to_string(app.dir.path().join("client.retry-path")).unwrap();
        assert!(!Path::new(path.trim()).exists());
    }
}

#[test]
fn reconnect_text_only_still_respects_a_paused_budget() {
    let client = format!(
        r#"{CONNECTED}
echo '{{"type":"usage","elapsed_s":60,"budget_s":60,"actions":0,"paused":true}}'
{LOST}"#
    );
    let app = App::new(GATEWAY, &client);
    let state = app.wait(|s| s.status() == Status::Failed);
    assert!(state.usage.unwrap().paused);
    assert!(state.error.as_deref().unwrap().contains("connection lost"));
    assert_eq!(state.retry, 0);
    assert_eq!(app.pids("gateway").len(), 1);
    assert_eq!(app.pids("client").len(), 1);
}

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
