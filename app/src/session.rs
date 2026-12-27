//! The commands behind the menu and both windows.

use std::env;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use kotodama_app_core::settings::{self, AppSettings, Overlay, Preferences, Screen, Settings};
use kotodama_app_core::{Command, Mode, Programs, Session, State, Status};
use kotodama_proto::ModelSpeed;
use nsh_core::desktop::Shortcut;
use nsh_core::element::desktop::{WindowRef, quit};
use nsh_core::prelude::*;

use crate::permissions;
use crate::settings::{self as editor, Form, Page};
use crate::words::Controls;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Editor {
    Main,
    Quick,
}

/// Window-local shortcut. This never registers a system-wide microphone key.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum MicKey {
    Standard,
    Shift,
    Off,
}

impl MicKey {
    fn from_saved(key: &str) -> Self {
        [Self::Standard, Self::Shift]
            .into_iter()
            .find(|choice| choice.matches(key, cfg!(target_os = "macos")))
            .unwrap_or(Self::Off)
    }

    /// Compare parsed shortcuts, including aliases such as CommandOrControl.
    fn matches(self, hotkey: &str, apple: bool) -> bool {
        let Some(binding) = self.binding() else {
            return false;
        };
        Shortcut::parse(hotkey, apple).is_ok_and(|key| Ok(key) == Shortcut::parse(binding, apple))
    }

    fn conflicts(self, hotkey: &str) -> bool {
        self.matches(hotkey, cfg!(target_os = "macos"))
    }

    fn available(self, hotkey: &str) -> Self {
        if self.conflicts(hotkey) {
            Self::Off
        } else {
            self
        }
    }

    fn save(self, config: &Path, current: &Preferences) -> Result<(), settings::Error> {
        let mut app = AppSettings::load(config)?;
        if app.error().is_some() {
            return Err(settings::Error::Settings(
                "请先修复 app.toml 并重新加载设置。",
            ));
        }
        if self.conflicts(&current.hotkey) || self.conflicts(&app.preferences().hotkey) {
            return Err(settings::Error::Settings(
                "这个组合已用于快捷输入，请选择其他组合",
            ));
        }
        if app.preferences().mic_hotkey != current.mic_hotkey {
            return Err(settings::Error::Conflict);
        }
        app.save(&[("mic_hotkey", self.binding().unwrap_or_default().into())])
    }

    pub fn binding(self) -> Option<&'static str> {
        match self {
            Self::Standard => Some("mod+d"),
            Self::Shift => Some("mod+shift+d"),
            Self::Off => None,
        }
    }

    pub fn label(self) -> &'static str {
        match (self, cfg!(target_os = "macos")) {
            (Self::Standard, true) => "⌘D",
            (Self::Standard, false) => "Ctrl+D",
            (Self::Shift, true) => "⇧⌘D",
            (Self::Shift, false) => "Ctrl+Shift+D",
            (Self::Off, _) => "关闭",
        }
    }
}

/// The settings window replaces its snapshot after both saves and reloads.
/// Let open editors release a conflicting binding immediately.
#[derive(Clone, Copy)]
pub struct UiPreferences {
    config: Stored<PathBuf>,
    saved: Signal<Preferences>,
    pub mic_key: Memo<MicKey>,
    pub mic_error: Signal<Option<&'static str>>,
}

impl UiPreferences {
    fn load(config: Stored<PathBuf>, error: Signal<Option<String>>) -> Self {
        let saved = signal(match AppSettings::load(&config.get()) {
            Ok(app) if app.error().is_none() => app.preferences().clone(),
            _ => {
                error.set(Some("无法读取 app.toml，暂用默认设置".into()));
                Preferences {
                    mic_hotkey: String::new(),
                    ..Preferences::default()
                }
            }
        });
        Self {
            config,
            saved,
            mic_key: computed(move || saved.with(|p| MicKey::from_saved(&p.mic_hotkey))),
            mic_error: signal(None),
        }
    }

    pub fn get(self) -> Preferences {
        self.saved.get_untracked()
    }

    pub fn replace(self, prefs: Preferences) {
        self.saved
            .set(Self::from_editor(&self.config.get(), &self.get(), prefs));
        self.mic_error.set(None);
    }

    // A form opened before a shortcut change can return its old app snapshot
    // when saving unrelated gateway settings. Accept an actual reload instead.
    fn from_editor(config: &Path, current: &Preferences, mut next: Preferences) -> Preferences {
        if next.mic_hotkey != current.mic_hotkey
            && !matches!(AppSettings::load(config), Ok(app) if app.error().is_none()
                && app.preferences().mic_hotkey == next.mic_hotkey)
        {
            next.mic_hotkey.clone_from(&current.mic_hotkey);
        }
        next
    }

    pub fn mic_conflict(self, key: MicKey) -> bool {
        self.saved.with(|p| key.conflicts(&p.hotkey))
    }

    pub fn active_mic_key(self) -> MicKey {
        self.saved.with(|p| self.mic_key.get().available(&p.hotkey))
    }

    pub fn select_mic_key(self, key: MicKey) {
        self.mic_error.set(None);
        if self.mic_key.get() == key {
            return;
        }
        match key.save(&self.config.get(), &self.get()) {
            Ok(()) => self
                .saved
                .update(|p| p.mic_hotkey = key.binding().unwrap_or_default().into()),
            Err(e) => self.mic_error.set(Some(match e {
                settings::Error::Conflict => "快捷键已在别处更改，请重新加载设置。",
                settings::Error::Settings(reason) => reason,
                _ => "无法保存快捷键，请检查 app.toml 是否可读写。",
            })),
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
pub enum QuickCommand {
    Teaching(bool),
    Speed(ModelSpeed),
    Clear,
    PauseTask,
    RetryTask,
}

impl QuickCommand {
    fn text(self) -> &'static str {
        match self {
            Self::Teaching(true) => "/teach",
            Self::Teaching(false) => "/act",
            Self::Speed(ModelSpeed::Fast) => "/speed fast",
            Self::Speed(ModelSpeed::Balanced) => "/speed balanced",
            Self::Speed(ModelSpeed::Thorough) => "/speed thorough",
            Self::Clear => "/clear",
            Self::PauseTask => "暂停",
            Self::RetryTask => "继续执行",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum VoiceRoute {
    #[default]
    Mock,
    TextOnly,
    DictationOff,
    DirectLocal,
    Provider,
}

impl VoiceRoute {
    // Match the gateway's choice. An explicit Mac language takes precedence
    // over an API transcription model, even when the latter is configured.
    fn for_model(model: &str, language: &str, api_transcription: bool, mac: bool) -> Self {
        match (model, language) {
            ("mock", _) => Self::Mock,
            ("local", _) => Self::TextOnly,
            ("direct", "off") => Self::DictationOff,
            ("direct", "auto") if api_transcription => Self::Provider,
            ("direct", _) if mac => Self::DirectLocal,
            ("direct", _) => Self::DictationOff,
            _ => Self::Provider,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum VoiceEntry {
    Speak,
    Model,
    Devices,
    AudioFile,
}

impl VoiceEntry {
    pub fn label(self) -> &'static str {
        match self {
            Self::Speak => "开始说话",
            Self::Model => "设置模型",
            Self::Devices => "设置麦克风",
            Self::AudioFile => "查看音频设置",
        }
    }

    fn page(self) -> Option<Page> {
        match self {
            Self::Speak => None,
            Self::Model => Some(Page::Model),
            Self::Devices => Some(Page::Devices),
            Self::AudioFile => Some(Page::Devices),
        }
    }
}

#[derive(Clone, Default, PartialEq)]
pub struct Safety {
    pub live: bool,
    pub direct: bool,
    pub screen: bool,
    pub mic: bool,
    pub audio_file: bool,
    pub voice: VoiceRoute,
    /// Include loopback origins too. A local proxy can forward a request.
    pub audio_endpoint: Option<String>,
    pub allow_all: bool,
    /// The island should be there to ask.
    pub island: bool,
    pub remote: Option<String>,
    /// A built-in model example, captured with the session's configuration.
    pub example: Option<&'static str>,
}

// URLs may carry credentials in the user info, path or query.
pub fn destination(model: &str) -> String {
    url::Url::parse(model)
        .map(|url| url.origin().ascii_serialization())
        .unwrap_or_else(|_| "远程模型".into())
}

impl Safety {
    fn load(path: &Path) -> Result<Self, settings::Error> {
        let file = Settings::load(path)?;
        Ok(Self::from_file(&file))
    }

    pub fn from_file(file: &Settings) -> Self {
        let remote = file
            .remote_model()
            .then(|| destination(file.model_endpoint()));
        let screen = file.client().screen == Screen::Native;
        let marks = screen && file.client().overlay != Overlay::Off;
        Self {
            live: file.client().live,
            direct: file.gateway().model == "direct",
            mic: file.client().mic && file.client().audio_file.is_none(),
            audio_file: file.client().audio_file.is_some(),
            voice: VoiceRoute::for_model(
                &file.gateway().model,
                &file.gateway().speech_language,
                env::var("KOTODAMA_TRANSCRIPTION_MODEL").is_ok_and(|v| !v.is_empty()),
                cfg!(target_os = "macos"),
            ),
            audio_endpoint: (file.client().mic || file.client().audio_file.is_some())
                .then(|| file.model_endpoint())
                .filter(|uri| !matches!(*uri, "local" | "mock"))
                .map(destination),
            screen,
            allow_all: file.gateway().unsafe_allow_all,
            island: cfg!(any(target_os = "macos", windows)) && marks,
            remote,
            example: match file.gateway().model.as_str() {
                "local" if marks => Some("圈出保存按钮，或输入“怎么开始”"),
                "mock" if marks => Some("试试“帮我圈出屏幕右上角”"),
                "local" | "mock" => Some("试试“怎么开始”"),
                _ => None,
            },
        }
    }

    pub fn voice_entry(&self) -> VoiceEntry {
        if self.audio_file {
            VoiceEntry::AudioFile
        } else if matches!(
            self.voice,
            VoiceRoute::Mock | VoiceRoute::TextOnly | VoiceRoute::DictationOff
        ) {
            VoiceEntry::Model
        } else if !self.mic {
            VoiceEntry::Devices
        } else {
            VoiceEntry::Speak
        }
    }

    pub fn audio_notice(&self) -> Option<String> {
        let source = if self.mic {
            "会话启动即开麦，即使你只发送文字。"
        } else if self.audio_file {
            "开始即读取配置的音频文件，不使用麦克风。"
        } else {
            return None;
        };
        let route = match (self.voice, &self.remote) {
            (VoiceRoute::Mock | VoiceRoute::TextOnly, _) => "当前模型不支持语音指令。".to_owned(),
            (VoiceRoute::DictationOff, _) => "语音转写未开启。".to_owned(),
            (VoiceRoute::DirectLocal, Some(_)) => {
                "使用本机听写，音频留在本机，转写文字会发送给模型。".to_owned()
            }
            (VoiceRoute::DirectLocal, None) => {
                "使用本机听写，音频留在本机。本机模型服务可能转发文字和画面。".to_owned()
            }
            (VoiceRoute::Provider, Some(host)) => {
                format!("音频会发送到 {host}，请确认你信任此服务。")
            }
            (VoiceRoute::Provider, None) => format!(
                "音频会发送到 {}，本机服务也可能转发到云端。",
                self.audio_endpoint.as_deref().unwrap_or("本机服务")
            ),
        };
        Some(format!("{source}{route}"))
    }

    fn retry_allowed(&self, current: &Self) -> bool {
        // A replacement client starts its audio source unmuted. In
        // particular, never treat a previous mute as permission to reopen it.
        !self.mic && !self.audio_file && self == current
    }

    fn mode(&self, confirmed: bool) -> Option<Mode> {
        // The client opens configured audio at startup, before Connected.
        // Sending Listen(false) later could already have leaked samples.
        if !confirmed
            && (self.live || self.screen || self.remote.is_some() || self.mic || self.audio_file)
        {
            None
        } else if self.live {
            Some(Mode::Live)
        } else {
            Some(Mode::DryRun)
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Start {
    Session(Editor),
    Speak(Editor),
    Send(Editor),
}

impl Start {
    /// Whose window asks for the confirmation.
    pub fn editor(self) -> Editor {
        match self {
            Self::Session(editor) | Self::Speak(editor) | Self::Send(editor) => editor,
        }
    }
}

#[derive(Clone, PartialEq)]
struct Pending {
    /// Toolbar commands share the pipe but never own an editor's draft.
    editor: Option<Editor>,
    text: String,
    sent: u64,
    retry: usize,
}

#[derive(Debug, PartialEq)]
enum Delivery {
    Waiting,
    Clear,
    Edited,
    AlreadyPaused,
    Interrupted,
}

fn paused_draft_notice(s: &State, text: &str) -> &'static str {
    if s.is_task_pause(text) {
        "会话已因用量暂停，草稿已保留，无需重发暂停指令。"
    } else {
        "未送达，草稿已保留。恢复会话后请确认再发送。"
    }
}

fn send_overtaken_by_pause(shown: Controls, current: Controls, text: &str) -> bool {
    current.paused && shown.can_send(text, false)
}

impl Pending {
    fn delivery(
        &self,
        sent: u64,
        retry: usize,
        status: Status,
        draft: &str,
        confirmed: u64,
    ) -> Delivery {
        let stopped = matches!(status, Status::Failed | Status::NotRunning);
        // The worker resets its retry count after a minute of stable service.
        let reconnecting = status == Status::Starting && retry > 0;
        // Coalesced notifications can contain both acceptance and pause.
        // A local write to an older helper still cannot prove delivery.
        if status == Status::Paused && confirmed <= self.sent {
            // The budget banner covers a missed pause button. A typed
            // pause still needs a receipt before we can clear the draft.
            if self.editor.is_none()
                && retry == self.retry
                && self.text == QuickCommand::PauseTask.text()
            {
                Delivery::AlreadyPaused
            } else {
                Delivery::Interrupted
            }
        } else if sent != self.sent {
            if draft == self.text {
                Delivery::Clear
            } else {
                Delivery::Edited
            }
        } else if retry != self.retry || reconnecting || stopped {
            Delivery::Interrupted
        } else {
            Delivery::Waiting
        }
    }
}

#[derive(Clone, Copy)]
pub struct Ui {
    pub session: Stored<Session>,
    pub config: Stored<PathBuf>,
    pub settings: Form,
    pub restart_needed: Signal<bool>,
    restarting: Stored<bool>,
    relaunch: Stored<bool>,
    pub prefs: UiPreferences,
    pub safety: Signal<Safety>,
    pub running_safety: Stored<Safety>,
    pub state: Signal<Arc<State>>,
    pub controls: Memo<Controls>,
    pub error: Signal<Option<String>>,
    pub blocked: Signal<bool>,
    pub shortcut_failed: Signal<bool>,
    /// Screenshots and remote desktops show the windows.
    pub visible: Signal<bool>,
    pub confirm: Signal<Option<Start>>,
    main: Signal<String>,
    quick: Signal<String>,
    pub popup: Stored<Option<WindowRef>>,
    /// The input box came up by itself, and leaves so.
    pub uninvited: Signal<bool>,
    pending: Signal<Option<Pending>>,
    starting: Signal<Option<Mode>>,
    pub ending: Signal<bool>,
    quitting: Stored<bool>,
}

fn config_path() -> io::Result<PathBuf> {
    let mut args = env::args_os().skip(1);
    if args.any(|a| a == "--config") {
        return args
            .next()
            .map(PathBuf::from)
            .ok_or_else(|| io::Error::other("--config 缺少路径"));
    }
    match env::var_os("KOTODAMA_CONFIG").filter(|v| !v.is_empty()) {
        Some(path) => Ok(path.into()),
        None => settings::config_path(),
    }
}

impl Ui {
    pub fn new() -> io::Result<Self> {
        let config = std::path::absolute(config_path()?)?;
        let mut programs = Programs::beside_app()?;
        if let Some(path) = env::var_os("KOTODAMA_CLIENT") {
            programs.client = path.into();
        }
        if let Some(path) = env::var_os("KOTODAMA_GATEWAY") {
            programs.gateway = path.into();
        }
        let (session, mut changed) = Session::new(programs, config.clone())?;
        let ui = Self::from_session(config, session);
        spawn(async move {
            // Wait off the engine thread, then pick up the latest snapshot.
            while let Ok((rx, Ok(()))) = blocking(move || {
                let result = changed.recv();
                (changed, result)
            })
            .await
            {
                changed = rx;
                batch(|| ui.refresh());
            }
        });
        Ok(ui)
    }

    fn from_session(config: PathBuf, session: Session) -> Self {
        let error = signal(None);
        let config = stored(config);
        let prefs = UiPreferences::load(config, error);
        let safety = Safety::load(&config.get()).unwrap_or_else(|e| {
            error.set(Some(format!("配置有误 · {e}")));
            Safety::default()
        });
        let state = signal_with(session.snapshot(), SignalEquals::Never);
        let starting = signal(None);
        Self {
            session: stored(session),
            config,
            settings: Form::new(),
            restart_needed: signal(false),
            restarting: stored(false),
            relaunch: stored(false),
            visible: signal(prefs.get().show_in_capture),
            prefs,
            safety: signal(safety),
            running_safety: stored(Safety::default()),
            state,
            controls: computed(move || {
                let s = state.get();
                if starting.get().is_some() {
                    Controls::new(Status::Starting, 0)
                } else {
                    Controls::new(s.status(), s.retry)
                }
            }),
            error,
            shortcut_failed: signal(false),
            blocked: signal(false),
            confirm: signal(None),
            main: signal(String::new()),
            quick: signal(String::new()),
            popup: stored(None),
            uninvited: signal(false),
            pending: signal(None),
            starting,
            ending: signal(false),
            quitting: stored(false),
        }
    }

    #[cfg(test)]
    pub(crate) fn fixture() -> Self {
        // A private empty directory, no notification loop and no usable
        // child programs. Rendering never reads a user's preferences.
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("kotodama.toml");
        let programs = Programs {
            client: dir.path().join("no-client"),
            gateway: dir.path().join("no-gateway"),
        };
        let (session, _) = Session::new(programs, config.clone()).unwrap();
        let ui = Self::from_session(config, session);
        cleanup(move || drop(dir));
        ui
    }

    pub fn draft(self, editor: Editor) -> Signal<String> {
        match editor {
            Editor::Main => self.main,
            Editor::Quick => self.quick,
        }
    }

    pub fn placeholder(self, editor: Editor) -> &'static str {
        let controls = self.controls.get();
        if controls.paused {
            return "已暂停，可以先写草稿";
        }
        // Saving a model change does not replace the running session.
        if controls.running {
            let s = self.state.get();
            if s.mic_on
                || matches!(
                    s.turn,
                    kotodama_app_core::Turn::Waiting | kotodama_app_core::Turn::Replying
                )
            {
                "随时打字纠正，回车发送"
            } else {
                self.running_safety
                    .get()
                    .example
                    .unwrap_or("输入下一条消息…")
            }
        } else {
            self.safety.get().example.unwrap_or(match editor {
                Editor::Quick => "说点什么，回车开始会话",
                Editor::Main => "说点什么…",
            })
        }
    }

    pub fn unsafe_all(self) -> bool {
        self.safety.get().allow_all
            || self.controls.get().running && self.running_safety.get().allow_all
    }

    pub fn mode(self) -> Mode {
        self.starting.get().unwrap_or_else(|| self.state.get().mode)
    }

    pub fn mode_label(self) -> &'static str {
        let c = self.controls.get();
        if !c.running && self.safety.get().live {
            "真实操作需确认"
        } else {
            c.mode(self.mode())
        }
    }

    fn refresh(self) {
        let s = self.session.get().snapshot();
        let old = self.state.get();
        if Arc::ptr_eq(&old, &s) {
            return;
        }
        self.starting.set(None);
        self.state.set(s.clone());
        // Ask the worker to stop during its reconnect backoff. This UI-side
        // check cannot replace a check at process launch if the UI stalls.
        let retrying = s.retry > 0
            && (s.retry != old.retry
                || (old.session_id.is_some() && s.session_id != old.session_id));
        if retrying
            && !self.ending.get()
            && !matches!(s.status(), Status::Failed | Status::NotRunning)
        {
            let running = self.running_safety.get();
            if running.mic
                || running.audio_file
                || !Safety::load(&self.config.get()).is_ok_and(|new| running.retry_allowed(&new))
            {
                self.end();
                self.error.set(Some(
                    "连接已中断，请重新开始会话并确认设备与模型设置。".into(),
                ));
            }
        }
        // Notifications coalesce. The worker records an accepted mic request
        // until the gateway confirms this exact pause has ended.
        if let Some(id) = s
            .mic_resume_ready()
            .filter(|id| Some(*id) != old.mic_resume_ready())
        {
            let allowed = !self.ending.get()
                && !self.quitting.get()
                && self.confirm.get().is_none()
                && s.session_id == old.session_id
                && s.retry == old.retry
                && self.permitted(&s);
            self.session.get().finish_mic_resume(id, allowed);
        }
        let stopped = matches!(s.status(), Status::Failed | Status::NotRunning);
        if let Some(p) = self.pending.get() {
            let draft = p.editor.map(|editor| self.draft(editor).get());
            match p.delivery(
                s.sent,
                s.retry,
                s.status(),
                draft.as_deref().unwrap_or(""),
                s.confirmed_sent,
            ) {
                Delivery::Waiting => return,
                Delivery::Interrupted => {
                    self.error
                        .set(Some(if p.editor.is_some() && s.budget_paused() {
                            paused_draft_notice(&s, &p.text).into()
                        } else if p.editor.is_some() {
                            "发送中断，已保留草稿".into()
                        } else {
                            "会话指令未送达".into()
                        }))
                }
                Delivery::Edited | Delivery::AlreadyPaused => {}
                Delivery::Clear => {
                    if let Some(editor) = p.editor {
                        self.draft(editor).set(String::new());
                    }
                    // Keep the invited editor open for the reply and a
                    // correction. Never reopen or refocus it on delivery.
                }
            }
            self.pending.set(None);
        }
        if stopped {
            self.ending.set(false);
            self.restart_needed.set(false);
            if self.relaunch.get() {
                nsh_core::element::desktop::restart();
            } else if self.quitting.get() {
                quit();
            } else if self.restarting.replace(false) {
                // Re-read the file and take the normal confirmation path.
                self.start(Start::Session(Editor::Quick), false);
            }
        }
    }

    pub fn close_quick(self) {
        if let Some(w) = self.popup.get() {
            w.close();
        }
    }

    pub fn can_send(self, editor: Editor, composing: bool) -> bool {
        self.pending.with(Option::is_none)
            && !self.ending.get()
            && self.confirm.get().is_none()
            && self
                .draft(editor)
                .with(|text| self.controls.get().can_send(text, composing))
    }

    pub fn submit(self, editor: Editor, composing: bool) {
        if self.can_send(editor, composing) {
            self.start(Start::Send(editor), false);
        }
    }

    /// A control in an old window must not start or affect a different session.
    fn connected(self) -> Option<Arc<State>> {
        let s = self.session.get().snapshot();
        (self.controls.get().connected
            && !self.ending.get()
            && self.confirm.get().is_none()
            && s.session_id.is_some()
            && self
                .state
                .with(|shown| s.session_id == shown.session_id && s.retry == shown.retry))
        .then_some(s)
    }

    pub fn can_command(self) -> bool {
        let c = self.controls.get();
        c.connected
            && !c.paused
            && !self.ending.get()
            && self.confirm.get().is_none()
            && self.pending.with(Option::is_none)
    }

    pub fn offers_pause(self) -> bool {
        // The quick panel can mount before the first connection. Read the
        // signal first so a non-reactive safety snapshot cannot short-circuit
        // the subscription to future turns.
        self.state.get().can_pause_task() && self.running_safety.get().direct
    }

    pub fn offers_retry(self) -> bool {
        self.state.get().can_retry_task() && self.running_safety.get().direct
    }

    pub fn command(self, command: QuickCommand) {
        let Some(s) = self.connected() else { return };
        if !self.can_command() || s.budget_paused() {
            return;
        }
        if command == QuickCommand::PauseTask
            && (!self.offers_pause() || !s.can_pause_task() || s.sent != self.state.get().sent)
        {
            return;
        }
        if command == QuickCommand::RetryTask
            && (!self.offers_retry() || !s.can_retry_task() || s.sent != self.state.get().sent)
        {
            return;
        }
        if matches!(
            command,
            QuickCommand::Teaching(false) | QuickCommand::RetryTask
        ) && !self.permitted(&s)
        {
            return;
        }
        let text = command.text().to_owned();
        self.pending.set(Some(Pending {
            editor: None,
            text: text.clone(),
            sent: s.sent,
            retry: s.retry,
        }));
        // A toolbar command is only text. It cannot approve an operation.
        self.session.get().send(Command::Say { text });
    }

    fn permitted(self, s: &State) -> bool {
        let mut safety = self.running_safety.get();
        safety.live = s.mode == Mode::Live;
        let check = if permissions::missing(&safety, &s.permissions) {
            Err("请先允许会话所需的权限")
        } else {
            permissions::check(&safety)
        };
        if let Err(message) = check {
            self.error.set(Some(message.into()));
            self.blocked.set(true);
            editor::show(self, Page::Permissions);
            return false;
        }
        self.blocked.set(false);
        self.error.set(None);
        true
    }

    pub fn continue_budget(self) {
        self.resume(false);
    }

    /// Explicit voice continuation only. Ordinary Continue stays muted.
    pub fn resume_listening(self) {
        if self.has_mic() {
            self.resume(true);
        }
    }

    fn resume(self, listen: bool) {
        let Some(s) = self.connected() else { return };
        let shown = self.state.get();
        if self.controls.get().paused
            && s.budget_paused()
            && !s.continuing
            && s.confirmations.is_empty()
            && s.tools.is_empty()
            && (!listen || s.mic_available)
            && self.permitted(&s)
        {
            self.session.get().continue_budget(&shown, listen);
        }
    }

    pub fn voice_entry(self, editor: Editor, entry: VoiceEntry) {
        if self.controls.get().running || self.ending.get() || self.confirm.get().is_some() {
            return;
        }
        if let Some(page) = entry.page() {
            editor::show(self, page);
        } else {
            self.start(Start::Speak(editor), false);
        }
    }

    pub fn start(self, request: Start, confirmed: bool) {
        if self.ending.get()
            || self.starting.get().is_some()
            || self.quitting.get()
            || (confirmed && self.confirm.get() != Some(request))
            || (!confirmed && self.confirm.get().is_some())
        {
            return;
        }
        let session = self.session.get();
        let s = session.snapshot();
        let controls = Controls::new(s.status(), s.retry);
        // A button labelled “发送” must never start a different session.
        if controls.running != self.controls.get().running
            || s.session_id != self.state.get().session_id
        {
            return;
        }
        let draft = match request {
            Start::Session(_) | Start::Speak(_) if controls.running => return,
            Start::Session(_) | Start::Speak(_) => None,
            Start::Send(editor) => {
                let text = self.draft(editor).get();
                if self.pending.with(Option::is_some) {
                    return;
                }
                if send_overtaken_by_pause(self.controls.get(), controls, &text) {
                    session.missed_draft(&s, &text);
                    self.error.set(Some(paused_draft_notice(&s, &text).into()));
                    return;
                }
                if !controls.can_send(&text, false) {
                    return;
                }
                Some((editor, text))
            }
        };
        self.error.set(None);
        self.blocked.set(false);
        if !controls.running {
            let safety = match Safety::load(&self.config.get()) {
                Ok(safety) => safety,
                Err(e) => {
                    self.confirm.set(None);
                    self.error.set(Some(format!("配置有误 · {e}")));
                    editor::show(self, Page::Advanced);
                    return;
                }
            };
            let approved = confirmed && safety == self.safety.get();
            self.safety.set(safety.clone());
            if matches!(request, Start::Speak(_))
                && let Some(page) = safety.voice_entry().page()
            {
                self.confirm.set(None);
                editor::show(self, page);
                return;
            }
            if let Err(message) = permissions::check(&safety) {
                self.confirm.set(None);
                self.error.set(Some(message.into()));
                self.blocked.set(true);
                editor::show(self, Page::Permissions);
                return;
            }
            let Some(mode) = safety.mode(approved) else {
                self.confirm.set(Some(request));
                if request.editor() == Editor::Quick
                    && (self.popup.get().is_none() || self.uninvited.get())
                {
                    crate::quick(self);
                }
                return;
            };
            self.running_safety.replace(safety);
            self.starting.set(Some(mode));
            session.start(mode);
        }
        self.confirm.set(None);
        if let Some((editor, text)) = draft {
            if controls.running && text.trim() == "/act" && !self.permitted(&s) {
                return;
            }
            self.pending.set(Some(Pending {
                editor: Some(editor),
                text: text.clone(),
                sent: s.sent,
                retry: if controls.running { s.retry } else { 0 },
            }));
            session.send(Command::Say { text });
        }
    }

    pub fn end(self) {
        if !self.ending.get() {
            self.ending.set(true);
            self.session.get().stop();
        }
    }

    pub fn restart(self) {
        if self.controls.get().running && !self.ending.get() {
            self.restarting.replace(true);
            self.end();
        }
    }

    #[cfg(target_os = "macos")]
    pub fn relaunch(self) {
        self.relaunch.replace(true);
        self.quit();
    }

    pub fn quit(self) {
        self.quitting.replace(true);
        self.end();
    }

    pub fn has_mic(self) -> bool {
        self.state.get().mic_available && self.running_safety.get().mic
    }

    pub fn needs_voice_setup(self) -> bool {
        let c = self.controls.get();
        c.connected
            && !c.paused
            && (self.restart_needed.get()
                || !self.has_mic()
                || self.running_safety.get().voice_entry() != VoiceEntry::Speak)
    }

    /// Apply the choice the control displayed. A stale mute click must
    /// never unmute a microphone just switched off from another window.
    pub fn set_mic(self, on: bool) {
        let Some(s) = self.connected() else { return };
        if self.has_mic()
            && s.mic_available
            && !s.budget_paused()
            && s.mic_on != on
            && (!on || self.permitted(&s))
        {
            self.session.get().send(Command::Listen { on });
        }
    }

    pub fn reply(self, session_id: &Option<String>, retry: usize, command: Command) {
        let Some(s) = self.connected() else { return };
        if s.session_id == *session_id && s.retry == retry && !s.budget_paused() {
            self.session.get().send(command);
        }
    }

    pub fn stop(self) {
        self.session.get().send(Command::Stop);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn speaking_is_an_explicit_start_and_never_submits_a_draft() {
        for editor in [Editor::Main, Editor::Quick] {
            assert_eq!(Start::Speak(editor).editor(), editor);
            assert_ne!(Start::Speak(editor), Start::Send(editor));
            assert_ne!(Start::Speak(editor), Start::Session(editor));
        }
        let mut safety = Safety::default();
        assert_eq!(safety.voice_entry(), VoiceEntry::Model);
        safety.voice = VoiceRoute::DirectLocal;
        assert_eq!(safety.voice_entry(), VoiceEntry::Devices);
        safety.mic = true;
        assert_eq!(safety.voice_entry(), VoiceEntry::Speak);
        assert_eq!(safety.mode(false), None);
        assert_eq!(safety.mode(true), Some(Mode::DryRun));
        assert!(safety.audio_notice().unwrap().contains("本机听写"));
        safety.mic = false;
        safety.audio_file = true;
        assert_eq!(safety.voice_entry(), VoiceEntry::AudioFile);
        assert_eq!(safety.mode(false), None);
        assert!(safety.audio_notice().unwrap().contains("不使用麦克风"));
    }

    #[test]
    fn a_retry_requires_unchanged_settings_and_no_audio_source() {
        let mut s = Safety::default();
        assert!(s.retry_allowed(&s));
        let old = s.clone();
        s.mic = true;
        assert!(!old.retry_allowed(&s));
        assert!(!s.retry_allowed(&s));
        s.mic = false;
        s.audio_file = true;
        assert!(!s.retry_allowed(&s));
        s.audio_file = false;
        s.remote = Some("https://example.test".into());
        assert!(!old.retry_allowed(&s));
    }

    #[test]
    fn speech_disclosure_tracks_the_gateway_and_never_prints_a_private_url() {
        use VoiceRoute::*;
        for (model, lang, api, mac, expected) in [
            ("mock", "auto", true, true, Mock),
            ("local", "auto", true, true, TextOnly),
            ("direct", "off", true, true, DictationOff),
            ("direct", "auto", true, true, Provider),
            ("direct", "auto", false, true, DirectLocal),
            ("direct", "zh-CN", true, true, DirectLocal),
            ("direct", "auto", false, false, DictationOff),
            ("wss://example.test", "off", false, true, Provider),
        ] {
            assert_eq!(VoiceRoute::for_model(model, lang, api, mac), expected);
        }
        let mut safety = Safety {
            mic: true,
            voice: Provider,
            remote: Some(destination("wss://example.test:8443/private?secret=1234")),
            ..Default::default()
        };
        let message = safety.audio_notice().unwrap();
        assert!(message.contains("音频会发送到 wss://example.test:8443"));
        assert!(!message.contains("private") && !message.contains("secret"));
        let shown = safety.clone();
        safety.voice = DirectLocal;
        assert!(safety != shown);
        let text = safety.audio_notice().unwrap();
        assert!(text.contains("音频留在本机") && text.contains("转写文字会发送给模型"));
    }

    #[test]
    fn only_an_explicit_confirmation_of_a_live_file_can_start_live() {
        let mut safety = Safety::default();
        assert_eq!(safety.mode(false), Some(Mode::DryRun));
        safety.screen = true;
        assert_eq!(safety.mode(false), None);
        assert_eq!(safety.mode(true), Some(Mode::DryRun));
        safety.screen = false;
        safety.remote = Some("wss://example.org".into());
        assert_eq!(safety.mode(false), None);
        assert_eq!(safety.mode(true), Some(Mode::DryRun));
        safety.remote = None;
        safety.live = true;
        assert_eq!(safety.mode(false), None);
        assert_eq!(safety.mode(true), Some(Mode::Live));
    }

    #[test]
    fn the_notice_names_the_server_without_its_credentials() {
        assert_eq!(
            destination("wss://alice:demo@example.org:8443/private?key=abcdef"),
            "wss://example.org:8443"
        );
    }

    #[test]
    fn direct_notice_uses_the_configured_origin_and_only_loopback_is_local() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("kotodama.toml");
        for (base, remote) in [
            (
                "https://example.test:8443/private/v1",
                Some("https://example.test:8443"),
            ),
            ("https://192.168.1.5/v1", Some("https://192.168.1.5")),
            ("http://127.0.0.1:8000/v1", None),
            ("http://[::1]:8000/v1", None),
        ] {
            let config = format!(
                "[client]\nscreen='synthetic'\nlive=false\n[gateway]\nmodel='direct'\napi_base='{base}'"
            );
            std::fs::write(&path, config).unwrap();
            let s = Safety::load(&path).unwrap();
            assert_eq!(s.remote.as_deref(), remote);
            assert_eq!(s.mode(false).is_none(), remote.is_some());
            assert_eq!(s.mode(true), Some(Mode::DryRun));
        }
    }

    #[test]
    fn toolbar_sends_only_bound_commands_and_never_owns_a_draft() {
        for (cmd, text) in [
            (QuickCommand::Teaching(true), "/teach"),
            (QuickCommand::Teaching(false), "/act"),
            (QuickCommand::Clear, "/clear"),
            (QuickCommand::PauseTask, "暂停"),
            (QuickCommand::RetryTask, "继续执行"),
            (QuickCommand::Speed(ModelSpeed::Fast), "/speed fast"),
            (QuickCommand::Speed(ModelSpeed::Thorough), "/speed thorough"),
            (QuickCommand::Speed(ModelSpeed::Balanced), "/speed balanced"),
        ] {
            assert_eq!(cmd.text(), text);
            let pending = Pending {
                editor: None,
                text: cmd.text().into(),
                sent: 4,
                retry: 0,
            };
            assert_eq!(
                pending.delivery(5, 0, Status::Idle, "", 0),
                Delivery::Edited
            );
        }
    }

    #[test]
    fn shortcuts_are_window_local_platform_keys_and_can_be_disabled() {
        assert_eq!(Preferences::default().mic_hotkey, "mod+d");
        assert!(MicKey::Off.binding().is_none());
        for apple in [true, false] {
            for key in [MicKey::Standard, MicKey::Shift] {
                let parsed =
                    nsh_core::keymap::Keystroke::parse_with(key.binding().unwrap(), apple).unwrap();
                let platform = if apple { "cmd" } else { "ctrl" };
                let shift = if key == MicKey::Shift { "+shift" } else { "" };
                let expected = format!("{platform}{shift}+d");
                assert_eq!(
                    parsed,
                    nsh_core::keymap::Keystroke::parse_with(&expected, apple).unwrap()
                );
            }
        }
    }

    #[test]
    fn quick_entry_takes_priority_including_aliases_and_modifier_order() {
        for (apple, hotkey, other) in [(true, "Command+D", "CTRL+D"), (false, "Control+d", "CMD+D")]
        {
            assert!(MicKey::Standard.matches(hotkey, apple));
            assert!(!MicKey::Standard.matches(other, apple));
            assert!(MicKey::Shift.matches("SHIFT+CommandOrControl+D", apple));
            assert!(!MicKey::Standard.matches("shift+mod+d", apple));
            assert!(!MicKey::Off.matches("", apple));
        }
        let chosen = MicKey::Shift;
        assert_eq!(chosen.available("mod+shift+d"), MicKey::Off);
        assert_eq!(chosen.available("mod+d"), chosen);
        assert_eq!(chosen.available(""), chosen);
        assert_eq!(MicKey::from_saved("not-a-key"), MicKey::Off);
    }

    #[test]
    fn shortcut_selection_survives_a_relaunch_and_rechecks_the_saved_hotkey() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("kotodama.toml");
        let read = || AppSettings::load(&config).unwrap().preferences().clone();
        let app = dir.path().join("app.toml");
        std::fs::write(&app, "hotkey='Ctrl+K' # global\r\n[extra]\r\nfield = 7").unwrap();
        assert_eq!(MicKey::from_saved(&read().mic_hotkey), MicKey::Standard);
        for key in [MicKey::Shift, MicKey::Off, MicKey::Standard] {
            key.save(&config, &read()).unwrap();
            let saved = read();
            assert_eq!(saved.mic_hotkey, key.binding().unwrap_or_default());
            assert_eq!(MicKey::from_saved(&saved.mic_hotkey), key);
            assert_eq!(saved.hotkey, "Ctrl+K");
        }
        let text = std::fs::read_to_string(&app).unwrap();
        assert!(text.contains("hotkey='Ctrl+K' # global\r\n"));
        assert!(text.ends_with("[extra]\r\nfield = 7"));
        let active = read();
        let mut prefs = AppSettings::load(&config).unwrap();
        prefs.save(&[("hotkey", "mod+shift+d".into())]).unwrap();
        assert!(MicKey::Shift.save(&config, &active).is_err());
        let conflicting = read();
        prefs.save(&[("hotkey", "".into())]).unwrap();
        assert!(MicKey::Shift.save(&config, &conflicting).is_err());
        assert_eq!(read().mic_hotkey, "mod+d");
        assert!(!config.exists());
    }

    #[test]
    fn changing_the_mic_shortcut_never_overwrites_stale_or_broken_preferences() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("kotodama.toml");
        let path = dir.path().join("app.toml");
        let mut pending = AppSettings::load(&config).unwrap();
        MicKey::Off.save(&config, pending.preferences()).unwrap();
        assert!(matches!(
            MicKey::Shift.save(&config, pending.preferences()),
            Err(settings::Error::Conflict)
        ));
        assert!(matches!(
            pending.save(&[("mic_hotkey", "mod+shift+d".into())]),
            Err(settings::Error::Conflict)
        ));
        assert_eq!(
            AppSettings::load(&config).unwrap().preferences().mic_hotkey,
            ""
        );
        for text in ["hotkey = [", "mic_hotkey = 1", "hotkey = false"] {
            std::fs::write(&path, text).unwrap();
            assert!(
                MicKey::Shift
                    .save(&config, &Preferences::default())
                    .is_err()
            );
            assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
        }
    }

    #[test]
    fn a_stale_settings_form_cannot_reenable_the_shortcut_but_a_reload_can() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("kotodama.toml");
        let original = Preferences::default();
        MicKey::Off.save(&config, &original).unwrap();
        let current = AppSettings::load(&config).unwrap().preferences().clone();
        let from_editor = || UiPreferences::from_editor(&config, &current, original.clone());
        assert_eq!(from_editor().mic_hotkey, "");
        MicKey::Standard.save(&config, &current).unwrap();
        assert_eq!(from_editor().mic_hotkey, "mod+d");
    }

    #[cfg(unix)]
    #[test]
    fn mic_shortcut_writes_through_a_link_preserving_permissions_and_comments() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("kotodama.toml");
        let path = dir.path().join("app.toml");
        let target = dir.path().join("prefs.toml");
        std::fs::write(&target, "mic_hotkey = 'mod+d' # preferred").unwrap();
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o640)).unwrap();
        symlink("prefs.toml", &path).unwrap();
        MicKey::Shift
            .save(&config, &Preferences::default())
            .unwrap();
        assert!(path.is_symlink());
        assert_eq!(
            target.metadata().unwrap().permissions().mode() & 0o777,
            0o640
        );
        assert_eq!(
            std::fs::read_to_string(&target).unwrap(),
            "mic_hotkey = \"mod+shift+d\" # preferred"
        );
    }

    #[test]
    fn examples_match_the_model_and_offer_help_without_a_visible_overlay() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("kotodama.toml");
        let example = |model, screen, overlay| {
            let config = format!(
                "[gateway]\nmodel='{model}'\n[client]\nscreen='{screen}'\noverlay='{overlay}'\n"
            );
            std::fs::write(&path, config).unwrap();
            Safety::load(&path).unwrap().example
        };
        assert_eq!(
            example("local", "native", "auto"),
            Some("圈出保存按钮，或输入“怎么开始”")
        );
        assert_eq!(
            example("mock", "native", "on"),
            Some("试试“帮我圈出屏幕右上角”")
        );
        for model in ["mock", "local"] {
            assert_eq!(example(model, "synthetic", "auto"), Some("试试“怎么开始”"));
            assert_eq!(example(model, "native", "off"), Some("试试“怎么开始”"));
        }
        assert_eq!(example("direct", "native", "auto"), None);
        assert_eq!(example("wss://example.test", "native", "on"), None);
    }

    #[test]
    fn budget_pause_satisfies_only_the_pending_pause_button() {
        let pause = Pending {
            editor: None,
            text: QuickCommand::PauseTask.text().into(),
            sent: 2,
            retry: 0,
        };
        let missed = |p: &Pending| p.delivery(2, 0, Status::Paused, "未发送的中文草稿", 2);
        assert_eq!(missed(&pause), Delivery::AlreadyPaused);
        assert_eq!(
            pause.delivery(2, 1, Status::Paused, "", 2),
            Delivery::Interrupted
        );
        assert_eq!(
            pause.delivery(2, 0, Status::Failed, "", 2),
            Delivery::Interrupted
        );
        for text in [QuickCommand::RetryTask.text(), "/teach", "暂停，然后只读"] {
            assert_eq!(
                missed(&Pending {
                    text: text.into(),
                    ..pause.clone()
                }),
                Delivery::Interrupted
            );
        }
        let typed = Pending {
            editor: Some(Editor::Quick),
            ..pause
        };
        assert_eq!(missed(&typed), Delivery::Interrupted);
        assert_eq!(
            typed.delivery(3, 0, Status::Paused, "暂停", 3),
            Delivery::Clear
        );
    }

    #[test]
    fn a_visible_send_button_cannot_silently_drop_a_correction_at_a_pause() {
        let active = Controls::new(Status::Working, 0);
        let paused = Controls::new(Status::Paused, 0);
        assert!(send_overtaken_by_pause(active, paused, "只读，不要保存"));
        assert!(!send_overtaken_by_pause(paused, paused, "保留草稿"));
        assert!(!send_overtaken_by_pause(active, paused, "  "));
        assert!(!send_overtaken_by_pause(active, active, "继续执行"));
    }

    #[test]
    fn clear_only_the_draft_that_reached_the_client() {
        let pending = Pending {
            editor: Some(Editor::Quick),
            text: "好".into(),
            sent: 2,
            retry: 0,
        };
        use Status::{Failed, Idle, Starting};
        assert_eq!(pending.delivery(2, 0, Starting, "好", 0), Delivery::Waiting);
        assert_eq!(pending.delivery(2, 1, Idle, "好", 0), Delivery::Interrupted);
        assert_eq!(
            pending.delivery(2, 0, Failed, "好", 0),
            Delivery::Interrupted
        );
        for sent in [2, 3] {
            assert_eq!(
                pending.delivery(sent, 0, Status::Paused, "好", 0),
                Delivery::Interrupted
            );
        }
        assert_eq!(
            pending.delivery(3, 0, Status::Paused, "好", 3),
            Delivery::Clear
        );
        assert_eq!(
            pending.delivery(3, 0, Status::Paused, "好的", 3),
            Delivery::Edited
        );
        assert_eq!(pending.delivery(3, 0, Idle, "好", 0), Delivery::Clear);
        assert_eq!(pending.delivery(3, 0, Idle, "好的", 0), Delivery::Edited);
        let pending = Pending {
            retry: 1,
            ..pending
        };
        assert_eq!(pending.delivery(2, 1, Idle, "好", 0), Delivery::Waiting);
        assert_eq!(
            pending.delivery(2, 1, Starting, "好", 0),
            Delivery::Interrupted
        );
    }
}
