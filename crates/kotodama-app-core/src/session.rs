use std::env;
use std::io::{self, Write};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};
use std::sync::{mpsc, Arc, Mutex};
use std::time::Duration;

use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWriteExt, BufReader};
use tokio::process::{Child, Command as Program};
use tokio::sync::mpsc::{self as channel, UnboundedReceiver, UnboundedSender};
use tokio::time::{sleep_until, timeout, Instant};

use crate::settings::Settings;
use crate::{Command, Event, Mode, State};

const START: Duration = Duration::from_secs(10);
const STOP: Duration = Duration::from_secs(6);
const RETRIES: usize = 3;
const GATEWAY: &str = "gateway";
const CLIENT: &str = "client";
const AUDIO_RESTART: &str =
    "会话涉及麦克风或音频文件，已停止自动重连。请确认音频设置后手动重新开始会话。";

fn closed_stdout(state: &State, who: &str, status: Option<ExitStatus>) -> String {
    let mut message = format!("{who} closed stdout");
    if let Some(status) = status {
        message.push_str(&format!(" ({status})"));
    }
    // The visible log spans attempts. Only attach this helper's diagnostics
    // from the attempt that just ended, including output drained on shutdown.
    let prefix = format!("{who}: ");
    for line in state
        .connection_logs()
        .rev()
        .filter(|line| line.starts_with(&prefix))
        .take(3)
    {
        message.push('\n');
        message.push_str(line);
    }
    message
}

pub struct Programs {
    pub gateway: PathBuf,
    pub client: PathBuf,
}

impl Programs {
    pub fn beside_app() -> io::Result<Self> {
        // On a case-insensitive volume a sibling named kotodama would be the app itself.
        let mut dir = env::current_exe()?;
        dir.pop();
        if cfg!(target_os = "macos") {
            dir.pop(); // Contents/MacOS
            dir.push("Helpers");
        } else {
            dir.push("nsh/assets/bin");
        }
        let program = |name: &str| dir.join(format!("{name}{}", env::consts::EXE_SUFFIX));
        Ok(Self {
            gateway: program("kotodama-gateway"),
            client: program("kotodama"),
        })
    }
}

/// A folder explicitly chosen in the app. Never read it from a project config.
#[derive(Clone, PartialEq, Eq)]
pub struct WorkspaceFolder {
    root: PathBuf,
    pub write: bool,
}

impl WorkspaceFolder {
    pub fn select(path: &Path) -> Result<Self, &'static str> {
        let root = path.canonicalize().map_err(|_| "无法访问所选文件夹。")?;
        if !root.is_dir()
            || root.parent().is_none()
            || env::home_dir()
                .and_then(|home| home.canonicalize().ok())
                .is_some_and(|home| home.starts_with(&root))
        {
            return Err("请选择一个具体项目文件夹，不能选择整个个人目录或磁盘。");
        }
        Ok(Self { root, write: false })
    }
    pub fn root(&self) -> &Path {
        &self.root
    }
}

pub struct WorkspaceGrant {
    pub folder: WorkspaceFolder,
    pub reviewed: Arc<Settings>,
}

impl WorkspaceGrant {
    fn check(&self, settings: &Settings, mode: Mode) -> Result<(), Failure> {
        let g = settings.gateway();
        if mode != Mode::Live
            || !settings.client().live
            || g.model != "direct"
            || g.unsafe_allow_all
            || g.teaching
            || self.reviewed.gateway() != g
            || self.reviewed.client() != settings.client()
            || self.folder.root.canonicalize().as_ref().ok() != Some(&self.folder.root)
            || !self.folder.root.is_dir()
        {
            return Err(Failure::Fatal(
                "工作区或会话设置有变化，请重新选择文件夹。".into(),
            ));
        }
        Ok(())
    }
    fn configure(&self, cmd: &mut Program) {
        cmd.arg("--workspace").arg(&self.folder.root);
        if self.folder.write {
            cmd.arg("--workspace-write");
        }
    }
}

enum Request {
    Start(Mode, Option<WorkspaceGrant>),
    Send(Command),
    MissedDraft { id: u64 },
    Continue { id: u64, listen: bool },
    FinishMicResume { id: u64, allowed: bool },
}

/// The last handle closes the command channel, including during startup or backoff.
/// The worker owns both processes until they have been reaped.
#[derive(Clone)]
pub struct Session {
    requests: UnboundedSender<Request>,
    state: Arc<Mutex<Arc<State>>>,
}

impl Session {
    /// Notifications coalesce. Read a fresh snapshot on each notification.
    pub fn new(programs: Programs, config: PathBuf) -> io::Result<(Self, mpsc::Receiver<()>)> {
        let (requests, input) = channel::unbounded_channel();
        let (changed, notifications) = mpsc::sync_channel(1);
        let state = Arc::new(Mutex::new(Arc::new(State::default())));
        let worker = Worker {
            programs,
            config,
            input,
            changed,
            state: state.clone(),
        };
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        std::thread::Builder::new()
            .name("kotodama-session".into())
            .spawn(move || {
                runtime.block_on(worker.run());
            })?;
        Ok((Self { requests, state }, notifications))
    }

    pub fn snapshot(&self) -> Arc<State> {
        self.state.lock().unwrap().clone()
    }

    pub fn start(&self, mode: Mode) {
        self.start_with_workspace(mode, None);
    }

    pub fn start_with_workspace(&self, mode: Mode, workspace: Option<WorkspaceGrant>) {
        let _ = self.requests.send(Request::Start(mode, workspace));
    }

    /// End the whole session. Command::Stop only interrupts the current action.
    pub fn stop(&self) {
        self.send(Command::Quit);
    }

    pub fn send(&self, command: Command) {
        let mut state = self.state.lock().unwrap();
        if matches!(command, Command::ContinueBudget) {
            self.continue_budget(&state, false);
        } else if state.accepts(&command) {
            // A receipt for a previous clear can arrive before the worker
            // writes this stop or correction. Revoke the old stamp now.
            if state.paused_note.is_some()
                && match &command {
                    Command::Stop | Command::Quit => true,
                    Command::Say { text } | Command::Submit { text, .. } => {
                        !crate::handoff::preserves_note(text)
                    }
                    _ => false,
                }
            {
                Arc::make_mut(&mut state).paused_note = None;
            }
            // A stop revokes the continuation itself. Muting only revokes
            // permission to reopen the mic, even if a reply is queued.
            if (state.budget_paused() || state.resume_mic)
                && matches!(command, Command::Stop | Command::Quit)
            {
                Arc::make_mut(&mut state).cancel_mic_resume();
            } else if state.resume_mic && matches!(command, Command::Listen { on: false }) {
                Arc::make_mut(&mut state).resume_mic = false;
            }
            let _ = self.requests.send(Request::Send(command));
        } else if let Command::Say { text } = command {
            self.missed_draft(&state, &text);
        }
    }

    /// The budget pause won a race with Send. Only disarm the exact pause
    /// observed by this editor, without ever queuing the draft itself.
    pub fn missed_draft(&self, paused: &State, text: &str) {
        if paused.budget_paused() && !text.trim().is_empty() && paused.changes_task(text) {
            let _ = self.requests.send(Request::MissedDraft {
                id: paused.resume_id,
            });
        }
    }

    /// Bind the request to the pause the user saw. Both paths send exactly
    /// the same ContinueBudget command to the client.
    pub fn continue_budget(&self, paused: &State, listen: bool) {
        if paused.accepts(&Command::ContinueBudget) && (!listen || paused.can_listen()) {
            let _ = self.requests.send(Request::Continue {
                id: paused.resume_id,
                listen,
            });
        }
    }

    /// Return the UI's live permission check for this specific unpause.
    pub fn finish_mic_resume(&self, id: u64, allowed: bool) {
        let _ = self.requests.send(Request::FinishMicResume { id, allowed });
    }
}

struct Worker {
    programs: Programs,
    config: PathBuf,
    input: UnboundedReceiver<Request>,
    changed: mpsc::SyncSender<()>,
    state: Arc<Mutex<Arc<State>>>,
}

enum Failure {
    Fatal(String),
    Lost(String),
}

struct Attempt {
    workspace: Option<WorkspaceGrant>,
    pinned: Option<tempfile::TempPath>,
    mode: Mode,
    reconnect: bool,
    // Remember the source even after mute, shutdown or an edit to the file.
    audio: bool,
    connected: Option<Instant>,
}

fn has_audio(settings: &Settings) -> bool {
    settings.client().mic || settings.client().audio_file.is_some()
}

fn text_only_settings(path: &Path) -> Result<Settings, Failure> {
    let settings =
        Settings::load(path).map_err(|e| Failure::Fatal(format!("configuration: {e}")))?;
    if has_audio(&settings) {
        return Err(Failure::Fatal(AUDIO_RESTART.into()));
    }
    Ok(settings)
}

// The client reads --config after spawn. Rechecking the shared path alone
// would still let an edit between the check and that read enable recording.
fn reconnect_config(path: &Path) -> Result<tempfile::TempPath, Failure> {
    let settings = text_only_settings(path)?;
    // Only [client] is needed. The loopback --gateway flag overrides its
    // configured address, which may contain credentials.
    let mut client = settings.client().clone();
    client.gateway.clear();
    let text = client.to_toml();
    if text.is_empty() {
        return Err(Failure::Fatal(
            "无法生成重连配置，请手动重新开始会话。".into(),
        ));
    }
    let mut file = tempfile::NamedTempFile::new()
        .map_err(|e| Failure::Fatal(format!("creating reconnect configuration: {e}")))?;
    file.write_all(text.as_bytes())
        .map_err(|e| Failure::Fatal(format!("writing reconnect configuration: {e}")))?;
    Ok(file.into_temp_path())
}

impl Worker {
    fn update<T>(&self, f: impl FnOnce(&mut State) -> T) -> T {
        let value = f(Arc::make_mut(&mut self.state.lock().unwrap()));
        let _ = self.changed.try_send(());
        value
    }

    async fn run(mut self) {
        while let Some(request) = self.input.recv().await {
            match request {
                Request::Start(mode, workspace) => self.supervise(mode, workspace).await,
                Request::Send(Command::Quit) => self.update(|s| s.end(None)),
                _ => {}
            }
        }
    }

    async fn supervise(&mut self, requested: Mode, mut workspace: Option<WorkspaceGrant>) {
        let mut retry = 0;
        let mut mode = self.update(|s| s.starting(requested, retry));
        loop {
            let mut attempt = Attempt {
                workspace: workspace.take(),
                pinned: None,
                mode,
                reconnect: retry > 0,
                audio: false,
                connected: None,
            };
            let failure = self.attempt(&mut attempt).await;
            if attempt
                .connected
                .is_some_and(|t| t.elapsed() >= Duration::from_secs(60))
            {
                retry = 0;
            }
            let reason = match failure {
                Ok(()) => {
                    self.update(|s| s.end(None));
                    return;
                }
                // A new client opens audio unmuted, even in dry run. End
                // before publishing a retry or resetting the old allowance.
                Err(Failure::Lost(_)) if attempt.audio && attempt.connected.is_some() => {
                    self.update(|s| s.end(Some(AUDIO_RESTART.into())));
                    return;
                }
                // Reconnecting starts a new allowance. Never do that on behalf
                // of someone who has yet to decide whether to continue.
                Err(Failure::Lost(reason))
                    if attempt.workspace.is_none()
                        && retry < RETRIES
                        && (attempt.connected.is_some() || retry > 0)
                        && !self.state.lock().unwrap().budget_paused() =>
                {
                    reason
                }
                Err(Failure::Fatal(message) | Failure::Lost(message)) => {
                    self.update(|s| s.end(Some(message)));
                    return;
                }
            };
            retry += 1;
            mode = self.update(|s| {
                s.log(format!("{reason}. Retrying in dry run ({retry}/{RETRIES})"));
                s.starting(requested, retry)
            });
            // Discard commands addressed to the old session, especially approvals.
            let until = Instant::now() + Duration::from_millis(250 << (retry - 1));
            loop {
                tokio::select! {
                    _ = sleep_until(until) => break,
                    request = self.input.recv() => {
                        if matches!(request, None | Some(Request::Send(Command::Quit))) {
                            self.update(|s| s.end(None));
                            return;
                        }
                    }
                }
            }
        }
    }

    async fn attempt(&mut self, attempt: &mut Attempt) -> Result<(), Failure> {
        let settings = Settings::for_session(&self.config)
            .map_err(|e| Failure::Fatal(format!("configuration: {e}")))?;
        if let Some(grant) = &attempt.workspace {
            grant.check(&settings, attempt.mode)?;
            attempt.pinned = Some(
                settings
                    .pinned_copy()
                    .map_err(|e| Failure::Fatal(format!("工作区设置无法锁定 · {e}")))?,
            );
        }
        attempt.audio = has_audio(&settings);
        if attempt.reconnect && attempt.audio {
            return Err(Failure::Fatal(AUDIO_RESTART.into()));
        }
        self.update(|s| {
            s.direct = settings.gateway().model == "direct";
            s.teaching = settings.gateway().teaching;
            s.model_speed = settings.gateway().model_speed;
            s.extension_minutes = settings.gateway().budget_minutes;
            s.extension_tokens = settings.gateway().budget_tokens;
        });
        let secrets = Secrets::new(&settings)?;
        let (tx, mut rx) = channel::channel(64);
        let mut gateway = Program::new(&self.programs.gateway);
        gateway.args(["--listen", "127.0.0.1:0"]);
        let mut gateway = spawn(
            gateway,
            GATEWAY,
            attempt.pinned.as_deref().unwrap_or(&self.config),
            &secrets,
            &tx,
        )?;
        let mut client = None;
        let result = self
            .drive(attempt, &mut client, &secrets, &tx, &mut rx)
            .await;

        drop(tx);
        let close = async {
            let client_status = if let Some(mut child) = client {
                shutdown(&mut child, true).await
            } else {
                None
            };
            let gateway_status = shutdown(&mut gateway, false).await;
            (client_status, gateway_status)
        };
        let drain = async {
            while let Some((who, output)) = rx.recv().await {
                self.apply(who, output);
            }
        };
        // Keep reading through shutdown, including the last action results.
        // Don't wait forever if a grandchild holds a copy of an output pipe.
        let ((client, gateway), _) =
            tokio::join!(close, timeout(2 * STOP + Duration::from_secs(2), drain));
        if let Some(who) = result? {
            let status = if who == CLIENT { client } else { gateway };
            let state = self.state.lock().unwrap();
            return Err(Failure::Lost(closed_stdout(&state, who, status)));
        }
        Ok(())
    }

    // None on stop, or the name of the child that closed its pipe without an ended event.
    async fn drive(
        &mut self,
        attempt: &mut Attempt,
        client: &mut Option<Child>,
        secrets: &Arc<Secrets>,
        tx: &Sender,
        rx: &mut channel::Receiver<(&'static str, Output)>,
    ) -> Result<Option<&'static str>, Failure> {
        let mut deadline = Instant::now() + START;
        let mut pending = Vec::new();
        let mut snapshot = None;
        loop {
            let (who, output) = tokio::select! {
                _ = sleep_until(deadline), if attempt.connected.is_none() => {
                    let who = if client.is_some() { CLIENT } else { GATEWAY };
                    return Err(Failure::Lost(format!("{who} timed out during startup")));
                }
                request = self.input.recv() => {
                    match request {
                        None | Some(Request::Send(Command::Quit)) => return Ok(None),
                        Some(Request::Start(..)) => {}
                        Some(request) if attempt.connected.is_some() => self.write(client.as_mut().unwrap(), request).await?,
                        Some(request @ Request::Send(Command::Say { .. })) => pending.push(request),
                        _ => {}
                    }
                    continue;
                }
                Some(item) = rx.recv() => item,
            };
            match output {
                Output::Protocol(message) => {
                    return Err(Failure::Fatal(format!("{who}: {message}")))
                }
                Output::Eof => return Ok(Some(who)),
                Output::Event(Event::Ended { error }) => {
                    let message = error.unwrap_or_else(|| "ended unexpectedly".into());
                    return Err(Failure::Lost(format!("{who}: {message}")));
                }
                Output::Event(Event::Listening { addr }) if who == GATEWAY && client.is_none() => {
                    let addr = addr
                        .parse::<SocketAddr>()
                        .ok()
                        .filter(|a| a.ip().is_loopback() && a.port() != 0)
                        .ok_or_else(|| {
                            Failure::Fatal("gateway reported an invalid address".into())
                        })?;
                    let mut cmd = Program::new(&self.programs.client);
                    cmd.arg("--keep-off-pid")
                        .arg(std::process::id().to_string())
                        .arg("--gateway")
                        .arg(format!("ws://{addr}"))
                        .arg(match attempt.mode {
                            Mode::DryRun => "--dry-run",
                            Mode::Live => "--live",
                        });
                    // A gateway can take seconds to start. Recheck here as
                    // well as before launching it, then pin the checked input.
                    if attempt.reconnect {
                        snapshot = Some(reconnect_config(&self.config)?);
                    }
                    if let Some(grant) = &attempt.workspace {
                        grant.check(&grant.reviewed, attempt.mode)?;
                        grant.configure(&mut cmd);
                    }
                    let path = snapshot
                        .as_deref()
                        .or(attempt.pinned.as_deref())
                        .unwrap_or(&self.config);
                    *client = Some(spawn(cmd, CLIENT, path, secrets, tx)?);
                    deadline = Instant::now() + START;
                }
                Output::Event(e @ Event::Connected { .. }) if who == CLIENT => {
                    // A late edit cannot change the pinned client settings,
                    // but still requires a fresh start before publishing the
                    // connection or forwarding any queued text.
                    if snapshot.take().is_some() {
                        text_only_settings(&self.config)?;
                    }
                    attempt.connected = Some(Instant::now());
                    self.update(|s| s.event(e));
                    for request in pending.drain(..) {
                        self.write(client.as_mut().unwrap(), request).await?;
                    }
                }
                Output::Event(Event::Error { message } | Event::ModelFailed { message, .. })
                    if attempt.connected.is_none() =>
                {
                    return Err(Failure::Lost(format!("{who}: {message}")));
                }
                Output::Event(
                    e @ Event::Mic {
                        available: true, ..
                    },
                ) if who == CLIENT => {
                    if attempt.reconnect {
                        return Err(Failure::Fatal(AUDIO_RESTART.into()));
                    }
                    attempt.audio = true;
                    self.update(|s| s.event(e));
                }
                other => self.apply(who, other),
            }
        }
    }

    fn apply(&self, who: &str, output: Output) {
        self.update(|s| match output {
            Output::Log(line) => s.log(format!("{who}: {line}")),
            Output::Event(Event::Hello { version, .. }) if who == CLIENT => {
                s.client_version = Some(version);
            }
            Output::Event(Event::Hello { version, .. }) => s.gateway_version = Some(version),
            Output::Event(Event::Ended { .. }) => {}
            // Only the client's copy of a turn error is ordered with Cancel.
            // Older gateways did not label direct task pauses as turn errors.
            Output::Event(Event::ModelFailed { message, turn })
                if who == GATEWAY
                    && (turn || kotodama_proto::direct_pause_summary(&message).is_some()) =>
            {
                s.log(message);
            }
            // A broken link can close without a client copy or a Cancel.
            Output::Event(Event::Error { message } | Event::ModelFailed { message, .. })
                if who == GATEWAY =>
            {
                s.service_error(message)
            }
            Output::Event(e) if who == CLIENT => s.event(e),
            _ => {}
        });
    }

    async fn write(&self, child: &mut Child, request: Request) -> Result<(), Failure> {
        self.write_to(child.stdin.as_mut().unwrap(), request).await
    }

    async fn write_to(
        &self,
        input: &mut (impl tokio::io::AsyncWrite + Unpin),
        request: Request,
    ) -> Result<(), Failure> {
        let (command, resume_mic) = match request {
            Request::Start(..) => return Ok(()),
            Request::MissedDraft { id } => {
                self.update(|s| {
                    if s.resume_id == id {
                        s.missed_draft();
                    }
                });
                return Ok(());
            }
            Request::Send(command) => (command, false),
            Request::Continue { id, listen } => {
                let s = self.state.lock().unwrap();
                if s.resume_id != id || (listen && !s.can_listen()) {
                    return Ok(());
                }
                (Command::ContinueBudget, listen)
            }
            Request::FinishMicResume { id, allowed } => {
                if self.state.lock().unwrap().mic_resume_ready() != Some(id) {
                    return Ok(());
                }
                if !allowed {
                    self.update(State::cancel_mic_resume);
                    return Ok(());
                }
                (Command::Listen { on: true }, false)
            }
        };
        let (command, stop) = {
            let s = self.state.lock().unwrap();
            if !s.accepts(&command) {
                if matches!(command, Command::Say { ref text } if s.changes_task(text)) {
                    drop(s);
                    self.update(State::missed_draft);
                }
                return Ok(());
            }
            let stop = s.stop_before_resume && matches!(command, Command::ContinueBudget);
            (s.track(command), stop)
        };
        let mut line = Vec::new();
        if stop {
            // A paused gateway has no pending model work it can run until
            // ContinueBudget. Disarm the old task first on this same FIFO.
            serde_json::to_writer(&mut line, &Command::Stop).unwrap();
            line.push(b'\n');
        }
        serde_json::to_writer(&mut line, &command).unwrap();
        line.push(b'\n');
        timeout(Duration::from_secs(1), input.write_all(&line))
            .await
            .map_err(|_| Failure::Lost("client isn't reading commands".into()))?
            .map_err(|e| Failure::Lost(format!("writing to client: {e}")))?;
        match command {
            Command::Say { text } => self.update(|s| s.said(text)),
            Command::Submit { text, receipt } => self.update(|s| s.submitted(receipt, text)),
            Command::ContinueBudget => self.update(|s| {
                if stop {
                    s.stop_turn("user_stop");
                }
                s.continuing = true;
                s.resume_mic = resume_mic;
            }),
            // Only Stop has a guaranteed Cancel echo. Device state comes
            // from the client's Mic and Speaker receipts.
            Command::Stop => self.update(|s| s.stop_turn("user_stop")),
            Command::Listen { on: false } => self.update(|s| s.resume_mic = false),
            Command::Listen { on: true } | Command::Quit => self.update(State::cancel_mic_resume),
            _ => {}
        }
        Ok(())
    }
}

async fn shutdown(child: &mut Child, quit: bool) -> Option<ExitStatus> {
    if quit {
        let input = child.stdin.as_mut().unwrap();
        let _ = timeout(
            Duration::from_secs(1),
            input.write_all(b"{\"type\":\"quit\"}\n"),
        )
        .await;
    }
    drop(child.stdin.take());
    if let Ok(Ok(status)) = timeout(STOP, child.wait()).await {
        return Some(status);
    }
    let _ = child.start_kill();
    child.wait().await.ok()
}

struct Secrets {
    token: String,
    redact: Vec<String>,
}

impl Secrets {
    fn new(settings: &Settings) -> Result<Arc<Self>, Failure> {
        let mut bytes = [0; 32];
        getrandom::fill(&mut bytes)
            .map_err(|e| Failure::Fatal(format!("OS random source: {e}")))?;
        let token: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
        let (mut redact, mut passwords) = (Vec::new(), Vec::new());
        // The direct endpoint and WebSocket URLs can both contain private paths.
        for address in [settings.model_endpoint(), &settings.client().gateway] {
            if let Ok(url) = url::Url::parse(address) {
                redact.push(address.to_owned());
                redact.push(url.as_str().into());
                redact.push(url.username().into());
                if url.path() != "/" {
                    redact.push(url.path().into());
                }
                redact.extend(url.query().map(String::from));
                redact.extend(url.query_pairs().map(|(_, value)| value.into_owned()));
                // Hiding every "1" or "/ws" would only spoil the log. A password always goes.
                redact.retain(|part| part.len() >= 6);
                passwords.extend(url.password().map(String::from));
            }
        }
        if settings.gateway().model == "direct" {
            redact.extend(env::var("KOTODAMA_API_KEY").ok());
        }
        redact.append(&mut passwords);
        redact.retain(|part| !part.is_empty());
        redact.sort_by_key(|part| std::cmp::Reverse(part.len()));
        redact.dedup();
        Ok(Arc::new(Self { token, redact }))
    }

    fn clean(&self, line: &str) -> String {
        let mut line = line.replace(&self.token, "[redacted]");
        for secret in &self.redact {
            line = line.replace(secret, "[redacted]");
        }
        line
    }
}

enum Output {
    Log(String),
    Event(Event),
    Protocol(String),
    Eof,
}

type Sender = channel::Sender<(&'static str, Output)>;

fn spawn(
    mut cmd: Program,
    who: &'static str,
    config: &Path,
    secrets: &Arc<Secrets>,
    tx: &Sender,
) -> Result<Child, Failure> {
    #[cfg(windows)]
    cmd.creation_flags(0x08000000); // CREATE_NO_WINDOW

    if who == CLIENT {
        // Only the gateway needs the direct provider's credential.
        cmd.env_remove("KOTODAMA_API_KEY");
    }

    // Stdio::piped keeps the parent's write handle non-inheritable.
    let mut child = cmd
        .args(["--json", "--quit-on-eof", "--config"])
        .arg(config)
        .env("KOTODAMA_TOKEN", &secrets.token)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| Failure::Fatal(format!("starting {who}: {e}")))?;
    tokio::spawn(read(
        child.stderr.take().unwrap(),
        who,
        false,
        secrets.clone(),
        tx.clone(),
    ));
    tokio::spawn(read(
        child.stdout.take().unwrap(),
        who,
        true,
        secrets.clone(),
        tx.clone(),
    ));
    Ok(child)
}

async fn read(
    pipe: impl AsyncRead + Unpin,
    who: &'static str,
    stdout: bool,
    secrets: Arc<Secrets>,
    tx: Sender,
) {
    let mut lines = BufReader::new(pipe).split(b'\n');
    let mut hello = false;
    while let Ok(Some(bytes)) = lines.next_segment().await {
        let line = String::from_utf8_lossy(&bytes);
        let output = if !stdout {
            Output::Log(secrets.clean(&line))
        } else {
            let line = line.replace(&secrets.token, "[redacted]");
            if !hello {
                match serde_json::from_str::<Event>(&line) {
                    Ok(Event::Hello { v, version }) if v == kotodama_proto::app::VERSION => {
                        hello = true;
                        Output::Event(Event::Hello { v, version })
                    }
                    Ok(Event::Hello { v, .. }) => {
                        Output::Protocol(format!("unsupported protocol version {v}"))
                    }
                    _ => Output::Protocol("expected hello".into()),
                }
            } else {
                match serde_json::from_str(&line) {
                    Ok(Event::Unknown) => continue,
                    Ok(mut event) => {
                        match &mut event {
                            Event::Error { message }
                            | Event::PausedTask { message, .. }
                            | Event::Cancelled { reason: message }
                            | Event::Escalated { reason: message }
                            | Event::ModelFailed { message, .. }
                            | Event::Ended {
                                error: Some(message),
                            }
                            | Event::ActionResult {
                                error: Some(message),
                                ..
                            } => *message = secrets.clean(message),
                            _ => {}
                        }
                        Output::Event(event)
                    }
                    Err(_) => Output::Log("invalid JSON event".into()),
                }
            }
        };
        if tx.send((who, output)).await.is_err() {
            return;
        }
    }
    if stdout {
        let _ = tx.send((who, Output::Eof)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn workspace_is_bound_to_the_reviewed_model_and_never_implies_shell() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("project");
        std::fs::create_dir(&project).unwrap();
        let path = dir.path().join("kotodama.toml");
        let cfg="[client]\nscreen='native'\nlive=true\n[gateway]\nmodel='direct'\napi_model='test-vision'\n";
        std::fs::write(&path, cfg).unwrap();
        let settings = Arc::new(Settings::load(&path).unwrap());
        let mut grant = WorkspaceGrant {
            folder: WorkspaceFolder::select(&project).unwrap(),
            reviewed: settings.clone(),
        };
        assert!(WorkspaceFolder::select(&path).is_err());
        assert!(WorkspaceFolder::select(project.ancestors().last().unwrap()).is_err());
        if let Some(home) = env::home_dir() {
            assert!(WorkspaceFolder::select(&home).is_err());
        }
        assert!(grant.check(&settings, Mode::Live).is_ok());
        assert!(grant.check(&settings, Mode::DryRun).is_err());
        for write in [false, true] {
            grant.folder.write = write;
            let mut cmd = Program::new("client");
            grant.configure(&mut cmd);
            let args: Vec<_> = cmd.as_std().get_args().collect();
            assert_eq!(args[0], "--workspace");
            assert_eq!(args[1], project.canonicalize().unwrap());
            assert_eq!(args.len(), 2 + usize::from(write));
            if write {
                assert_eq!(args[2], "--workspace-write");
            }
        }
        let pinned = settings.pinned_copy().unwrap();
        std::fs::write(&path, cfg.replace("test-vision", "different")).unwrap();
        assert_eq!(std::fs::read_to_string(&pinned).unwrap(), cfg);
        assert!(settings.pinned_copy().is_err());
        assert!(grant
            .check(&Settings::load(&path).unwrap(), Mode::Live)
            .is_err());
        std::fs::remove_dir(project).unwrap();
        assert!(grant.check(&settings, Mode::Live).is_err());
    }

    fn connected() -> (Worker, Session) {
        let (requests, input) = channel::unbounded_channel();
        let worker = Worker {
            programs: Programs {
                gateway: PathBuf::new(),
                client: PathBuf::new(),
            },
            config: PathBuf::new(),
            input,
            changed: mpsc::sync_channel(1).0,
            state: Default::default(),
        };
        let session = Session {
            requests,
            state: worker.state.clone(),
        };
        worker.apply(
            CLIENT,
            Output::Event(Event::Connected {
                session_id: "s".into(),
            }),
        );
        worker.apply(
            CLIENT,
            Output::Event(Event::Mic {
                available: true,
                on: true,
            }),
        );
        (worker, session)
    }

    fn usage(paused: bool) -> Output {
        Output::Event(Event::Usage {
            elapsed_s: 30,
            budget_s: 60,
            actions: 1,
            paused,
        })
    }

    async fn flush(worker: &mut Worker) -> Vec<Command> {
        let mut pipe = Vec::new();
        while let Ok(request) = worker.input.try_recv() {
            assert!(worker.write_to(&mut pipe, request).await.is_ok());
        }
        serde_json::Deserializer::from_slice(&pipe)
            .into_iter::<Command>()
            .map(Result::unwrap)
            .collect()
    }

    fn with_receipts() -> (Worker, Session) {
        let (worker, session) = connected();
        worker.update(|s| s.direct = true);
        for who in [GATEWAY, CLIENT] {
            worker.apply(
                who,
                Output::Event(Event::Hello {
                    v: kotodama_proto::app::VERSION,
                    version: env!("CARGO_PKG_VERSION").into(),
                }),
            );
        }
        (worker, session)
    }

    #[test]
    fn eof_diagnostics_are_limited_to_the_current_helper_and_attempt() {
        let (worker, session) = connected();
        for retry in [0, 1, 2, 0] {
            worker.update(|s| s.starting(Mode::Live, retry));
            let state = session.snapshot();
            let marker = state.logs.back().unwrap();
            assert!(marker.contains(if retry == 0 { "新会话" } else { "重连" }));
            assert_eq!(closed_stdout(&state, CLIENT, None), "client closed stdout");
            worker.apply(GATEWAY, Output::Log("other helper".into()));
            worker.update(|s| s.log("client-like message".into()));
            assert_eq!(
                closed_stdout(&session.snapshot(), CLIENT, None),
                "client closed stdout"
            );
            for i in 1..=4 {
                worker.apply(CLIENT, Output::Log(format!("diagnostic {i}")));
            }
            assert_eq!(
                closed_stdout(&session.snapshot(), CLIENT, None),
                "client closed stdout\nclient: diagnostic 4\nclient: diagnostic 3\nclient: diagnostic 2"
            );
        }
        let state = session.snapshot();
        assert_eq!(
            state
                .logs
                .iter()
                .filter(|l| l.contains("diagnostic 1"))
                .count(),
            4
        );
    }

    #[tokio::test]
    async fn queued_stop_or_correction_wins_over_a_late_clear_receipt() {
        for next in [
            Command::Stop,
            Command::Quit,
            Command::Say {
                text: "改为只读".into(),
            },
        ] {
            let (mut worker, session) = connected();
            worker.update(|s| *s = crate::handoff::tests::paused());
            assert!(crate::handoff::capture(&session.snapshot()).is_some());
            session.send(Command::Say {
                text: "/clear".into(),
            });
            let commands = flush(&mut worker).await;
            let [Command::Submit { receipt, .. }] = &commands[..] else {
                panic!("expected tracked clear")
            };
            assert!(session.snapshot().paused_note.is_some());
            assert!(crate::handoff::capture(&session.snapshot()).is_none());
            session.send(next);
            worker.apply(
                CLIENT,
                Output::Event(Event::TextAccepted { receipt: *receipt }),
            );
            let s = session.snapshot();
            assert!(s.can_retry_task() && s.sent == s.confirmed_sent);
            assert!(crate::handoff::capture(&s).is_none());
        }
    }

    #[tokio::test]
    async fn missed_pause_retry_and_cosmetic_controls_do_not_cancel_retained_tasks() {
        for (text, retry) in [
            ("暂停", false),
            ("pause", false),
            ("继续执行", true),
            ("  retry! ", true),
            ("/clear", false),
            ("清除标注", false),
            ("Please clear all annotations!", true),
            ("/caption reset", false),
            ("/caption reset", true),
            ("把字幕背景改成蓝色", false),
            ("把字幕背景改成蓝色", true),
        ] {
            // Pause before the receipt, before the pipe write, or before enqueue.
            for timing in 0..3 {
                let (mut worker, session) = with_receipts();
                worker.update(|s| s.said("check the draft".into()));
                if retry {
                    worker.apply(
                        CLIENT,
                        Output::Event(Event::Error {
                            message: format!(
                                "{}请检查后继续。",
                                kotodama_proto::DIRECT_TASK_PAUSED
                            ),
                        }),
                    );
                    assert!(session.snapshot().can_retry_task());
                }
                if text == "暂停" {
                    worker.update(|s| {
                        s.mode = Mode::Live;
                        s.input_steps = 3;
                        s.event(Event::ModelText {
                            text: "正在核对".into(),
                            is_final: false,
                        });
                    });
                }
                let before = session.snapshot();
                let post = || session.send(Command::Say { text: text.into() });
                if timing < 2 {
                    post();
                }
                let receipt = if timing == 0 {
                    let commands = flush(&mut worker).await;
                    let [Command::Submit { receipt, .. }] = &commands[..] else {
                        panic!("{commands:?}")
                    };
                    Some(*receipt)
                } else {
                    None
                };
                worker.apply(CLIENT, usage(true));
                if timing == 2 {
                    post();
                }
                assert!(flush(&mut worker).await.is_empty());
                let paused = session.snapshot();
                assert!(paused.budget_paused() && !paused.mic_on);
                assert_eq!(paused.turn, before.turn, "{text} at {timing}");
                assert_eq!((paused.sent, paused.confirmed_sent), (1, 0));
                session.continue_budget(&paused, false);
                session.continue_budget(&paused, false);
                assert_eq!(flush(&mut worker).await, [Command::ContinueBudget]);
                worker.apply(CLIENT, usage(false));
                if let Some(receipt) = receipt {
                    worker.apply(CLIENT, Output::Event(Event::TextAccepted { receipt }));
                }
                let resumed = session.snapshot();
                assert!(!resumed.budget_paused() && !resumed.mic_on);
                assert_eq!(resumed.mic_resume_ready(), None);
                assert_eq!(resumed.turn, before.turn);
                assert_eq!(resumed.mode, before.mode);
                assert_eq!(resumed.input_steps, before.input_steps);
                assert_eq!(resumed.conversation.len(), 1);
                assert_eq!(resumed.conversation[0].text, "check the draft");
                assert_eq!(resumed.can_retry_task(), retry);
                assert_eq!((resumed.sent, resumed.confirmed_sent), (1, 0));
                assert!(flush(&mut worker).await.is_empty());
            }
        }
    }

    #[tokio::test]
    async fn a_missed_correction_or_non_direct_pause_still_disarms_work() {
        for (direct, text) in [
            (false, "暂停"),
            (true, "暂停，改为只读，不要保存"),
            (true, "点击暂停按钮"),
            (true, "停手"),
            (true, "不要保存"),
        ] {
            let (mut worker, session) = with_receipts();
            worker.update(|s| {
                s.direct = direct;
                s.said("整理表格".into());
            });
            worker.apply(CLIENT, usage(true));
            let shown = session.snapshot();
            session.missed_draft(&shown, text);
            assert!(flush(&mut worker).await.is_empty());
            let paused = session.snapshot();
            assert_eq!(paused.turn, crate::Turn::Stopped, "{text}");
            session.continue_budget(&paused, false);
            assert_eq!(
                flush(&mut worker).await,
                [Command::Stop, Command::ContinueBudget]
            );
        }
    }

    #[tokio::test]
    async fn a_missed_pause_cannot_override_an_explicit_stop() {
        let (mut worker, session) = with_receipts();
        worker.update(|s| s.said("整理表格".into()));
        session.send(Command::Say {
            text: "暂停".into(),
        });
        session.send(Command::Stop);
        assert!(matches!(
            flush(&mut worker).await.as_slice(),
            [Command::Submit { .. }, Command::Stop]
        ));
        worker.apply(CLIENT, usage(true));
        worker.apply(
            CLIENT,
            Output::Event(Event::Cancelled {
                reason: "user_stop".into(),
            }),
        );
        let paused = session.snapshot();
        assert_eq!(paused.turn, crate::Turn::Stopped);
        session.continue_budget(&paused, false);
        assert_eq!(flush(&mut worker).await, [Command::ContinueBudget]);
        worker.apply(CLIENT, usage(false));
        assert_eq!(session.snapshot().turn, crate::Turn::Stopped);
        assert!(session.snapshot().mic_resume_ready().is_none());
    }

    #[tokio::test]
    async fn a_stale_send_button_can_only_disarm_the_pause_it_observed() {
        for stale in [false, true] {
            let (mut worker, session) = with_receipts();
            worker.update(|s| s.said("first".into()));
            worker.apply(CLIENT, usage(true));
            let observed = session.snapshot();
            if stale {
                worker.apply(CLIENT, usage(false));
                worker.apply(CLIENT, usage(true));
            }
            session.missed_draft(&observed, "继续执行，但不要保存");
            assert!(flush(&mut worker).await.is_empty());
            let now = session.snapshot();
            assert_eq!(now.sent, 1);
            assert_eq!(now.turn == crate::Turn::Stopped, !stale);
            session.continue_budget(&now, false);
            let commands = flush(&mut worker).await;
            if stale {
                assert_eq!(commands, [Command::ContinueBudget]);
            } else {
                assert_eq!(commands, [Command::Stop, Command::ContinueBudget]);
            }
        }
    }

    #[tokio::test]
    async fn a_pause_without_a_receipt_retains_the_draft_and_never_resumes_an_old_instruction() {
        for delivered in [false, true] {
            let (mut worker, session) = with_receipts();
            worker.update(|s| s.said("old task".into()));
            session.send(Command::Say {
                text: "correction".into(),
            });
            let commands = flush(&mut worker).await;
            let [Command::Submit { receipt, text }] = &commands[..] else {
                panic!("{commands:?}")
            };
            assert_eq!(text, "correction");
            let ack = || {
                worker.apply(
                    CLIENT,
                    Output::Event(Event::TextAccepted { receipt: *receipt }),
                )
            };
            worker.apply(
                GATEWAY,
                Output::Event(Event::TextAccepted { receipt: *receipt }),
            );
            worker.apply(
                CLIENT,
                Output::Event(Event::TextAccepted {
                    receipt: receipt + 1,
                }),
            );
            assert_eq!(session.snapshot().sent, 1);
            if delivered {
                ack();
            }
            worker.apply(CLIENT, usage(true));
            ack(); // A duplicate or delayed receipt cannot consume the draft.
            let paused = session.snapshot();
            assert_eq!(paused.sent, 1 + u64::from(delivered));
            assert_eq!(
                paused.conversation.back().unwrap().text,
                if delivered { "correction" } else { "old task" }
            );
            assert_eq!(paused.turn == crate::Turn::Stopped, !delivered);
            session.continue_budget(&paused, false);
            let written = flush(&mut worker).await;
            if delivered {
                assert_eq!(written, [Command::ContinueBudget]);
            } else {
                assert_eq!(written, [Command::Stop, Command::ContinueBudget]);
                worker.apply(
                    CLIENT,
                    Output::Event(Event::Cancelled {
                        reason: "user_stop".into(),
                    }),
                );
            }
            worker.apply(CLIENT, usage(false));
            assert_eq!(session.snapshot().sent, paused.sent);
            assert!(flush(&mut worker).await.is_empty());
        }
    }

    #[tokio::test]
    async fn a_draft_overtaken_by_the_pause_before_the_client_pipe_also_disarms_work() {
        for queued in [false, true] {
            let (mut worker, session) = with_receipts();
            let draft = || Command::Say {
                text: "only read it".into(),
            };
            if queued {
                session.send(draft());
            }
            worker.apply(CLIENT, usage(true));
            if !queued {
                session.send(draft());
            }
            assert!(flush(&mut worker).await.is_empty());
            let s = session.snapshot();
            assert_eq!(s.turn, crate::Turn::Stopped);
            assert_eq!(s.sent, 0);
            session.continue_budget(&s, true);
            assert_eq!(
                flush(&mut worker).await,
                [Command::Stop, Command::ContinueBudget]
            );
            worker.apply(
                CLIENT,
                Output::Event(Event::Cancelled {
                    reason: "user_stop".into(),
                }),
            );
            worker.apply(CLIENT, usage(false));
            assert!(session.snapshot().mic_resume_ready().is_some());
        }
    }

    #[tokio::test]
    async fn ordered_receipt_distinguishes_drafts_on_either_side_of_an_island_stop() {
        for previous in [true, false] {
            let (mut worker, session) = with_receipts();
            session.send(Command::Say {
                text: "draft".into(),
            });
            let commands = flush(&mut worker).await;
            let [Command::Submit { receipt, .. }] = &commands[..] else {
                panic!("{commands:?}")
            };
            let send = |event| worker.apply(CLIENT, Output::Event(event));
            send(Event::IslandStop { muted: true });
            let ack = || send(Event::TextAccepted { receipt: *receipt });
            if previous {
                ack();
            }
            send(Event::Cancelled {
                reason: kotodama_proto::STOP_MUTED.into(),
            });
            if !previous {
                ack();
            }
            assert_eq!(session.snapshot().sent, 1);
            assert_eq!(
                session.snapshot().turn,
                if previous {
                    crate::Turn::Stopped
                } else {
                    crate::Turn::Waiting
                }
            );
        }
    }

    #[tokio::test]
    async fn island_stop_or_mute_cannot_consume_a_follow_up_or_disarm_its_checkpoint() {
        for (muted, reason) in [(false, "user_stop"), (true, kotodama_proto::STOP_MUTED)] {
            for late_notice in [false, true] {
                let (mut worker, session) = connected();
                worker.update(|s| s.said("旧任务".into()));
                let notice = || {
                    Output::Event(
                        serde_json::from_value(serde_json::json!({
                            "type": "island_stop", "muted": muted
                        }))
                        .unwrap(),
                    )
                };
                if !late_notice {
                    worker.apply(CLIENT, notice());
                    assert_eq!(session.snapshot().turn, crate::Turn::Stopped);
                }
                let next = Command::Say {
                    text: "新任务".into(),
                };
                session.send(next.clone());
                assert_eq!(flush(&mut worker).await, [next]);
                if late_notice {
                    worker.apply(CLIENT, notice());
                }
                worker.apply(
                    CLIENT,
                    Output::Event(serde_json::from_str(r#"{"type":"text_dispatched"}"#).unwrap()),
                );
                worker.apply(
                    CLIENT,
                    Output::Event(Event::ModelText {
                        text: "过期字幕".into(),
                        is_final: true,
                    }),
                );
                worker.apply(CLIENT, Output::Event(Event::TurnDone));
                worker.apply(
                    CLIENT,
                    Output::Event(Event::Cancelled {
                        reason: reason.into(),
                    }),
                );
                let s = session.snapshot();
                assert_eq!(s.conversation.back().unwrap().text, "新任务");
                assert_eq!(s.turn, crate::Turn::Waiting);
                worker.apply(CLIENT, usage(true));
                let paused = session.snapshot();
                assert!(paused.budget_paused());
                assert_eq!(paused.turn, crate::Turn::Waiting);
                session.continue_budget(&paused, false);
                assert_eq!(flush(&mut worker).await, [Command::ContinueBudget]);
                worker.apply(CLIENT, usage(false));
                worker.apply(
                    CLIENT,
                    Output::Event(Event::ModelText {
                        text: "新答案".into(),
                        is_final: true,
                    }),
                );
                worker.apply(CLIENT, Output::Event(Event::TurnDone));
                let s = session.snapshot();
                assert_eq!(s.turn, crate::Turn::Ended);
                assert_eq!(s.conversation.back().unwrap().text, "新答案");
            }
        }
    }

    #[tokio::test]
    async fn an_older_dispatch_receipt_cannot_rearm_an_app_stop() {
        let (mut worker, session) = connected();
        session.send(Command::Say {
            text: "旧任务".into(),
        });
        session.send(Command::Stop);
        assert_eq!(flush(&mut worker).await.len(), 2);
        worker.apply(
            CLIENT,
            Output::Event(serde_json::from_str(r#"{"type":"text_dispatched"}"#).unwrap()),
        );
        worker.apply(
            CLIENT,
            Output::Event(Event::Cancelled {
                reason: "user_stop".into(),
            }),
        );
        worker.apply(CLIENT, usage(true));
        assert_eq!(session.snapshot().turn, crate::Turn::Stopped);
    }

    #[tokio::test]
    async fn audio_controls_wait_for_client_receipts_without_interrupting_a_reply() {
        let (mut worker, session) = with_receipts();
        worker.update(|s| {
            s.said("整理文档".into());
            s.event(Event::Working { on: true });
            s.event(Event::Hearing { speaking: true });
            s.event(Event::ModelText {
                text: "检查中".into(),
                is_final: false,
            });
        });
        let output = |on| {
            Output::Event(Event::Speaker {
                available: true,
                on,
            })
        };
        worker.apply(GATEWAY, output(true));
        session.send(Command::Speaker { on: false });
        assert!(flush(&mut worker).await.is_empty());
        worker.apply(CLIENT, output(true));
        session.send(Command::Speaker { on: false });
        assert_eq!(flush(&mut worker).await, [Command::Speaker { on: false }]);
        assert!(session.snapshot().speaker_on);
        worker.apply(CLIENT, output(false));
        let s = session.snapshot();
        assert!(!s.speaker_on && s.mic_on && s.speaking);
        assert_eq!(s.turn, crate::Turn::Replying);

        for on in [false, true] {
            session.send(Command::Listen { on });
            assert_eq!(flush(&mut worker).await, [Command::Listen { on }]);
            assert_ne!(session.snapshot().mic_on, on);
            worker.apply(
                CLIENT,
                Output::Event(Event::Mic {
                    available: true,
                    on,
                }),
            );
            let s = session.snapshot();
            assert_eq!(s.mic_on, on);
            assert!(!s.speaking && !s.speaker_on);
            assert_eq!(s.status(), crate::Status::Working);
            assert_eq!(s.turn, crate::Turn::Replying);
            assert_eq!(s.conversation.back().unwrap().text, "检查中");
        }
        session.send(Command::Speaker { on: true });
        assert_eq!(flush(&mut worker).await, [Command::Speaker { on: true }]);
        worker.apply(CLIENT, output(true));
        worker.apply(
            CLIENT,
            Output::Event(Event::ModelText {
                text: "整理完成".into(),
                is_final: true,
            }),
        );
        worker.apply(CLIENT, Output::Event(Event::TurnDone));
        let s = session.snapshot();
        assert!(s.mic_on && s.speaker_on);
        assert_eq!(s.turn, crate::Turn::Ended);
        assert_eq!(s.conversation.len(), 2);
        assert_eq!(s.conversation.back().unwrap().text, "整理完成");
    }

    #[tokio::test]
    async fn mute_preserves_the_retry_point_and_stop_clears_it_without_a_mute_echo() {
        let (mut worker, session) = with_receipts();
        worker.apply(
            CLIENT,
            Output::Event(Event::Error {
                message: kotodama_proto::DIRECT_TASK_PAUSED.into(),
            }),
        );
        session.send(Command::Listen { on: false });
        assert_eq!(flush(&mut worker).await, [Command::Listen { on: false }]);
        worker.apply(
            CLIENT,
            Output::Event(Event::Mic {
                available: true,
                on: false,
            }),
        );
        assert!(session.snapshot().can_retry_task());
        session.send(Command::Stop);
        assert_eq!(flush(&mut worker).await, [Command::Stop]);
        let s = session.snapshot();
        assert_eq!(s.turn, crate::Turn::Stopped);
        assert!(!s.can_retry_task() && s.error.is_none());
        worker.apply(
            CLIENT,
            Output::Event(Event::Cancelled {
                reason: "user_stop".into(),
            }),
        );
        worker.update(|s| s.said("新任务".into()));
        worker.apply(CLIENT, Output::Event(Event::TurnDone));
        assert_eq!(session.snapshot().turn, crate::Turn::Ended);
    }

    #[tokio::test]
    async fn stopping_or_muting_cannot_swallow_a_fast_typed_follow_up() {
        for command in [Command::Stop, Command::Listen { on: false }] {
            let (mut worker, session) = connected();
            worker.update(|s| s.said("任务一".into()));
            let next = Command::Say {
                text: "任务二".into(),
            };
            session.send(command.clone());
            session.send(next.clone());
            let receipt = if command == Command::Stop {
                Event::Cancelled {
                    reason: "user_stop".into(),
                }
            } else {
                Event::Mic {
                    available: true,
                    on: false,
                }
            };
            assert_eq!(flush(&mut worker).await, [command, next]);
            worker.apply(CLIENT, Output::Event(receipt));
            assert_eq!(session.snapshot().turn, crate::Turn::Waiting);
            worker.apply(
                CLIENT,
                Output::Event(Event::ModelText {
                    text: "新回复".into(),
                    is_final: true,
                }),
            );
            worker.apply(CLIENT, Output::Event(Event::TurnDone));
            let s = session.snapshot();
            assert_eq!(s.turn, crate::Turn::Ended);
            assert_eq!(s.conversation.back().unwrap().text, "新回复");
        }
    }

    #[tokio::test]
    async fn discard_old_output_until_all_local_stops_are_acknowledged() {
        let (mut worker, session) = connected();
        worker.update(|s| s.said("old".into()));
        session.send(Command::Stop);
        session.send(Command::Stop);
        session.send(Command::Say {
            text: "next".into(),
        });
        assert_eq!(flush(&mut worker).await.len(), 3);
        let send = |e| worker.apply(CLIENT, Output::Event(e));
        send(Event::Cancelled {
            reason: "user_stop".into(),
        });
        send(Event::UserText {
            text: "old words".into(),
            is_final: true,
        });
        send(Event::ModelText {
            text: "old answer".into(),
            is_final: true,
        });
        send(Event::Cancelled {
            reason: "barge_in".into(),
        });
        send(Event::Error {
            message: format!("{}暂停", kotodama_proto::DIRECT_TASK_PAUSED),
        });
        send(Event::TurnDone);
        send(Event::Cancelled {
            reason: "user_stop".into(),
        });
        let s = session.snapshot();
        assert_eq!(s.turn, crate::Turn::Waiting);
        assert_eq!(s.conversation.len(), 2);
        assert!(s.error.is_none());
        send(Event::Cancelled {
            reason: "user_stop".into(),
        });
        assert_eq!(session.snapshot().turn, crate::Turn::Stopped);
    }

    #[tokio::test]
    async fn old_model_failure_cannot_fail_a_follow_up_in_either_pipe_order() {
        for gateway_first in [true, false] {
            let (mut worker, session) = connected();
            worker.update(|s| s.said("old".into()));
            session.send(Command::Stop);
            session.send(Command::Say {
                text: "next".into(),
            });
            assert_eq!(flush(&mut worker).await.len(), 2);
            let gateway_copy = || {
                worker.apply(
                    GATEWAY,
                    Output::Event(Event::ModelFailed {
                        message: "busy".into(),
                        turn: true,
                    }),
                );
            };
            if gateway_first {
                gateway_copy();
                assert_eq!(session.snapshot().turn, crate::Turn::Waiting);
            }
            let send = |e| worker.apply(CLIENT, Output::Event(e));
            send(Event::Error {
                message: "busy".into(),
            });
            send(Event::Cancelled {
                reason: "user_stop".into(),
            });
            assert_eq!(session.snapshot().turn, crate::Turn::Waiting);
            send(Event::ModelText {
                text: "preview".into(),
                is_final: false,
            });
            if !gateway_first {
                gateway_copy();
            }
            let s = session.snapshot();
            assert_eq!(s.turn, crate::Turn::Replying);
            assert_eq!(s.conversation.back().unwrap().text, "preview");
            assert!(s.error.is_none());
            send(Event::TurnDone);
            assert_eq!(session.snapshot().turn, crate::Turn::Ended);
        }
    }

    #[test]
    fn service_failures_still_surface_while_waiting_for_stop() {
        for (who, event) in [
            (
                GATEWAY,
                Event::Error {
                    message: "invalid command".into(),
                },
            ),
            (
                GATEWAY,
                Event::ModelFailed {
                    message: "model session ended".into(),
                    turn: false,
                },
            ),
            (
                GATEWAY,
                Event::ModelFailed {
                    message: "model read failed: disconnected".into(),
                    turn: false,
                },
            ),
        ] {
            let (worker, session) = connected();
            worker.update(|s| {
                s.stop_turn("user_stop");
                s.said("next".into());
            });
            worker.apply(who, Output::Event(event));
            let s = session.snapshot();
            assert_eq!(s.turn, crate::Turn::Failed);
            assert!(s.error.is_some());
        }
    }

    #[tokio::test]
    async fn a_late_gateway_copy_cannot_offer_the_previous_task_again() {
        let (mut worker, session) = connected();
        let message = format!(
            "{}请检查后继续。\nHTTP 503",
            kotodama_proto::DIRECT_TASK_PAUSED
        );
        worker.apply(
            CLIENT,
            Output::Event(Event::Error {
                message: message.clone(),
            }),
        );
        worker.apply(CLIENT, Output::Event(Event::TurnDone));
        assert!(session.snapshot().can_retry_task());
        let retry = Command::Say {
            text: "继续执行".into(),
        };
        session.send(retry.clone());
        assert_eq!(flush(&mut worker).await, [retry]);
        worker.apply(
            GATEWAY,
            Output::Event(Event::ModelFailed {
                message,
                turn: false,
            }),
        );
        let s = session.snapshot();
        assert_eq!(s.turn, crate::Turn::Waiting);
        assert!(!s.can_retry_task() && s.error.is_none());
    }

    #[tokio::test]
    async fn late_mute_receipt_preserves_an_explicit_checkpoint_continuation() {
        let (mut worker, session) = connected();
        worker.update(|s| s.said("核对清单".into()));
        worker.apply(CLIENT, usage(true));
        session.continue_budget(&session.snapshot(), false);
        // The budget reading can reach the UI before capture reports off.
        worker.apply(
            CLIENT,
            Output::Event(Event::Mic {
                available: true,
                on: false,
            }),
        );
        assert_eq!(flush(&mut worker).await, [Command::ContinueBudget]);
        worker.apply(CLIENT, usage(false));
        assert_eq!(session.snapshot().turn, crate::Turn::Waiting);
        assert!(session.snapshot().mic_resume_ready().is_none());
    }

    #[tokio::test]
    async fn muting_only_withdraws_the_mic_part_of_a_continuation() {
        for queued_permission in [false, true] {
            let (mut worker, session) = connected();
            worker.update(|s| s.said("整理清单".into()));
            worker.apply(CLIENT, usage(true));
            let paused = session.snapshot();
            session.continue_budget(&paused, true);
            let mute = Command::Listen { on: false };
            if queued_permission {
                assert_eq!(flush(&mut worker).await, [Command::ContinueBudget]);
                worker.apply(CLIENT, usage(false));
                assert_eq!(
                    session.snapshot().mic_resume_ready(),
                    Some(paused.resume_id)
                );
                session.finish_mic_resume(paused.resume_id, true);
                session.send(mute.clone());
                assert_eq!(flush(&mut worker).await, [mute]);
            } else {
                session.send(mute.clone());
                assert_eq!(flush(&mut worker).await, [Command::ContinueBudget, mute]);
                worker.apply(CLIENT, usage(false));
            }
            let s = session.snapshot();
            assert_eq!(s.turn, crate::Turn::Waiting);
            assert!(!s.budget_paused() && !s.mic_on && s.mic_resume_ready().is_none());
        }
    }

    #[tokio::test]
    async fn stopping_a_checkpoint_disarms_queued_continuation_before_the_cancel_echo() {
        for listen in [true, false] {
            let (mut worker, session) = connected();
            worker.update(|s| s.said("检查清单".into()));
            worker.apply(CLIENT, usage(true));
            let paused = session.snapshot();
            session.continue_budget(&paused, listen);
            session.send(Command::Stop);
            assert_eq!(flush(&mut worker).await, [Command::Stop]);
            assert_eq!(session.snapshot().turn, crate::Turn::Stopped);
            session.continue_budget(&paused, false);
            assert!(flush(&mut worker).await.is_empty());
            worker.apply(
                CLIENT,
                Output::Event(Event::Cancelled {
                    reason: "budget".into(),
                }),
            );
            session.continue_budget(&session.snapshot(), false);
            assert_eq!(flush(&mut worker).await, [Command::ContinueBudget]);
            worker.apply(CLIENT, usage(false));
            let s = session.snapshot();
            assert_eq!(s.turn, crate::Turn::Stopped);
            assert!(!s.budget_paused() && s.mic_resume_ready().is_none());
        }
    }

    #[tokio::test]
    async fn the_client_pipe_rechecks_a_queued_draft_and_waits_for_explicit_continuation() {
        let (worker, session) = connected();
        let state = || worker.state.lock().unwrap().clone();
        let draft = Command::Say {
            text: "preserve".into(),
        };
        assert!(state().accepts(&draft));
        worker.apply(CLIENT, usage(true));
        let mut pipe = Vec::new();
        for cmd in [
            draft.clone(),
            Command::Listen { on: true },
            Command::ContinueBudget,
            Command::ContinueBudget,
        ] {
            assert!(worker.write_to(&mut pipe, Request::Send(cmd)).await.is_ok());
        }
        assert_eq!(pipe, b"{\"type\":\"continue_budget\"}\n");
        assert_eq!(state().sent, 0);
        assert!(state().budget_paused() && state().continuing);
        worker.apply(CLIENT, usage(false));
        assert_eq!(session.snapshot().mic_resume_ready(), None);
        assert!(!state().continuing && state().conversation.is_empty());
        pipe.clear();
        assert!(worker
            .write_to(&mut pipe, Request::Send(draft.clone()))
            .await
            .is_ok());
        assert_eq!(serde_json::from_slice::<Command>(&pipe).unwrap(), draft);
        assert_eq!(state().sent, 1);
    }

    #[tokio::test]
    async fn only_an_explicit_mic_continuation_can_listen_once_after_unpause() {
        for listen in [false, true] {
            let (mut worker, session) = connected();
            worker.apply(
                CLIENT,
                Output::Event(Event::Speaker {
                    available: true,
                    on: true,
                }),
            );
            worker.apply(CLIENT, usage(true));
            let paused = session.snapshot();
            session.continue_budget(&paused, listen);
            // A rejected duplicate must not change the choice made by the first request.
            session.continue_budget(&paused, !listen);
            assert_eq!(flush(&mut worker).await, [Command::ContinueBudget]);
            session.send(Command::Speaker { on: false });
            assert_eq!(flush(&mut worker).await, [Command::Speaker { on: false }]);
            worker.apply(
                CLIENT,
                Output::Event(Event::Speaker {
                    available: true,
                    on: false,
                }),
            );
            assert!(session.snapshot().budget_paused());
            worker.apply(
                CLIENT,
                Output::Event(Event::TokenUsage {
                    tokens: 50,
                    budget_tokens: 100,
                }),
            );
            worker.apply(
                CLIENT,
                Output::Event(Event::BudgetNotice {
                    tokens: false,
                    percent: 60,
                }),
            );
            assert_eq!(session.snapshot().mic_resume_ready(), None);
            session.finish_mic_resume(paused.resume_id, true);
            assert!(flush(&mut worker).await.is_empty());
            worker.apply(CLIENT, usage(false));
            let ready = session.snapshot();
            assert!(!ready.mic_on);
            assert_eq!(ready.mic_resume_ready(), listen.then_some(paused.resume_id));
            for _ in 0..2 {
                session.finish_mic_resume(paused.resume_id, true);
            }
            let sent = flush(&mut worker).await;
            if listen {
                assert_eq!(sent, [Command::Listen { on: true }]);
            } else {
                assert!(sent.is_empty());
            }
            assert_eq!(session.snapshot().mic_resume_ready(), None);
            assert!(
                !session.snapshot().mic_on,
                "only the client reports an open mic"
            );
        }
    }

    #[tokio::test]
    async fn a_retry_or_new_pause_rejects_both_stages_of_a_stale_mic_request() {
        let (mut worker, session) = connected();
        worker.apply(CLIENT, usage(true));
        let old = session.snapshot();
        session.continue_budget(&old, true);
        worker.update(|s| s.starting(Mode::Live, 1));
        worker.apply(
            CLIENT,
            Output::Event(Event::Connected {
                session_id: "s".into(),
            }),
        );
        worker.apply(
            CLIENT,
            Output::Event(Event::Mic {
                available: true,
                on: false,
            }),
        );
        worker.apply(CLIENT, usage(true));
        assert!(flush(&mut worker).await.is_empty());
        session.continue_budget(&session.snapshot(), true);
        assert_eq!(flush(&mut worker).await, [Command::ContinueBudget]);
        worker.apply(CLIENT, usage(false));
        let id = session.snapshot().mic_resume_ready().unwrap();
        session.finish_mic_resume(id, true);
        worker.apply(CLIENT, usage(true));
        worker.apply(CLIENT, usage(false));
        assert!(flush(&mut worker).await.is_empty());
        assert_eq!(session.snapshot().mic_resume_ready(), None);
    }

    #[tokio::test]
    async fn stop_rejection_or_lost_permission_cancels_pending_voice() {
        for event in [
            Event::Stopped {
                by: kotodama_proto::app::StopBy::Escape,
            },
            Event::Error {
                message: "refused".into(),
            },
            Event::Mic {
                available: false,
                on: false,
            },
            Event::Permission {
                name: crate::Permission::Microphone,
                granted: false,
            },
        ] {
            let (mut worker, session) = connected();
            worker.apply(CLIENT, usage(true));
            let paused = session.snapshot();
            session.continue_budget(&paused, true);
            assert_eq!(flush(&mut worker).await, [Command::ContinueBudget]);
            worker.apply(CLIENT, Output::Event(event));
            worker.apply(CLIENT, usage(false));
            assert_eq!(session.snapshot().mic_resume_ready(), None);
            session.finish_mic_resume(paused.resume_id, true);
            assert!(flush(&mut worker).await.is_empty());
        }
    }

    #[tokio::test]
    async fn failed_or_refused_continuations_never_arm_the_microphone() {
        let (mut worker, session) = connected();
        worker.apply(CLIENT, usage(true));
        let paused = session.snapshot();
        session.continue_budget(&paused, true);
        let request = worker.input.try_recv().unwrap();
        let (mut closed, other) = tokio::io::duplex(32);
        drop(other);
        assert!(worker.write_to(&mut closed, request).await.is_err());
        assert!(!session.snapshot().continuing);
        worker.apply(CLIENT, usage(false));
        assert_eq!(session.snapshot().mic_resume_ready(), None);

        worker.apply(CLIENT, usage(true));
        worker.apply(
            CLIENT,
            Output::Event(Event::Mic {
                available: false,
                on: false,
            }),
        );
        session.continue_budget(&session.snapshot(), true);
        assert!(flush(&mut worker).await.is_empty());
        session.send(Command::ContinueBudget);
        assert_eq!(flush(&mut worker).await, [Command::ContinueBudget]);
        worker.apply(CLIENT, usage(false));
        assert_eq!(session.snapshot().mic_resume_ready(), None);
    }

    #[tokio::test]
    async fn a_stop_or_failed_final_permission_check_wins_before_listen_is_written() {
        for stop in [false, true] {
            let (mut worker, session) = connected();
            worker.apply(CLIENT, usage(true));
            session.continue_budget(&session.snapshot(), true);
            assert_eq!(flush(&mut worker).await, [Command::ContinueBudget]);
            worker.apply(CLIENT, usage(false));
            let id = session.snapshot().mic_resume_ready().unwrap();
            if stop {
                session.finish_mic_resume(id, true);
                session.send(Command::Stop);
            } else {
                session.finish_mic_resume(id, false);
            }
            session.finish_mic_resume(id, true);
            let sent = flush(&mut worker).await;
            assert_eq!(sent, if stop { vec![Command::Stop] } else { vec![] });
            assert_eq!(session.snapshot().mic_resume_ready(), None);
        }
    }

    #[test]
    fn packaged_programs_have_their_own_directory() {
        let programs = Programs::beside_app().unwrap();
        let app = env::current_exe().unwrap();
        let dir = app.parent().unwrap();
        #[cfg(target_os = "macos")]
        let bin = dir.parent().unwrap().join("Helpers");
        #[cfg(not(target_os = "macos"))]
        let bin = dir.join("nsh/assets/bin");
        let suffix = env::consts::EXE_SUFFIX;
        assert_eq!(programs.client, bin.join(format!("kotodama{suffix}")));
        assert_eq!(
            programs.gateway,
            bin.join(format!("kotodama-gateway{suffix}"))
        );
    }

    #[tokio::test]
    async fn fresh_tokens_and_no_credentials_in_diagnostics() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("kotodama.toml");
        std::fs::write(
            &path,
            "[gateway]\nmodel='wss://user:private-key@localhost/?key=other-key'",
        )
        .unwrap();
        let settings = Settings::load(&path).unwrap();
        let secrets = Secrets::new(&settings).ok().unwrap();
        assert!(
            secrets.token.len() == 64
                && secrets.token != Secrets::new(&settings).ok().unwrap().token
        );
        let message = format!("{} private-key other-key", secrets.token);
        let (tx, mut rx) = channel::channel(8);
        read(
            message.as_bytes(),
            GATEWAY,
            false,
            secrets.clone(),
            tx.clone(),
        )
        .await;
        let events = format!(
            r#"{{"type":"hello","v":1,"version":"test"}}
{{"type":"paused_task","message":"{message}","note":{{"lines":[1],"done":1}}}}
{{"type":"ended","error":"{message}"}}"#
        );
        read(events.as_bytes(), CLIENT, true, secrets.clone(), tx).await;
        let Output::Log(log) = rx.recv().await.unwrap().1 else {
            panic!("missing log")
        };
        assert!(!log.contains(&secrets.token) && !log.contains("-key"));
        assert!(matches!(
            rx.recv().await.unwrap().1,
            Output::Event(Event::Hello { .. })
        ));
        let Output::Event(Event::PausedTask { message, .. }) = rx.recv().await.unwrap().1 else {
            panic!("missing pause event")
        };
        assert_eq!(message, log);
        let Output::Event(Event::Ended { error }) = rx.recv().await.unwrap().1 else {
            panic!("missing ended event")
        };
        assert_eq!(error, Some(log));
    }

    #[test]
    fn address_parts_are_private_but_not_every_short_word() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("kotodama.toml");
        std::fs::write(
            &path,
            "[gateway]\nmodel='wss://someone:xyz@example.org/private?key=foobar&v=1'",
        )
        .unwrap();
        let settings = Settings::load(&path).unwrap();
        let secrets = Secrets::new(&settings).ok().unwrap();
        for fragment in [
            "someone",
            "xyz",
            "/private",
            "foobar",
            &settings.gateway().model,
        ] {
            assert_eq!(secrets.clean(fragment), "[redacted]");
        }
        assert_eq!(secrets.clean("took 11 ms"), "took 11 ms");
    }
}
