//! The commands behind the menu and both windows.

use std::env;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use kotodama_app_core::settings::{self, AppSettings, Overlay, Preferences, Screen, Settings};
use kotodama_app_core::{
    Command, Mode, Programs, Session, State, Status, WorkspaceFolder, WorkspaceGrant,
};
use kotodama_proto::ModelSpeed;
use nsh_core::desktop::Shortcut;
use nsh_core::element::desktop::{WindowRef, quit};
use nsh_core::prelude::*;

use crate::permissions;
use crate::screens::Screens;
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

    pub(crate) fn conflicts(self, hotkey: &str) -> bool {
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
        if cfg!(target_os = "macos")
            && (self.conflicts(&current.voice_hotkey)
                || self.conflicts(&app.preferences().voice_hotkey))
        {
            return Err(settings::Error::Settings(
                "这个组合已用于全局语音，请选择其他组合",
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
        self.saved.with(|p| {
            key.conflicts(&p.hotkey) || cfg!(target_os = "macos") && key.conflicts(&p.voice_hotkey)
        })
    }

    pub fn active_mic_key(self) -> MicKey {
        // On manual file conflicts keep the existing typing > window
        // shortcut precedence. Global voice registration yields to both.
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
pub enum Caption {
    Original,
    Paper,
    Navy,
    Amber,
}

#[derive(Clone, Copy, PartialEq)]
pub enum QuickCommand {
    Teaching(bool),
    Speed(ModelSpeed),
    Clear,
    Caption(Caption),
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
            Self::Caption(Caption::Original) => "/caption reset",
            Self::Caption(Caption::Paper) => "/caption #1D1C1A #FAF9F7",
            Self::Caption(Caption::Navy) => "/caption #FFFFFF #142B48",
            Self::Caption(Caption::Amber) => "/caption #FFDD99 #1E2027",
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

pub fn is_flash(name: &str) -> bool {
    name.rsplit('/')
        .next()
        .is_some_and(|name| name.eq_ignore_ascii_case("glm-5.3-flash"))
}

pub const EARLY_SCROLL_NOTICE: &str = "仅限 Mac 直连 GLM-5.3-Flash，无需同时打开预取。听到“向下滚动一屏”等完整浏览指令时，可能在整句话说完前执行一次滚动。已执行的滚动无法撤销。仅开启提前滚动时，不会提前点击或输入。";
pub const EARLY_NAVIGATION_NOTICE: &str = "使用本机听写时，可能在你说完前打开白名单中的常用应用、切换标签页或点击唯一匹配的安全按钮。不会提前输入、发送或提交。真实操作仍需确认。";
pub const VISUAL_RECALL_NOTICE: &str = "仅当你明确询问刚才的画面时，才可将短时保留的关键帧发送给模型。画面可能包含已关闭窗口中的私人信息，本机服务也可能转发到云端。";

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
    pub workspace: Option<WorkspaceFolder>,
    /// Display name only. Never put service URLs or credentials in the toolbar.
    pub model: String,
    pub live: bool,
    pub direct: bool,
    pub screen: bool,
    pub monitor: Option<usize>,
    pub target: Option<crate::screens::Target>,
    pub mic: bool,
    pub audio_file: bool,
    pub keyboard_preset: bool,
    pub voice: VoiceRoute,
    pub speech_prefetch: bool,
    pub early_scroll: bool,
    pub early_navigation: bool,
    pub visual_recall: bool,
    pub barge_in: bool,
    pub kill_switch: bool,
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
        let gateway = file.gateway();
        let voice = VoiceRoute::for_model(
            &gateway.model,
            &gateway.speech_language,
            env::var("KOTODAMA_TRANSCRIPTION_MODEL").is_ok_and(|v| !v.is_empty()),
            cfg!(target_os = "macos"),
        );
        let flash =
            cfg!(target_os = "macos") && gateway.model == "direct" && is_flash(&gateway.api_model);
        let no_instructions = file
            .client()
            .instructions
            .as_deref()
            .is_none_or(|s| s.trim().is_empty());
        let checked = flash && no_instructions && !gateway.unsafe_allow_all;
        let flash_dictation = flash && voice == VoiceRoute::DirectLocal && no_instructions;
        let early = checked && flash_dictation && gateway.barge_in;
        Self {
            workspace: None,
            model: match gateway.model.as_str() {
                "mock" => "模拟模型",
                "local" => "本机识字",
                "direct"
                    if is_flash(&gateway.api_model) && gateway.api_base == editor::MAGPIE_BASE =>
                {
                    "Magpie 5.3 Flash"
                }
                "direct" if is_flash(&gateway.api_model) => "GLM-5.3-Flash",
                "direct" => "直连 API",
                _ => "WebSocket",
            }
            .into(),
            live: file.client().live,
            direct: file.gateway().model == "direct",
            mic: file.client().mic && file.client().audio_file.is_none(),
            audio_file: file.client().audio_file.is_some(),
            keyboard_preset: cfg!(target_os = "macos")
                && screen
                && !file.client().live
                && !gateway.unsafe_allow_all
                && gateway.model == "direct"
                && gateway.api_base == editor::MAGPIE_BASE
                && gateway.api_model == editor::MAGPIE_MODEL
                && gateway.speech_language == "off"
                && !file.client().mic
                && file.client().audio_file.is_none()
                && !file.client().speaker,
            voice,
            speech_prefetch: flash_dictation && gateway.speech_prefetch,
            early_scroll: early && gateway.early_scroll,
            early_navigation: early && gateway.early_navigation,
            visual_recall: checked && gateway.visual_recall,
            barge_in: gateway.barge_in,
            kill_switch: screen && file.client().kill_switch,
            audio_endpoint: (file.client().mic || file.client().audio_file.is_some())
                .then(|| file.model_endpoint())
                .filter(|uri| !matches!(*uri, "local" | "mock"))
                .map(destination),
            screen,
            monitor: file.client().monitor,
            target: None,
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

    pub fn source(&self) -> String {
        if !self.screen {
            "测试画面".into()
        } else if let Some(monitor) = self.monitor {
            format!("显示器 {}", monitor.saturating_add(1))
        } else {
            "主屏幕".into()
        }
    }

    pub fn early_scroll_notice(&self) -> Option<&'static str> {
        (self.live && self.early_scroll && (self.mic || self.audio_file))
            .then_some(EARLY_SCROLL_NOTICE)
    }

    pub fn control_notice(&self) -> &'static str {
        if self.kill_switch {
            "模型能用鼠标、键盘和终端控制电脑。紧急时点「停手」或按 Esc，刚打过字时连按两次。"
        } else {
            "模型能用鼠标、键盘和终端控制电脑。当前无法用 Esc 紧急停手，请用「停手」。"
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
        let interrupt = if self.mic && self.direct && self.voice_entry() == VoiceEntry::Speak {
            if self.barge_in {
                "可以开口打断模型。"
            } else {
                "说话打断已关闭。"
            }
        } else {
            ""
        };
        Some(format!("{source}{route}{interrupt}"))
    }

    fn retry_allowed(&self, current: &Self) -> bool {
        // A replacement client starts its audio source unmuted. In
        // particular, never treat a previous mute as permission to reopen it.
        !self.mic && !self.audio_file && self == current
    }

    fn mode(&self, confirmed: bool) -> Option<Mode> {
        // The client opens configured audio at startup, before Connected.
        // Sending Listen(false) later could already have leaked samples.
        let needs_review =
            self.live || self.screen || self.remote.is_some() || self.mic || self.audio_file;
        if self.live && !self.screen || needs_review && !confirmed {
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

// This grant lives only as long as the app. Compare the actual parsed settings
// too: even two models behind the same displayed origin need separate consent.
#[derive(Clone)]
struct Launch {
    file: Arc<Settings>,
    safety: Safety,
}

impl PartialEq for Launch {
    fn eq(&self, other: &Self) -> bool {
        self.safety == other.safety && self.same_settings(&other.file)
    }
}

impl Launch {
    fn same_settings(&self, file: &Settings) -> bool {
        self.file.client() == file.client() && self.file.gateway() == file.gateway()
    }

    fn load(path: &Path) -> Result<Self, settings::Error> {
        let file = Arc::new(Settings::load(path)?);
        let mut safety = Safety::from_file(&file);
        // An unplug, reorder or change to the primary display invalidates
        // consent, including between displaying and accepting a prompt.
        if cfg!(target_os = "macos") && safety.screen {
            safety.target = Screens::current().target(safety.monitor);
        }
        Ok(Self { file, safety })
    }

    fn can_remember(&self, request: Start) -> bool {
        let s = &self.safety;
        let g = self.file.gateway();
        let c = self.file.client();
        cfg!(target_os = "macos")
            && s.direct
            && g.api_base == editor::MAGPIE_BASE
            && g.api_model == editor::MAGPIE_MODEL
            && !s.live
            && !s.allow_all
            && !s.audio_file
            && s.screen
            && s.target.is_some()
            && c.overlay == Overlay::Auto
            && g.record.is_none()
            && g.policy_file.is_none()
            && g.policy.is_none()
            && !g.speech_prefetch
            && !g.early_scroll
            && !g.early_navigation
            && !g.visual_recall
            && match request {
                Start::Speak(_) => {
                    s.mic
                        && s.voice == VoiceRoute::DirectLocal
                        && g.speech_language == "zh-CN"
                        && c.speaker
                        && g.barge_in
                }
                Start::Session(_) | Start::Send(_) => s.keyboard_preset,
            }
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Approval {
    Ask,
    FromSettings,
    Once,
    UntilQuit,
    // A plain keyboard hotkey is allowed to just open the editor. It must
    // never open a new prompt, start audio or submit an existing draft.
    KeyboardShortcut,
}

#[derive(Clone, PartialEq)]
struct Pending {
    /// Toolbar commands share the pipe but never own an editor's draft.
    editor: Option<Editor>,
    text: String,
    sent: u64,
    retry: usize,
}

/// A review may not be replayed against a different connection, request or
/// next set of launch settings. Keep the ticket local to the initiating view.
#[derive(Clone, PartialEq)]
pub(crate) struct RestartReview {
    session_id: Option<String>,
    retry: usize,
    sent: u64,
    request: Start,
    next: Safety,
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

// A text receipt acknowledges delivery, not that the planner retained
// the task. Keep the gap before its answer protected, including dictation.
fn awaiting_pause_result(s: &State) -> bool {
    s.turn == kotodama_app_core::Turn::Waiting
        && s.conversation.back().is_some_and(|line| {
            line.is_final
                && line.speaker == kotodama_app_core::Speaker::User
                && kotodama_proto::pause_request(&line.text)
        })
}

// A global key carries no decision about a charge or a pending operation.
// A paired client can mute a paused task without sending Stop. Never assume
// this of a legacy client, or use this shortcut to resume listening.
fn voice_toggle(c: Controls, s: &State, safety: &Safety, pausing: bool) -> Option<bool> {
    if !c.connected
        || c.paused
        || s.continuing
        || s.budget_paused()
        || !s.confirmations.is_empty()
        || !s.tools.is_empty()
        || !s.mic_available
        || !safety.mic
        || safety.audio_file
    {
        return None;
    }
    if pausing || task_held(s, safety) {
        return (s.mic_on && supports_route_mute(s)).then_some(false);
    }
    if s.mic_on {
        Some(false)
    } else {
        (safety.voice_entry() == VoiceEntry::Speak).then_some(true)
    }
}

fn task_held(s: &State, safety: &Safety) -> bool {
    safety.direct
        && (awaiting_pause_result(s)
            || s.error
                .as_deref()
                .and_then(kotodama_proto::direct_pause_summary)
                .is_some())
}

fn supports_route_mute(s: &State) -> bool {
    s.client_version.as_deref() == Some(env!("CARGO_PKG_VERSION"))
        && s.gateway_version.as_deref() == Some(env!("CARGO_PKG_VERSION"))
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
    permission_check: fn(&Safety) -> Result<(), &'static str>,
    launch_session: fn(&Session, Mode, Option<WorkspaceGrant>),
    pub workspace: Signal<Option<WorkspaceFolder>>,
    pub config: Stored<PathBuf>,
    pub settings: Form,
    pub restart_needed: Signal<bool>,
    restarting: Stored<Option<Start>>,
    relaunch: Stored<bool>,
    pub prefs: UiPreferences,
    pub safety: Signal<Safety>,
    pub screens: Memo<Screens>,
    pub running_safety: Stored<Safety>,
    pub state: Signal<Arc<State>>,
    pub handoff: Signal<Option<crate::words::Handoff>>,
    pub controls: Memo<Controls>,
    pub error: Signal<Option<String>>,
    pub blocked: Signal<bool>,
    pub record_page: Signal<crate::words::Page>,
    pub record_visit: Signal<u64>,
    pub find_composing: Signal<bool>,
    pub cleared: Signal<Option<u64>>,
    pub shortcut_failed: Signal<bool>,
    /// Screenshots and remote desktops show the windows.
    pub visible: Signal<bool>,
    pub confirm: Signal<Option<Start>>,
    review: Stored<Option<Launch>>,
    standby: Signal<Option<Launch>>,
    voice_requested: Signal<bool>,
    main: Signal<String>,
    quick: Signal<String>,
    pub main_composing: Signal<bool>,
    pub quick_composing: Signal<bool>,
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
            permission_check: permissions::check,
            launch_session: Session::start_with_workspace,
            workspace: signal(None),
            config,
            settings: Form::new(),
            restart_needed: signal(false),
            restarting: stored(None),
            relaunch: stored(false),
            visible: signal(prefs.get().show_in_capture),
            prefs,
            safety: signal(safety),
            screens: computed(Screens::current),
            running_safety: stored(Safety::default()),
            state,
            handoff: signal(None),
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
            record_page: signal(crate::words::Page::Talk),
            record_visit: signal(0),
            find_composing: signal(false),
            cleared: signal(None),
            confirm: signal(None),
            review: stored(None),
            standby: signal(None),
            voice_requested: signal(false),
            main: signal(String::new()),
            quick: signal(String::new()),
            main_composing: signal(false),
            quick_composing: signal(false),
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
        let mut ui = Self::from_session(config, session);
        // A headless component must never query the real macOS privacy database.
        ui.permission_check = |_| Ok(());
        // Stop at the launch boundary, before resolving credentials or
        // opening any child, device, model or capture stream.
        ui.launch_session = |_, _, _| {};
        cleanup(move || drop(dir));
        ui
    }

    pub fn draft(self, editor: Editor) -> Signal<String> {
        match editor {
            Editor::Main => self.main,
            Editor::Quick => self.quick,
        }
    }

    pub fn quick_display(self) -> Option<nsh_core::desktop::Display> {
        let safety = if self.controls.get().running {
            self.running_safety.get()
        } else {
            let mut next = self.safety.get();
            if self.confirm.get().is_none() {
                next.target = None;
            }
            next
        };
        self.screens.with(|screens| screens.popup(&safety))
    }

    pub fn activity(self) -> &'static str {
        let s = self.state.get();
        if matches!(s.status(), Status::Idle | Status::Working)
            && matches!(
                s.turn,
                kotodama_app_core::Turn::Waiting | kotodama_app_core::Turn::Replying
            )
        {
            if self.pausing() {
                return "正在暂停";
            }
            match self.handoff.get() {
                Some(crate::words::Handoff::Yielded) => return "临时接管",
                Some(crate::words::Handoff::Partial) => return "请核对操作",
                None => {}
            }
        }
        crate::words::activity(&s)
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

    /// Settings changes apply to the next connection. Keep the current
    /// display and model visible until that connection is actually closed.
    pub fn active_setup(self) -> Safety {
        if self.controls.get().running {
            self.running_safety.get()
        } else {
            self.safety.get()
        }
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
        if s.session_id != old.session_id {
            self.cleared.set(None);
            if s.session_id.is_some() && s.retry == 0 {
                self.visit(crate::words::Page::Talk);
            }
        }
        self.handoff
            .set(crate::words::current_handoff(&old, &s, self.handoff.get()));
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
                || !Launch::load(&self.config.get())
                    .is_ok_and(|new| running.retry_allowed(&new.safety))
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
            if p.text.trim() == QuickCommand::Clear.text()
                && s.confirmed_sent > p.sent
                && !stopped
                && s.retry == p.retry
            {
                let receipt = s.confirmed_sent;
                self.cleared.set(Some(receipt));
                set_timeout(std::time::Duration::from_millis(1300), move || {
                    if self.cleared.get() == Some(receipt) {
                        self.cleared.set(None);
                    }
                });
            }
            self.pending.set(None);
        }
        if stopped {
            if s.status() == Status::Failed {
                self.forget_standby();
            }
            self.ending.set(false);
            self.restart_needed.set(false);
            if self.relaunch.get() {
                nsh_core::element::desktop::restart();
            } else if self.quitting.get() {
                quit();
            } else if let Some(request) = self.restarting.replace(None) {
                // Re-read the file and take the normal confirmation path.
                self.start(request, false);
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
            && !self.pausing()
    }

    pub fn pausing(self) -> bool {
        let waiting = self.state.with(|s| awaiting_pause_result(s));
        self.running_safety.get().direct
            && (waiting
                || self.pending.with(|p| {
                    p.as_ref()
                        .is_some_and(|p| kotodama_proto::pause_request(&p.text))
                }))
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
            (self.permission_check)(&safety)
        };
        if let Err(message) = check {
            self.forget_standby();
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

    pub fn composing(self) -> bool {
        self.main_composing.get()
            || self.quick_composing.get()
            || self.settings.composing.get()
            || self.find_composing.get()
    }

    pub fn visit(self, page: crate::words::Page) {
        self.record_page.set(page);
        self.record_visit.update(|n| *n = n.wrapping_add(1));
    }

    pub fn voice_shortcut(self) {
        if self.ending.get() || self.quitting.get() || self.composing() {
            return;
        }
        // Never treat a second press as confirmation or move a pending
        // draft/confirmation to the other window.
        if let Some(request) = self.confirm.get() {
            return match request.editor() {
                Editor::Main => crate::show_main(self),
                Editor::Quick => crate::quick(self),
            };
        }
        let c = self.controls.get();
        if !c.running {
            // Read the file afresh, route missing setup, preflight permissions
            // and require the same explicit consent as the microphone button.
            self.start(Start::Speak(Editor::Quick), false);
            return;
        }
        let shown = self.state.get();
        let safety = self.running_safety.get();
        if safety.keyboard_preset {
            self.voice_requested.set(true);
        }
        let intent = voice_toggle(c, &shown, &safety, self.pausing());
        crate::quick(self);
        if let Some(on) = intent
            && let Some(current) = self.connected()
            && voice_toggle(
                Controls::new(current.status(), current.retry),
                &current,
                &safety,
                self.pausing(),
            ) == Some(on)
        {
            self.set_mic(on);
        }
    }

    pub fn can_retry_start(self) -> bool {
        !self.controls.get().running
            && !self.ending.get()
            && !self.quitting.get()
            && self.confirm.get().is_none()
            && self.pending.with(Option::is_none)
            && !self.composing()
            && (self.blocked.get() || self.state.get().status() == Status::Failed)
    }

    pub fn retry_start(self) {
        self.retry_from(Editor::Quick);
    }

    pub fn retry_from(self, editor: Editor) {
        if self.can_retry_start() {
            // Don't replay text, reopen a microphone on an old voice grant,
            // or reuse live consent. Start a fresh, empty session.
            self.forget_standby();
            if editor == Editor::Quick {
                crate::quick(self);
            }
            self.start(Start::Session(editor), false);
        }
    }

    pub fn standby_enabled(self) -> bool {
        self.standby.with(Option::is_some)
    }

    pub fn check_standby_display(self) {
        if self.standby.with(|grant| {
            grant.as_ref().is_some_and(|grant| {
                !self
                    .screens
                    .with(|screens| screens.session_matches(&grant.safety, false))
            })
        }) {
            self.forget_standby();
        }
    }

    pub fn forget_standby(self) {
        self.standby.set(None);
    }

    pub fn sync_settings(self, file: &Settings) {
        if self
            .standby
            .with(|r| r.as_ref().is_some_and(|r| !r.same_settings(file)))
        {
            self.forget_standby();
        }
        // Opening another entry point isn't a configuration change. Keep
        // both the current prompt and its resolved display if still valid.
        if self.confirm.get().is_some()
            && self
                .review
                .with(|r| r.as_ref().is_some_and(|r| r.same_settings(file)))
        {
            return;
        }
        self.confirm.set(None);
        self.settings.review_here.set(false);
        self.review.replace(None);
        self.safety.set(Safety::from_file(file));
    }

    pub fn can_remember(self, request: Start) -> bool {
        self.confirm.get() == Some(request)
            && self.settings.standby_ready()
            && self.review.with(|review| {
                review
                    .as_ref()
                    .is_some_and(|r| r.safety == self.safety.get() && r.can_remember(request))
            })
    }

    pub fn remember_start(self, request: Start) {
        if self.can_remember(request) && !self.composing() {
            self.begin(request, Approval::UntilQuit);
        }
    }

    pub fn keyboard_standby(self) {
        let request = Start::Session(Editor::Quick);
        if !self.controls.get().running
            && !self.composing()
            && self.settings.standby_ready()
            && self
                .standby
                .with(|old| old.as_ref().is_some_and(|r| r.can_remember(request)))
        {
            self.begin(request, Approval::KeyboardShortcut);
        }
    }

    pub fn start(self, request: Start, confirmed: bool) {
        self.begin(
            request,
            if confirmed {
                Approval::Once
            } else {
                Approval::Ask
            },
        );
    }

    pub fn start_from_settings(self, request: Start) {
        self.begin(request, Approval::FromSettings);
    }

    fn begin(self, request: Start, approval: Approval) {
        let confirmed = matches!(approval, Approval::Once | Approval::UntilQuit);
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
            self.settings.review_here.set(false);
            let mut launch = match Launch::load(&self.config.get()) {
                Ok(launch) => launch,
                Err(e) => {
                    self.forget_standby();
                    self.confirm.set(None);
                    self.error.set(Some(format!("配置有误 · {e}")));
                    if approval != Approval::KeyboardShortcut {
                        editor::show(self, Page::Advanced);
                    }
                    return;
                }
            };
            launch.safety.workspace = self.workspace.get();
            let safety = &launch.safety;
            if safety.workspace.is_some()
                && (!safety.live
                    || !safety.direct
                    || safety.allow_all
                    || launch.file.gateway().teaching)
            {
                self.confirm.set(None);
                self.error.set(Some("工作区需要直连模型、真实操作和安全检查。请关闭教学模式，或在「高级」中移除工作区。".into()));
                editor::show(self, Page::Advanced);
                return;
            }
            let approved = confirmed
                && *safety == self.safety.get()
                && self.review.with(|r| r.as_ref() == Some(&launch));
            let unchanged = self.standby.with(|r| r.as_ref() == Some(&launch));
            if !unchanged {
                self.forget_standby();
            }
            let remembered = !confirmed
                && unchanged
                && launch.can_remember(request)
                && self.settings.standby_ready();
            self.safety.set(safety.clone());
            if safety.live && !safety.screen {
                self.forget_standby();
                self.review.replace(None);
                self.confirm.set(None);
                self.error.set(Some(
                    "测试画面不能用于真实操作。请改用真实屏幕，或切回演练。".into(),
                ));
                editor::show(self, Page::Devices);
                return;
            }
            if approval == Approval::KeyboardShortcut && !remembered {
                self.error.set(Some(
                    "设置或显示器已变化，已取消一键待命。请重新确认。".into(),
                ));
                return;
            }
            if matches!(request, Start::Speak(_))
                && let Some(page) = safety.voice_entry().page()
            {
                self.confirm.set(None);
                if self.can_switch_to_voice() {
                    self.switch_to_voice();
                } else {
                    editor::show(self, page);
                }
                return;
            }
            if cfg!(target_os = "macos") && safety.screen && safety.target.is_none() {
                self.confirm.set(None);
                self.error
                    .set(Some("所选显示器不可用，请重新选择屏幕。".into()));
                editor::show(self, Page::Devices);
                return;
            }
            if let Err(message) = (self.permission_check)(safety) {
                self.forget_standby();
                self.confirm.set(None);
                self.error.set(Some(message.into()));
                self.blocked.set(true);
                editor::show(self, Page::Permissions);
                return;
            }
            let Some(mode) = safety
                .mode(approved || remembered)
                .filter(|_| !confirmed || approved)
            else {
                if confirmed {
                    self.error
                        .set(Some("配置或显示器已变化，请重新核对后确认。".into()));
                }
                // The setup window can finish a safe preset in place. All
                // other configurations use the full editor review, including
                // live mode, non-preset endpoints and changes during review.
                let here = approval == Approval::FromSettings
                    && self.popup.get().is_none()
                    && launch.can_remember(request);
                self.review.replace(Some(launch));
                self.confirm.set(Some(request));
                if here {
                    self.settings.review_here.set(true);
                    return;
                }
                self.show_start(request);
                return;
            };
            if !self.show_start(request) {
                return;
            }
            if approved && approval == Approval::UntilQuit && launch.can_remember(request) {
                self.standby.set(Some(launch.clone()));
            }
            self.review.replace(None);
            self.running_safety.replace(launch.safety);
            self.voice_requested.set(false);
            self.starting.set(Some(mode));
            let workspace = self.workspace.get().map(|folder| WorkspaceGrant {
                folder,
                reviewed: launch.file,
            });
            self.workspace.set(None);
            (self.launch_session)(&session, mode, workspace);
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

    fn show_start(self, request: Start) -> bool {
        if request.editor() == Editor::Main {
            return true;
        }
        if !matches!(request, Start::Send(_)) || self.popup.get().is_none() || self.uninvited.get()
        {
            crate::quick(self);
        }
        if self.popup.get().is_some() {
            return true;
        }
        // If the platform could not open a panel, never silently start a
        // remembered capture. Leave both drafts in their original editors.
        self.forget_standby();
        self.confirm.set(None);
        self.error
            .set(Some("无法打开快捷框，请从对话记录重新开始。".into()));
        crate::show_main(self);
        false
    }

    pub fn end(self) {
        if !self.ending.get() {
            self.ending.set(true);
            self.session.get().stop();
        }
    }

    fn restart_request(self) -> Start {
        if self.voice_requested.get()
            && self.running_safety.get().keyboard_preset
            && self.safety.get().voice_entry() == VoiceEntry::Speak
        {
            Start::Speak(Editor::Quick)
        } else {
            Start::Session(Editor::Quick)
        }
    }

    pub fn restart_title(self) -> &'static str {
        if matches!(self.restart_request(), Start::Speak(_)) {
            "重启并确认语音"
        } else {
            "重启会话"
        }
    }

    pub fn can_restart(self) -> bool {
        self.controls.get().connected
            && !self.ending.get()
            && !self.composing()
            && self.restart_needed.get()
            && self.confirm.get().is_none()
            && self.pending.with(Option::is_none)
    }

    pub fn restart(self, approved: Option<RestartReview>) -> Option<RestartReview> {
        if !self.can_restart() {
            return None;
        }
        let shown = self.state.get();
        let current = self.session.get().snapshot();
        // The worker can move ahead of the visible controls between clicks.
        if current.session_id.is_some()
            && (current.session_id != shown.session_id
                || current.retry != shown.retry
                || current.sent != shown.sent)
        {
            return None;
        }
        let ticket = RestartReview {
            session_id: shown.session_id.clone(),
            retry: shown.retry,
            sent: shown.sent,
            request: self.restart_request(),
            next: self.safety.get(),
        };
        let has_work = |s: &State| {
            s.budget_paused()
                || s.speaking
                || s.can_retry_task()
                || !s.confirmations.is_empty()
                || !s.tools.is_empty()
                || !s.conversation.is_empty()
                || !s.actions.is_empty()
                || matches!(
                    s.turn,
                    kotodama_app_core::Turn::Waiting | kotodama_app_core::Turn::Replying
                )
        };
        if approved.as_ref() != Some(&ticket)
            && (approved.is_some()
                || has_work(&shown)
                || has_work(&current)
                || self.handoff.get().is_some())
        {
            return Some(ticket);
        }
        self.forget_standby();
        self.restarting.replace(Some(ticket.request));
        self.end();
        None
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
                || (!self.running_safety.get().keyboard_preset || self.voice_requested.get())
                    && (!self.has_mic()
                        || self.running_safety.get().voice_entry() != VoiceEntry::Speak))
    }

    /// Keyboard-only rehearsal stays quiet until the user chooses a voice
    /// preset, reviews it in settings and confirms a new session.
    pub fn can_switch_to_voice(self) -> bool {
        let c = self.controls.get();
        (!c.running || c.connected && !c.paused)
            && !self.ending.get()
            && self.active_setup().keyboard_preset
            && !self.restart_needed.get()
            && self.confirm.get().is_none()
    }

    pub fn switch_to_voice(self) {
        if self.can_switch_to_voice() && !self.composing() {
            self.voice_requested.set(self.controls.get().connected);
            editor::preview_preset(self, true);
        }
    }

    /// Apply the choice the control displayed. A stale mute click must
    /// never unmute a microphone just switched off from another window.
    pub fn set_mic(self, on: bool) {
        let Some(s) = self.connected() else { return };
        if !self.has_mic() || !s.mic_available {
            return;
        }
        if on {
            if s.mic_on || s.budget_paused() || s.continuing || !self.permitted(&s) {
                return;
            }
        } else if s.budget_paused() || self.pausing() || task_held(&s, &self.running_safety.get()) {
            // A budget pause already turned capture off. An explicit mute
            // also withdraws a pending mic resume without spending a budget.
            if !supports_route_mute(&s) {
                return;
            }
        } else if !s.mic_on && s.mic_resume_ready().is_none() {
            return;
        }
        self.session.get().send(Command::Listen { on });
    }

    /// Playback is local to this connection. It never resumes or stops a turn.
    pub fn speaker(self, on: bool) {
        if let Some(s) = self.connected()
            && s.speaker_available
            && s.speaker_on != on
        {
            self.session.get().send(Command::Speaker { on });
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
        assert_eq!(safety.mode(true), None);
        safety.screen = true;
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
            (QuickCommand::Caption(Caption::Original), "/caption reset"),
            (
                QuickCommand::Caption(Caption::Paper),
                "/caption #1D1C1A #FAF9F7",
            ),
            (
                QuickCommand::Caption(Caption::Navy),
                "/caption #FFFFFF #142B48",
            ),
            (
                QuickCommand::Caption(Caption::Amber),
                "/caption #FFDD99 #1E2027",
            ),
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

#[cfg(test)]
mod voice_tests {
    use super::*;
    use kotodama_app_core::{Confirmation, Line, Speaker, Turn, Usage};
    #[cfg(target_os = "macos")]
    use nsh_core::element::{Environment, Root};
    #[cfg(target_os = "macos")]
    use nsh_core::{ApproxTextEngine, Core, MountItem, platform::Os};

    #[test]
    fn shortcut_can_only_mute_a_held_task_with_paired_helpers() {
        let mut s = State::default();
        s.session_id = Some("paused".into());
        s.mic_available = true;
        s.mic_on = true;
        s.turn = Turn::Failed;
        s.error = Some(kotodama_proto::DIRECT_TASK_PAUSED.into());
        let safety = Safety {
            direct: true,
            mic: true,
            voice: VoiceRoute::DirectLocal,
            ..Default::default()
        };
        let c = Controls::new(Status::Idle, 0);
        assert_eq!(voice_toggle(c, &s, &safety, false), None);
        s.client_version = Some(env!("CARGO_PKG_VERSION").into());
        assert_eq!(voice_toggle(c, &s, &safety, false), None);
        s.gateway_version = s.client_version.clone();
        assert_eq!(voice_toggle(c, &s, &safety, false), Some(false));
        assert_eq!(voice_toggle(c, &s, &safety, true), Some(false));
        s.mic_on = false;
        assert_eq!(voice_toggle(c, &s, &safety, false), None);
        s.mic_on = true;
        s.usage = Some(Usage {
            paused: true,
            ..Default::default()
        });
        assert_eq!(voice_toggle(c, &s, &safety, false), None);
    }

    #[test]
    fn global_voice_protects_a_pause_through_delivery_and_hidden_retry_controls() {
        let mut s = State::default();
        s.turn = Turn::Waiting;
        s.mic_available = true;
        s.mic_on = true;
        let mut safety = Safety {
            direct: true,
            mic: true,
            voice: VoiceRoute::DirectLocal,
            ..Default::default()
        };
        let c = Controls::new(Status::Working, 0);
        s.conversation.push_back(Line {
            speaker: Speaker::User,
            text: "暂停".into(),
            is_final: false,
        });
        assert_eq!(voice_toggle(c, &s, &safety, false), Some(false));
        s.conversation.back_mut().unwrap().is_final = true;
        assert_eq!(voice_toggle(c, &s, &safety, false), None);
        safety.direct = false;
        assert_eq!(voice_toggle(c, &s, &safety, false), Some(false));
        safety.direct = true;
        s.turn = Turn::Failed;
        s.speaking = true;
        s.error = Some(kotodama_proto::DIRECT_TASK_PAUSED.into());
        assert!(!s.can_retry_task());
        assert_eq!(voice_toggle(c, &s, &safety, false), None);
        s.error = None;
        assert_eq!(voice_toggle(c, &s, &safety, false), Some(false));
    }

    #[test]
    fn connected_voice_never_resumes_a_budget_or_answers_an_approval() {
        let mut state = State::default();
        state.session_id = Some("one".into());
        state.mic_available = true;
        let mut safety = Safety {
            mic: true,
            voice: VoiceRoute::DirectLocal,
            ..Default::default()
        };
        let active = Controls::new(Status::Working, 0);
        assert_eq!(voice_toggle(active, &state, &safety, false), Some(true));
        assert_eq!(voice_toggle(active, &state, &safety, true), None);
        state.mic_on = true;
        assert_eq!(voice_toggle(active, &state, &safety, false), Some(false));
        // A mute would cancel the task before the pause receipt arrives.
        assert_eq!(voice_toggle(active, &state, &safety, true), None);
        for status in [
            Status::NotRunning,
            Status::Starting,
            Status::Failed,
            Status::Paused,
        ] {
            assert_eq!(
                voice_toggle(Controls::new(status, 1), &state, &safety, false),
                None
            );
        }
        state.usage = Some(Usage {
            paused: true,
            ..Default::default()
        });
        assert_eq!(voice_toggle(active, &state, &safety, false), None);
        state.usage = None;
        state.continuing = true;
        assert_eq!(voice_toggle(active, &state, &safety, false), None);
        state.continuing = false;
        state.confirmations.push(Confirmation {
            action_id: "q".into(),
            action: kotodama_proto::Action::Wait { duration_ms: 1 },
            question: String::new(),
            reason: String::new(),
            yes: String::new(),
            no: String::new(),
        });
        for on in [true, false] {
            state.mic_on = on;
            assert_eq!(voice_toggle(active, &state, &safety, false), None);
        }
        state.confirmations.clear();
        safety.audio_file = true;
        assert_eq!(voice_toggle(active, &state, &safety, false), None);
        safety.audio_file = false;
        safety.voice = VoiceRoute::DictationOff;
        assert_eq!(voice_toggle(active, &state, &safety, false), None);
        safety.voice = VoiceRoute::Provider;
        state.mic_available = false;
        assert_eq!(voice_toggle(active, &state, &safety, false), None);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn local_key_checks_the_saved_global_voice_key_as_well_as_the_active_one() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("kotodama.toml");
        let mut app = AppSettings::load(&path).unwrap();
        let before = app.preferences().clone();
        app.save(&[("voice_hotkey", "Shift+CommandOrControl+D".into())])
            .unwrap();
        assert!(MicKey::Shift.save(&path, &before).is_err());
        let old = app.preferences().clone();
        app.save(&[("voice_hotkey", "".into())]).unwrap();
        assert!(MicKey::Shift.save(&path, &old).is_err());
        assert_eq!(
            AppSettings::load(&path).unwrap().preferences().mic_hotkey,
            "mod+d"
        );
    }

    #[cfg(target_os = "macos")]
    #[component]
    fn Consent() -> impl IntoElement {
        let mut ui = Ui::fixture();
        let preset = "[client]\nscreen='native'\nmic=true\nlive=true\n[gateway]\nmodel='direct'\napi_model='glm/glm-5.3-flash'\nspeech_language='zh-CN'\n";
        std::fs::write(ui.config.get(), preset).unwrap();
        let request = Start::Speak(Editor::Quick);
        ui.main.set("主草稿".into());
        ui.quick.set("也不发".into());
        ui.settings.composing.set(true);
        ui.voice_shortcut();
        assert!(ui.confirm.get().is_none() && ui.popup.get().is_none());
        ui.settings.composing.set(false);
        ui.confirm.set(Some(Start::Send(Editor::Main)));
        ui.voice_shortcut();
        assert_eq!(ui.confirm.get(), Some(Start::Send(Editor::Main)));
        ui.confirm.set(None);
        ui.voice_shortcut();
        assert_eq!(ui.confirm.get(), Some(request));
        assert!(ui.safety.get().early_scroll_notice().is_none());
        std::fs::write(ui.config.get(), format!("{preset}early_scroll=true\n")).unwrap();
        ui.start(request, true);
        assert_eq!(ui.confirm.get(), Some(request));
        assert!(ui.safety.get().early_scroll_notice().is_some());
        assert!(ui.starting.get().is_none() && ui.pending.get().is_none());
        assert_eq!(ui.main.get(), "主草稿");
        assert_eq!(ui.quick.get(), "也不发");
        ui.permission_check = |_| Err("测试权限被拒绝");
        ui.start(request, true);
        assert!(ui.blocked.get() && ui.confirm.get().is_none());
        assert!(ui.starting.get().is_none() && ui.pending.get().is_none());
        text("未启动")
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn global_voice_rechecks_live_consent_and_permissions_without_a_device() {
        let mut core = Core::new(ApproxTextEngine, size(px(420.), px(560.)));
        core.set_environment(Environment {
            os: Os::MacOs,
            ..Default::default()
        });
        core.set_displays([super::standby_tests::display(1)].into());
        core.mount_root(&Root::of::<Consent>());
        let batch = core.commit().unwrap();
        assert!(
            batch
                .items
                .iter()
                .any(|item| matches!(item, MountItem::Text { text, .. } if text.text == "未启动"))
        );
    }
}

#[cfg(all(test, target_os = "macos"))]
mod standby_tests {
    use super::*;
    use nsh_core::desktop::{Display, DisplayId};
    use nsh_core::element::{Environment, Root};
    use nsh_core::{
        ApproxTextEngine, Core, EventKind, EventPayload, MountBatch, MountItem, platform::Os,
    };

    const VOICE: &str = "[client]\nscreen='native'\nmic=true\n[gateway]\nmodel='direct'\napi_base='http://127.0.0.1:3425/v1'\napi_model='glm/glm-5.3-flash'\nspeech_language='zh-CN'\nbarge_in=true\n";

    pub(super) fn display(id: u64) -> Display {
        let frame = bounds(point(px(0.), px(0.)), size(px(1440.), px(900.)));
        Display::new(DisplayId(id), frame, frame, id == 1 || id == 2)
    }

    fn core() -> Core<ApproxTextEngine> {
        let mut core = Core::new(ApproxTextEngine, size(px(380.), px(700.)));
        core.set_environment(Environment {
            os: Os::MacOs,
            ..Default::default()
        });
        core.set_displays([display(1)].into());
        core
    }

    #[component]
    fn WorkspaceStart() -> impl IntoElement {
        let mut ui = Ui::fixture();
        let folder = tempfile::tempdir().unwrap();
        let path = ui.config.get();
        let config = VOICE.replace("mic=true", "mic=false\nlive=true");
        std::fs::write(&path, &config).unwrap();
        ui.launch_session = |_, mode, grant| {
            assert_eq!(mode, Mode::Live);
            let grant = grant.unwrap();
            assert!(grant.folder.write);
            assert_eq!(grant.reviewed.gateway().model, "direct");
        };
        assert!(ui.workspace.get().is_none());
        let mut choice = WorkspaceFolder::select(folder.path()).unwrap();
        assert!(!choice.write);
        ui.workspace.set(Some(choice.clone()));
        let request = Start::Session(Editor::Main);
        ui.start(request, false);
        assert_eq!(ui.confirm.get(), Some(request));
        assert!(!ui.can_remember(request));
        choice.write = true;
        ui.workspace.set(Some(choice));
        ui.start(request, true);
        assert!(ui.starting.get().is_none());
        assert_eq!(ui.confirm.get(), Some(request));
        ui.start(request, true);
        assert!(ui.workspace.get().is_none());
        assert!(ui.running_safety.get().workspace.unwrap().write);
        assert_eq!(ui.starting.get(), Some(Mode::Live));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), config);
        text("本次授权")
    }

    #[test]
    fn a_folder_is_consumed_once_and_write_changes_require_fresh_review() {
        let mut core = core();
        core.mount_root(&Root::of::<WorkspaceStart>());
        assert!(has(&core.commit().unwrap(), "本次授权"));
    }

    #[component]
    fn GuardedStart() -> impl IntoElement {
        let mut ui = Ui::fixture();
        let path = ui.config.get();
        std::fs::write(&path, "[client]\nlive=true\nscreen='synthetic'\nmic=true\n").unwrap();
        ui.permission_check = |_| panic!("must reject before requesting any device");
        ui.launch_session = |_, _, _| panic!("blind input must never reach either helper");
        ui.main.set("保留这条消息".into());
        ui.submit(Editor::Main, false);
        assert!(ui.confirm.get().is_none() && ui.review.get().is_none());
        assert!(ui.pending.get().is_none() && ui.starting.get().is_none());
        assert!(!ui.standby_enabled() && !ui.state.get().mic_on);
        assert_eq!(ui.main.get(), "保留这条消息");
        text(ui.error.get().unwrap())
    }

    #[test]
    fn synthetic_live_is_rejected_before_permission_or_launch_and_keeps_the_draft() {
        let mut core = core();
        core.mount_root(&Root::of::<GuardedStart>());
        assert!(has(&core.commit().unwrap(), "测试画面不能用于真实操作"));
    }

    #[component]
    fn IdleKeyboard() -> impl IntoElement {
        let ui = Ui::fixture();
        let keyboard = VOICE
            .replace("mic=true", "mic=false\nspeaker=false")
            .replace("zh-CN", "off");
        for settings in [
            keyboard.replace("native", "synthetic"),
            keyboard.replace("mic=false", "mic=false\nlive=true"),
            keyboard.replace("direct", "mock"),
            keyboard.replace("off", "zh-CN"),
            format!("{keyboard}unsafe_allow_all=true\n"),
        ] {
            std::fs::write(ui.config.get(), settings).unwrap();
            ui.sync_settings(&Settings::load(&ui.config.get()).unwrap());
            assert!(!ui.can_switch_to_voice());
        }
        std::fs::write(ui.config.get(), keyboard).unwrap();
        ui.sync_settings(&Settings::load(&ui.config.get()).unwrap());
        assert!(ui.can_switch_to_voice());
        ui.confirm.set(Some(Start::Session(Editor::Quick)));
        assert!(!ui.can_switch_to_voice());
        assert!(!ui.voice_requested.get() && ui.starting.get().is_none());
        text("键盘演练")
    }

    #[test]
    fn voice_shortcut_is_available_before_starting_a_keyboard_rehearsal() {
        let mut core = core();
        core.mount_root(&Root::of::<IdleKeyboard>());
        assert!(has(&core.commit().unwrap(), "键盘演练"));
    }

    #[component]
    fn SwitchVoice() -> impl IntoElement {
        let ui = Ui::fixture();
        std::fs::write(ui.config.get(), VOICE).unwrap();
        ui.popup
            .replace(Some(nsh_core::element::desktop::current_window()));
        ui.main.set("还没发出去".into());
        ui.quick.set("另一条草稿".into());
        ui.running_safety.replace(Safety {
            keyboard_preset: true,
            ..Default::default()
        });
        ui.state.update(|state| {
            let s = std::sync::Arc::make_mut(state);
            s.session_id = Some("keyboard".into());
            s.confirmations.push(kotodama_app_core::Confirmation {
                action_id: "preview".into(),
                action: kotodama_proto::Action::Wait { duration_ms: 1 },
                reason: String::new(),
                question: String::new(),
                yes: String::new(),
                no: String::new(),
            });
        });
        assert!(ui.can_switch_to_voice());
        ui.sync_settings(&Settings::load(&ui.config.get()).unwrap());
        assert_eq!(ui.restart_request(), Start::Session(Editor::Quick));
        ui.voice_requested.set(true);
        ui.restart_needed.set(true);
        assert_eq!(ui.restart_request(), Start::Speak(Editor::Quick));
        // Simulate the old worker finishing; it has no real helpers.
        let first = ui.restart(None).expect("in-flight approval needs a review");
        assert!(!ui.ending.get());
        ui.state.update(|s| std::sync::Arc::make_mut(s).sent += 1);
        let fresh = ui
            .restart(Some(first))
            .expect("a new turn invalidates the review");
        assert!(!ui.ending.get());
        assert!(ui.restart(Some(fresh)).is_none());
        assert!(ui.ending.get() && ui.starting.get().is_none());
        ui.refresh();
        let request = Start::Speak(Editor::Quick);
        assert_eq!(ui.confirm.get(), Some(request));
        assert!(ui.can_remember(request));
        assert!(!ui.standby_enabled() && ui.starting.get().is_none());
        ui.confirm.set(None);
        assert_eq!(ui.main.get(), "还没发出去");
        assert_eq!(ui.quick.get(), "另一条草稿");
        assert!(ui.pending.get().is_none() && !ui.state.get().mic_on);
        text("确认前未开麦")
    }

    #[test]
    fn explicit_voice_switch_restarts_into_a_new_cancellable_review() {
        let mut core = core();
        core.mount_root(&Root::of::<SwitchVoice>());
        assert!(has(&core.commit().unwrap(), "确认前未开麦"));
    }

    #[test]
    fn the_active_disclosures_follow_the_gateway_gates() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.toml");
        let config = format!(
            "{VOICE}early_scroll=true\nearly_navigation=true\nvisual_recall=true\nspeech_prefetch=true\n"
        );
        let read = |c: &str| {
            std::fs::write(&path, c).unwrap();
            Safety::load(&path).unwrap()
        };
        let s = read(&config);
        assert!(s.early_scroll && s.early_navigation && s.visual_recall && s.speech_prefetch);
        let s = read(&config.replace("barge_in=true", "barge_in=false"));
        assert!(!s.early_scroll && !s.early_navigation && s.visual_recall && s.speech_prefetch);
        let s = read(&config.replace("mic=true", "mic=true\ninstructions='用中文回答'"));
        assert!(!s.early_scroll && !s.early_navigation && !s.visual_recall && !s.speech_prefetch);
    }

    fn has(batch: &MountBatch, value: &str) -> bool {
        batch
            .items
            .iter()
            .any(|item| matches!(item, MountItem::Text { text, .. } if text.text.contains(value)))
    }

    fn exercise(ui: Ui) {
        let request = Start::Speak(Editor::Quick);
        ui.main.set("主草稿".into());
        ui.quick.set("快捷草稿".into());
        ui.voice_shortcut();
        assert_eq!(ui.confirm.get(), Some(request));
        assert!(ui.can_remember(request) && !ui.standby_enabled());
        ui.sync_settings(&Settings::load(&ui.config.get()).unwrap());
        assert_eq!(ui.confirm.get(), Some(request));
        // Approving once really is once, even with the exact same preset.
        ui.start(request, true);
        assert_eq!(ui.starting.get(), Some(Mode::DryRun));
        assert!(!ui.standby_enabled());
        ui.starting.set(None);
        ui.voice_shortcut();
        assert_eq!(ui.confirm.get(), Some(request));
        ui.remember_start(request);
        assert!(ui.standby_enabled());
        assert_eq!(ui.starting.get(), Some(Mode::DryRun));
        ui.starting.set(None);
        ui.keyboard_standby();
        assert!(ui.starting.get().is_none());
        ui.start(Start::Send(Editor::Main), false);
        assert_eq!(ui.confirm.get(), Some(Start::Send(Editor::Main)));
        assert!(!ui.can_remember(Start::Send(Editor::Main)));
        ui.voice_shortcut();
        assert_eq!(ui.confirm.get(), Some(Start::Send(Editor::Main)));
        ui.confirm.set(None);
        // The explicit voice button in the other editor shares this grant.
        ui.voice_entry(Editor::Main, VoiceEntry::Speak);
        assert_eq!(ui.starting.get(), Some(Mode::DryRun));
        assert!(ui.confirm.get().is_none());
        ui.starting.set(None);
        ui.voice_shortcut();
        assert_eq!(ui.starting.get(), Some(Mode::DryRun));
        assert_eq!(ui.main.get(), "主草稿");
        assert_eq!(ui.quick.get(), "快捷草稿");
        assert!(ui.pending.get().is_none());
        assert_eq!(std::fs::read_to_string(ui.config.get()).unwrap(), VOICE);
        assert!(!ui.config.get().with_file_name("app.toml").exists());
        ui.starting.set(None);
    }

    #[component]
    fn Grant() -> impl IntoElement {
        let ui = Ui::fixture();
        std::fs::write(ui.config.get(), VOICE).unwrap();
        exercise(ui);
        let request = Start::Speak(Editor::Quick);
        view()
            .child(
                crate::views::press(move || ui.voice_shortcut())
                    .accessibility_label("再次按语音键"),
            )
            .child(text(move || {
                format!(
                    "remember={} ask={} running={}",
                    ui.standby_enabled(),
                    ui.confirm.get() == Some(request),
                    ui.controls.get().running
                )
            }))
            .child(editor::start_options(ui, request))
    }

    #[test]
    fn one_time_and_explicit_voice_grants_do_not_submit_drafts_or_follow_a_replaced_screen() {
        let mut core = core();
        core.mount_root(&Root::of::<Grant>());
        let batch = core.commit().unwrap();
        assert!(has(&batch, "remember=true ask=false running=false"));
        let key = batch
            .items
            .iter()
            .find_map(|item| match item {
                MountItem::ViewProps { id, props }
                    if props.accessibility.label.as_deref() == Some("再次按语音键") =>
                {
                    Some(*id)
                }
                _ => None,
            })
            .unwrap();
        core.set_displays([display(2)].into());
        assert!(core.component_event(key, EventKind::Press, &EventPayload::None));
        let batch = core.commit().unwrap();
        assert!(has(&batch, "remember=false ask=true running=false"));
        assert!(has(&batch, "同意开麦并记住到退出"));
    }

    #[component]
    fn Recover() -> impl IntoElement {
        let mut ui = Ui::fixture();
        let path = ui.config.get();
        let keyboard = VOICE
            .replace("mic=true", "mic=false\nspeaker=false")
            .replace("zh-CN", "off");
        std::fs::write(&path, &keyboard).unwrap();
        let request = Start::Session(Editor::Main);
        ui.quick.set("别发送".into());
        ui.keyboard_standby();
        assert!(ui.starting.get().is_none());
        ui.start(request, false);
        crate::quick_shortcut(ui);
        assert_eq!(ui.confirm.get(), Some(request));
        // An edit invisible in the origin label still requires a fresh review.
        std::fs::write(&path, format!("{keyboard}budget_minutes=9\n")).unwrap();
        ui.remember_start(request);
        assert!(ui.starting.get().is_none() && !ui.standby_enabled());
        assert_eq!(ui.confirm.get(), Some(request));
        ui.remember_start(request);
        assert!(ui.standby_enabled());
        ui.starting.set(None);
        ui.main_composing.set(true);
        crate::quick_shortcut(ui);
        assert!(ui.popup.get().is_none() && ui.starting.get().is_none());
        ui.main_composing.set(false);
        crate::quick_shortcut(ui);
        assert_eq!(ui.starting.get(), Some(Mode::DryRun));
        assert!(ui.popup.get().is_some());
        ui.starting.set(None);
        crate::quick_shortcut(ui);
        assert!(ui.popup.get().is_none() && ui.starting.get().is_none());
        ui.permission_check = |_| Err("未允许录屏");
        crate::quick_shortcut(ui);
        assert!(ui.blocked.get() && ui.can_retry_start());
        assert!(!ui.standby_enabled() && ui.starting.get().is_none());
        ui.permission_check = |_| Ok(());
        ui.retry_start();
        assert_eq!(ui.confirm.get(), Some(Start::Session(Editor::Quick)));
        assert!(ui.pending.get().is_none() && ui.starting.get().is_none());
        assert_eq!(ui.quick.get(), "别发送");
        text("已回到确认")
    }

    #[test]
    fn keyboard_requires_explicit_review_and_rechecks_permission_after_dismissal() {
        let mut core = core();
        core.mount_root(&Root::of::<Recover>());
        assert!(has(&core.commit().unwrap(), "已回到确认"));
    }

    #[component]
    fn Ineligible() -> impl IntoElement {
        let ui = Ui::fixture();
        let request = Start::Speak(Editor::Quick);
        for config in [
            VOICE.replace("mic=true", "mic=true\nlive=true"),
            VOICE.replace("mic=true", "mic=true\naudio_file='private.wav'"),
            VOICE.replace("127.0.0.1:3425", "127.0.0.1:3426"),
            VOICE.replace("/v1", "/else/v1"),
            VOICE.replace("glm/glm-5.3-flash", "other/glm-5.3-flash"),
            format!("{VOICE}record='recordings'\n"),
            format!("{VOICE}unsafe_allow_all=true\n"),
            format!("{VOICE}speech_prefetch=true\n"),
            format!("{VOICE}early_scroll=true\n"),
            format!("{VOICE}early_navigation=true\n"),
            format!("{VOICE}visual_recall=true\n"),
        ] {
            std::fs::write(ui.config.get(), config).unwrap();
            assert!(
                !Launch::load(&ui.config.get())
                    .unwrap()
                    .can_remember(request)
            );
        }
        std::fs::write(ui.config.get(), VOICE).unwrap();
        ui.voice_shortcut();
        ui.remember_start(request);
        ui.starting.set(None);
        let changed = VOICE.replace("mic=true", "mic=true\nlive=true");
        std::fs::write(
            ui.config.get(),
            format!("{changed}early_navigation=true\nvisual_recall=true\n"),
        )
        .unwrap();
        ui.voice_shortcut();
        assert_eq!(ui.confirm.get(), Some(request));
        assert!(!ui.standby_enabled() && !ui.can_remember(request));
        ui.remember_start(request);
        assert!(ui.starting.get().is_none());
        editor::start_options(ui, request)
    }

    #[test]
    fn changed_live_or_data_sharing_options_never_reuse_a_grant() {
        let mut core = core();
        core.mount_root(&Root::of::<Ineligible>());
        let batch = core.commit().unwrap();
        assert!(has(&batch, EARLY_NAVIGATION_NOTICE));
        assert!(has(&batch, VISUAL_RECALL_NOTICE));
        assert!(!has(&batch, "记住到退出"));
    }

    #[component]
    fn MissingPanel() -> impl IntoElement {
        let ui = Ui::fixture();
        std::fs::write(ui.config.get(), VOICE).unwrap();
        let request = Start::Speak(Editor::Main);
        ui.start(request, false);
        ui.remember_start(request);
        assert!(ui.standby_enabled() && ui.starting.get().is_some());
        ui.starting.set(None);
        ui.quick.set("草稿还在".into());
        ui.voice_shortcut();
        assert!(ui.popup.get().is_none() && !ui.standby_enabled());
        assert!(ui.confirm.get().is_none() && ui.starting.get().is_none());
        assert!(ui.pending.get().is_none() && ui.quick.get() == "草稿还在");
        text(ui.error.get().unwrap())
    }

    #[test]
    fn unavailable_popup_never_starts_remembered_audio_in_the_background() {
        let mut core = core();
        // NSH refuses imperative desktop windows on the terminal renderer.
        core.set_environment(Environment {
            os: Os::MacOs,
            idiom: nsh_core::platform::Idiom::Terminal,
            ..Default::default()
        });
        core.mount_root(&Root::of::<MissingPanel>());
        assert!(has(&core.commit().unwrap(), "无法打开快捷框"));
    }
}
