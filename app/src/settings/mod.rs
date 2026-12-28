//! Keep the two files the user read until a save or an explicit reload.

mod pages;
mod shortcuts;

use shortcuts::Bindings;

use std::path::Path;

use kotodama_app_core::settings::{
    AppSettings, Error, MAX_BUDGET_MINUTES, MAX_BUDGET_TOKENS, Mouse, Overlay, Screen, Settings,
    Value, remote_model_with_base, valid_api_model,
};
use kotodama_proto::{ActionSpeed, ModelSpeed};
use nsh_core::desktop::Shortcut;
use nsh_core::element::desktop;
use nsh_core::prelude::*;

use crate::screens::Screens;
#[cfg(test)]
use crate::session::Safety;
use crate::session::{Editor, Start, Ui};

pub(crate) use pages::start_options;

pub(crate) const MAGPIE_BASE: &str = "http://127.0.0.1:3425/v1";
pub(crate) const MAGPIE_MODEL: &str = "glm/glm-5.3-flash";

#[derive(Clone, Copy, Default, PartialEq)]
pub enum Page {
    #[default]
    General,
    Model,
    Collaboration,
    Devices,
    Control,
    Permissions,
    Advanced,
}

#[derive(Clone, Copy, Default, PartialEq)]
enum Connection {
    #[default]
    Mock,
    Direct,
    WebSocket,
    Local,
}

impl Connection {
    fn from_model(model: &str) -> Self {
        match model {
            "mock" => Self::Mock,
            "direct" => Self::Direct,
            "local" => Self::Local,
            _ => Self::WebSocket,
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Warning {
    Live,
    KillSwitch,
}

#[derive(Clone, Default, PartialEq)]
struct Draft {
    hotkey: String,
    voice_hotkey: String,
    show_input: bool,
    overlay: Overlay,
    border: f32,
    glide: bool,
    reduce_motion: bool,
    connection: Connection,
    websocket: String,
    api_base: String,
    api_model: String,
    speech_language: String,
    speech_prefetch: bool,
    early_scroll: bool,
    early_navigation: bool,
    visual_recall: bool,
    instructions: String,
    action_speed: ActionSpeed,
    model_speed: ModelSpeed,
    teaching: bool,
    // Preserve incomplete input while typing. Only integers go to the file.
    budget_minutes: String,
    budget_tokens: String,
    budget_checkpoints: bool,
    max_edge: u32,
    jpeg_quality: u8,
    fps: f32,
    idle_fps: f32,
    screen: Screen,
    monitor: Option<usize>,
    mic: bool,
    speaker: bool,
    barge_in: bool,
    live: bool,
    mouse: Mouse,
    kill_switch: bool,
}

struct Files {
    shared: Settings,
    app: AppSettings,
}

impl Files {
    fn load(path: &Path) -> Result<Self, (bool, String)> {
        let shared = Settings::load(path).map_err(|e| (false, describe(&e)))?;
        let app = AppSettings::load(path).map_err(|e| (true, describe(&e)))?;
        if let Some(e) = app.error() {
            return Err((true, describe(e)));
        }
        Ok(Self { shared, app })
    }

    fn save(&mut self, next: &Draft) -> Result<(), Error> {
        if next.needs_real_screen() {
            return Err(Error::Settings(
                "真实操作需要真实屏幕，请切换画面来源或改为演练",
            ));
        }
        let old = self.draft();
        let shared = next.shared_edits(&old)?;
        let app = next.app_edits(&old);
        let follow_primary = next.monitor.is_none() && old.monitor.is_some();
        if !shared.is_empty() || follow_primary {
            if !app.is_empty() {
                self.app.check()?;
            }
            if follow_primary {
                self.shared.save_following_primary(&shared)?;
            } else {
                self.shared.save(&shared)?;
            }
        }
        if !app.is_empty() {
            self.app.save(&app)?;
        }
        Ok(())
    }

    fn draft(&self) -> Draft {
        let p = self.app.preferences();
        let c = self.shared.client();
        let g = self.shared.gateway();
        let connection = Connection::from_model(&g.model);
        Draft {
            hotkey: p.hotkey.clone(),
            voice_hotkey: p.voice_hotkey.clone(),
            show_input: p.show_input,
            overlay: c.overlay,
            border: c.look.border,
            glide: c.look.glide,
            reduce_motion: c.look.reduce_motion,
            connection,
            websocket: if connection == Connection::WebSocket {
                g.model.clone()
            } else {
                "ws://localhost:9000".into()
            },
            api_base: g.api_base.clone(),
            api_model: g.api_model.clone(),
            speech_language: g.speech_language.clone(),
            speech_prefetch: g.speech_prefetch,
            early_scroll: g.early_scroll,
            early_navigation: g.early_navigation,
            visual_recall: g.visual_recall,
            instructions: c.instructions.clone().unwrap_or_default(),
            action_speed: c.action_speed,
            model_speed: g.model_speed,
            teaching: g.teaching,
            budget_minutes: g.budget_minutes.to_string(),
            budget_tokens: g.budget_tokens.to_string(),
            budget_checkpoints: g.budget_checkpoints,
            max_edge: c.max_edge,
            jpeg_quality: c.jpeg_quality,
            fps: c.fps,
            idle_fps: c.idle_fps,
            screen: c.screen,
            monitor: c.monitor,
            mic: c.mic,
            speaker: c.speaker,
            barge_in: g.barge_in,
            live: c.live,
            mouse: c.mouse,
            kill_switch: c.kill_switch,
        }
    }
}

fn describe(e: &Error) -> String {
    match e {
        Error::Conflict => "文件已被别处修改，请重新加载。".into(),
        Error::Invalid { line, column, .. } => {
            format!("无法解析第 {line} 行、第 {column} 列，请修复后重新加载。")
        }
        Error::Io(e) => format!("无法读写文件 · {e}"),
        Error::Settings(reason) => format!("配置有误 · {reason}"),
    }
}

type Edits = Vec<(&'static str, Value)>;

// TOML integers are signed; both gateway limits are nonnegative.
fn allowance(input: &str, max: u64) -> Option<i64> {
    let value = input.parse::<u64>().ok()?;
    if input.starts_with('+') || value > max {
        return None;
    }
    i64::try_from(value).ok()
}

impl Draft {
    fn needs_real_screen(&self) -> bool {
        self.live && self.screen != Screen::Native
    }

    fn text_only(&self) -> bool {
        matches!(self.connection, Connection::Mock | Connection::Local)
            || self.connection == Connection::Direct && self.speech_language == "off"
    }

    fn has_instructions(&self) -> bool {
        !self.instructions.trim().is_empty()
    }

    fn model(&self) -> &str {
        match self.connection {
            Connection::Mock => "mock",
            Connection::Local => "local",
            Connection::Direct => "direct",
            Connection::WebSocket => &self.websocket,
        }
    }

    fn remote(&self) -> Result<bool, Error> {
        if Connection::from_model(self.model()) != self.connection {
            return Err(Error::Settings("请填写完整的 ws:// 或 wss:// 模型地址"));
        }
        remote_model_with_base(self.model(), &self.api_base)
    }

    fn offers_speech_prefetch(&self) -> bool {
        // Match the direct provider's final model name, including routed names.
        // Only on-device dictation produces partial transcripts.
        self.connection == Connection::Direct
            && crate::session::is_flash(&self.api_model)
            && self.speech_language != "off"
            && !(self.speech_language == "auto"
                && std::env::var("KOTODAMA_TRANSCRIPTION_MODEL").is_ok_and(|v| !v.is_empty()))
    }

    fn offers_visual_recall(&self) -> bool {
        cfg!(target_os = "macos")
            && self.connection == Connection::Direct
            && crate::session::is_flash(&self.api_model)
    }

    fn offers_early_scroll(&self) -> bool {
        cfg!(target_os = "macos") && self.offers_speech_prefetch()
    }

    fn magpie_model(&mut self) {
        self.connection = Connection::Direct;
        self.api_base = MAGPIE_BASE.into();
        self.api_model = MAGPIE_MODEL.into();
        if cfg!(target_os = "macos") && self.speech_language != "off" {
            self.speech_language = "zh-CN".into();
        }
    }

    // This is a separate, explicit draft action. Selecting just the model
    // must not opt into any devices or change the user's control mode.
    fn magpie_rehearsal(&mut self) {
        self.magpie_model();
        self.speech_language = "zh-CN".into();
        self.screen = Screen::Native;
        self.overlay = Overlay::Auto;
        self.mic = true;
        self.speaker = true;
        self.barge_in = true;
        self.live = false;
        self.speech_prefetch = false;
        self.early_scroll = false;
        self.early_navigation = false;
        self.visual_recall = false;
    }

    fn magpie_keyboard(&mut self) {
        self.magpie_rehearsal();
        self.mic = false;
        self.speaker = false;
        self.speech_language = "off".into();
    }

    fn with_preset(&self, voice: bool) -> Self {
        let mut preset = self.clone();
        if voice {
            preset.magpie_rehearsal();
        } else {
            preset.magpie_keyboard();
        }
        preset
    }

    fn minutes(&self) -> Result<i64, Error> {
        allowance(&self.budget_minutes, u64::from(MAX_BUDGET_MINUTES))
            .ok_or(Error::Settings("请输入 0 到 1440 之间的整数分钟"))
    }

    fn tokens(&self) -> Result<i64, Error> {
        allowance(&self.budget_tokens, MAX_BUDGET_TOKENS)
            .ok_or(Error::Settings("请输入 0 到 10 亿之间的整数 Token 数"))
    }

    fn invalid(&self) -> Option<Page> {
        if self.needs_real_screen() {
            Some(Page::Devices)
        } else if self.remote().is_err()
            || self.connection == Connection::Direct && !valid_api_model(&self.api_model)
        {
            Some(Page::Model)
        } else if self.minutes().is_err() || self.tokens().is_err() {
            Some(Page::Collaboration)
        } else if self.overlay == Overlay::On && self.screen == Screen::Synthetic {
            Some(Page::General)
        } else {
            None
        }
    }

    fn shared_edits(&self, old: &Self) -> Result<Edits, Error> {
        let mut edits = Vec::new();
        let overlay = match self.overlay {
            Overlay::Auto => "auto",
            Overlay::On => "on",
            Overlay::Off => "off",
        };
        let screen = if self.screen == Screen::Native {
            "native"
        } else {
            "synthetic"
        };
        let mouse = if self.mouse == Mouse::Real {
            "real"
        } else {
            "virtual"
        };
        if self.overlay != old.overlay {
            edits.push(("client.overlay", overlay.into()));
        }
        if self.screen != old.screen {
            edits.push(("client.screen", screen.into()));
        }
        if self.monitor != old.monitor
            && let Some(index) = self.monitor
        {
            let index = i64::try_from(index).map_err(|_| Error::Settings("显示器编号无效"))?;
            edits.push(("client.monitor", index.into()));
        }
        if self.mouse != old.mouse {
            edits.push(("client.mouse", mouse.into()));
        }
        if self.border != old.border {
            edits.push(("client.look.border", f64::from(self.border).into()));
        }
        if self.max_edge != old.max_edge {
            edits.push(("client.max_edge", i64::from(self.max_edge).into()));
        }
        if self.jpeg_quality != old.jpeg_quality {
            edits.push(("client.jpeg_quality", i64::from(self.jpeg_quality).into()));
        }
        if self.fps != old.fps {
            edits.push(("client.fps", f64::from(self.fps).into()));
        }
        if self.idle_fps != old.idle_fps {
            edits.push(("client.idle_fps", f64::from(self.idle_fps).into()));
        }
        if self.connection != old.connection || self.model() != old.model() {
            self.remote()?;
            edits.push(("gateway.model", self.model().into()));
        }
        // Keep inactive fields in the editor while trying another connection.
        // Incomplete addresses and private text in them must never be saved.
        if self.connection == Connection::Direct {
            if self.api_base != old.api_base {
                edits.push(("gateway.api_base", self.api_base.as_str().into()));
            }
            if self.api_model != old.api_model {
                edits.push(("gateway.api_model", self.api_model.as_str().into()));
            }
            if self.speech_language != old.speech_language {
                edits.push((
                    "gateway.speech_language",
                    self.speech_language.as_str().into(),
                ));
            }
        }
        // Switching away before Save must not activate a hidden opt-in or lose an opt-out.
        if self.speech_prefetch != old.speech_prefetch
            && (!self.speech_prefetch || self.offers_speech_prefetch())
        {
            edits.push(("gateway.speech_prefetch", self.speech_prefetch.into()));
        }
        if self.early_scroll != old.early_scroll
            && (!self.early_scroll || self.offers_early_scroll())
        {
            edits.push(("gateway.early_scroll", self.early_scroll.into()));
        }
        if self.early_navigation != old.early_navigation
            && (!self.early_navigation || self.offers_early_scroll())
        {
            edits.push(("gateway.early_navigation", self.early_navigation.into()));
        }
        // Recall also applies to a typed question with dictation disabled.
        if self.visual_recall != old.visual_recall
            && (!self.visual_recall || self.offers_visual_recall())
        {
            edits.push(("gateway.visual_recall", self.visual_recall.into()));
        }
        if self.instructions != old.instructions {
            edits.push(("client.instructions", self.instructions.as_str().into()));
        }
        if self.action_speed != old.action_speed {
            let speed = match self.action_speed {
                ActionSpeed::Deliberate => "deliberate",
                ActionSpeed::Balanced => "balanced",
                ActionSpeed::Fast => "fast",
            };
            edits.push(("client.action_speed", speed.into()));
        }
        if self.model_speed != old.model_speed {
            let speed = match self.model_speed {
                ModelSpeed::Fast => "fast",
                ModelSpeed::Balanced => "balanced",
                ModelSpeed::Thorough => "thorough",
            };
            edits.push(("gateway.model_speed", speed.into()));
        }
        if self.budget_minutes != old.budget_minutes {
            edits.push(("gateway.budget_minutes", self.minutes()?.into()));
        }
        if self.budget_tokens != old.budget_tokens {
            edits.push(("gateway.budget_tokens", self.tokens()?.into()));
        }
        for (key, before, after) in [
            ("client.look.glide", old.glide, self.glide),
            (
                "client.look.reduce_motion",
                old.reduce_motion,
                self.reduce_motion,
            ),
            ("client.mic", old.mic, self.mic),
            ("client.speaker", old.speaker, self.speaker),
            ("gateway.barge_in", old.barge_in, self.barge_in),
            ("gateway.teaching", old.teaching, self.teaching),
            (
                "gateway.budget_checkpoints",
                old.budget_checkpoints,
                self.budget_checkpoints,
            ),
            ("client.live", old.live, self.live),
            ("client.kill_switch", old.kill_switch, self.kill_switch),
        ] {
            if before != after {
                edits.push((key, after.into()));
            }
        }
        Ok(edits)
    }

    fn app_edits(&self, old: &Self) -> Edits {
        let mut edits = Vec::new();
        if self.hotkey != old.hotkey {
            edits.push(("hotkey", self.hotkey.clone().into()));
        }
        if self.voice_hotkey != old.voice_hotkey {
            edits.push(("voice_hotkey", self.voice_hotkey.clone().into()));
        }
        if self.show_input != old.show_input {
            edits.push(("show_input", self.show_input.into()));
        }
        edits
    }

    // Keep provider input in memory even when it isn't eligible for shared_edits.
    // An external switch must not make a hidden draft the active destination.
    fn merge_model_inputs(&mut self, old: &Self, edited: &Self) {
        let mut direct = false;
        macro_rules! keep_direct {
            ($($field:ident),*) => {
                $(if old.$field != edited.$field {
                    self.$field.clone_from(&edited.$field);
                    direct = true;
                })*
            };
        }
        keep_direct!(
            api_base,
            api_model,
            speech_language,
            speech_prefetch,
            early_scroll,
            early_navigation,
            visual_recall
        );
        let websocket = old.websocket != edited.websocket;
        if old.connection != edited.connection
            || direct && [self.connection, edited.connection].contains(&Connection::Direct)
            || websocket && [self.connection, edited.connection].contains(&Connection::WebSocket)
        {
            self.connection = edited.connection;
        }
        if websocket
            || edited.connection == Connection::WebSocket && old.connection != edited.connection
        {
            self.websocket.clone_from(&edited.websocket);
        }
    }

    // Reload brings in external changes without silently discarding pending edits.
    fn merge(&mut self, old: &Self, edited: Self) {
        macro_rules! keep {
            ($($field:ident),*) => {
                $(if old.$field != edited.$field { self.$field = edited.$field; })*
            };
        }
        self.merge_model_inputs(old, &edited);
        // Each preset is a single choice, including the half that may have
        // matched the file when the user made that choice.
        if (old.fps, old.idle_fps) != (edited.fps, edited.idle_fps) {
            (self.fps, self.idle_fps) = (edited.fps, edited.idle_fps);
        }
        if (old.max_edge, old.jpeg_quality) != (edited.max_edge, edited.jpeg_quality) {
            (self.max_edge, self.jpeg_quality) = (edited.max_edge, edited.jpeg_quality);
        }
        keep!(
            hotkey,
            voice_hotkey,
            show_input,
            overlay,
            border,
            glide,
            reduce_motion,
            instructions,
            action_speed,
            model_speed,
            teaching,
            budget_minutes,
            budget_tokens,
            budget_checkpoints,
            screen,
            monitor,
            mic,
            speaker,
            barge_in,
            live,
            mouse,
            kill_switch
        );
    }
}

// Native focus only scrolls the input. Reveal its inline explanation too.
#[derive(Clone, Copy)]
struct FieldTarget {
    control: ElementRef,
    block: ElementRef,
}

impl FieldTarget {
    fn new() -> Self {
        Self {
            control: element_ref(),
            block: element_ref(),
        }
    }
}

#[derive(Clone, Copy)]
pub struct Form {
    owner: Owner,
    page: Signal<Page>,
    files: Stored<Option<Files>>,
    audio_file: Signal<bool>,
    allow_all: Signal<bool>,
    saved: Signal<Draft>,
    draft: Signal<Draft>,
    broken: Signal<Option<(bool, String)>>,
    message: Signal<Option<String>>,
    warning: Signal<Option<Warning>>,
    pending_preset: Signal<Option<bool>>,
    busy: Signal<bool>,
    login: Signal<Option<bool>>,
    active: Signal<Bindings>,
    voice_error: Signal<Option<String>>,
    pub composing: Signal<bool>,
    pub review_here: Signal<bool>,
    key_error: Signal<Option<String>>,
    typing_key: FieldTarget,
    voice_key: FieldTarget,
    model_address: FieldTarget,
    model_name: FieldTarget,
    minutes_input: FieldTarget,
    tokens_input: FieldTarget,
    overlay_choice: FieldTarget,
    screen_choice: FieldTarget,
    preset_heading: ElementRef,
    monitor_choice: Signal<Option<(usize, nsh_core::desktop::DisplayId)>>,
}

impl Form {
    pub fn new() -> Self {
        Self {
            owner: Owner::current(),
            page: signal(Page::General),
            files: stored(None),
            audio_file: signal(false),
            allow_all: signal(false),
            saved: signal(Draft::default()),
            draft: signal(Draft::default()),
            broken: signal(None),
            message: signal(None),
            warning: signal(None),
            pending_preset: signal(None),
            busy: signal(false),
            login: signal(None),
            active: signal(Bindings::default()),
            voice_error: signal(None),
            composing: signal(false),
            review_here: signal(false),
            key_error: signal(None),
            typing_key: FieldTarget::new(),
            voice_key: FieldTarget::new(),
            model_address: FieldTarget::new(),
            model_name: FieldTarget::new(),
            minutes_input: FieldTarget::new(),
            tokens_input: FieldTarget::new(),
            overlay_choice: FieldTarget::new(),
            screen_choice: FieldTarget::new(),
            preset_heading: element_ref(),
            monitor_choice: signal(None),
        }
    }

    fn focus(self, target: FieldTarget) {
        // Switching pages can dispose the originating button before the
        // destination mounts. Keep the deferred focus with the form.
        self.owner.run(|| {
            after_answer(move || {
                target.control.focus();
                target.block.reveal(
                    RevealOptions::default()
                        .vertical(ScrollAlignment::Nearest)
                        .animated(false),
                );
            });
        });
    }

    fn monitor_issue(self, screens: &Screens) -> Option<&'static str> {
        let index = self.draft.with(|s| s.monitor)?;
        match screens.target(Some(index)) {
            None => Some("所选显示器已断开或无法识别。请重新选择，或跟随主屏幕。"),
            Some(target)
                if self
                    .monitor_choice
                    .get()
                    .is_some_and(|(i, id)| i == index && target.id != id) =>
            {
                Some("显示器顺序已变，保存前请重新选择。")
            }
            Some(_) => None,
        }
    }

    fn dirty(self) -> bool {
        self.draft.with(|d| {
            self.saved.with(|s| {
                // Avoid copying a long instruction into TOML on every keystroke.
                d.instructions != s.instructions
                    || d.connection != s.connection
                    || d.monitor != s.monitor
                    || !d.app_edits(s).is_empty()
                    || !d.shared_edits(s).is_ok_and(|edits| edits.is_empty())
            })
        })
    }

    // Unlike dirty(), include incomplete, inactive provider fields here.
    // A preview must not reload over an edit that is not eligible for saving.
    fn has_draft_edits(self) -> bool {
        self.draft.with(|d| self.saved.with(|saved| d != saved))
    }

    fn request_preset(self, voice: bool) {
        if self.audio_file.get() || self.broken.get().is_some() || self.composing.get() {
            return;
        }
        let preset = self.draft.with(|d| d.with_preset(voice));
        if self.draft.with(|d| *d != preset) {
            if self.has_draft_edits() {
                self.pending_preset.set(Some(voice));
            } else {
                self.draft.set(preset);
            }
        }
    }

    fn accept_preset(self, voice: bool) {
        if self.pending_preset.get() != Some(voice) || self.busy.get() {
            return;
        }
        self.pending_preset.set(None);
        if self.ready() && !self.audio_file.get() {
            // Only replace the fields owned by the preset, on the current draft.
            self.draft.update(|d| *d = d.with_preset(voice));
        }
    }

    fn ready(self) -> bool {
        !self.busy.get()
            && self.broken.get().is_none()
            && self.warning.get().is_none()
            && self.pending_preset.get().is_none()
            && !self.composing.get()
    }

    pub fn standby_ready(self) -> bool {
        self.ready() && !self.dirty()
    }

    /// Takes effect at once, and stays if the file can be written.
    pub fn show_in_capture(self, ui: Ui, on: bool) {
        ui.forget_standby();
        ui.visible.set(on);
        let saved = AppSettings::load(&ui.config.get())
            .and_then(|mut app| app.save(&[("show_in_capture", on.into())]));
        if let Err(e) = saved {
            ui.error
                .set(Some(format!("无法保存窗口设置 · {}", describe(&e))));
        } else if self.files.with(|f| f.is_some()) {
            // The open form should not take this for a conflict.
            self.load(ui, true);
        }
    }

    fn load(self, ui: Ui, reload: bool) {
        if self.busy.get() && self.files.with(|f| f.is_some()) || !reload && self.has_draft_edits()
        {
            return;
        }
        let files = match Files::load(&ui.config.get()) {
            Ok(files) => files,
            Err(e) => {
                ui.forget_standby();
                ui.confirm.set(None);
                self.broken.set(Some(e));
                return;
            }
        };
        let mut next = files.draft();
        self.audio_file
            .set(files.shared.client().audio_file.is_some());
        self.allow_all.set(files.shared.gateway().unsafe_allow_all);
        let saved = next.clone();
        let previous = self.saved.get();
        next.merge(&previous, self.draft.get());
        let source_conflict =
            previous.connection != saved.connection && next.connection != saved.connection;
        if next.monitor == saved.monitor {
            self.monitor_choice.set(None);
        }
        let keys = saved.bindings();
        self.broken.set(None);
        self.message
            .set(source_conflict.then(|| {
                "文件已切换模型来源。草稿保留了原选择，请在「模型」核对后再保存。".into()
            }));
        self.warning.set(None);
        self.pending_preset.set(None);
        self.saved.set(saved);
        self.draft.set(next);
        let visible = files.app.preferences().show_in_capture;
        if ui.visible.get() != visible {
            ui.forget_standby();
            ui.visible.set(visible);
        }
        ui.prefs.replace(files.app.preferences().clone());
        ui.sync_settings(&files.shared);
        let shared_changed = self.files.with(|previous| {
            previous.as_ref().is_none_or(|old| {
                old.shared.client() != files.shared.client()
                    || old.shared.gateway() != files.shared.gateway()
            })
        });
        if reload && shared_changed && ui.controls.get().running {
            ui.restart_needed.set(true);
        }
        self.files.replace(Some(files));
        if reload {
            ui.blocked.set(false);
            ui.error.set(None);
        }
        if !self.busy.get() && (reload || self.active.get() != keys) {
            self.register(ui, keys.typing, keys.voice);
        }
    }

    fn read_login(self) {
        spawn(async move {
            let actual = desktop::launch_at_login().await;
            self.login.set(Some(actual));
        });
    }

    fn login(self, enabled: bool) {
        if let Err(e) = self.files.with(|files| files.as_ref().unwrap().app.check()) {
            self.message.set(Some(describe(&e)));
            return;
        }
        self.busy.set(true);
        self.owner.run(|| {
            spawn(async move {
                let result = desktop::set_launch_at_login(enabled).await;
                let actual = desktop::launch_at_login().await;
                self.login.set(Some(actual));
                let message = if result.is_err() || actual != enabled {
                    Some("系统尚未更改登录启动项，请检查系统设置中的登录项。".into())
                } else {
                    self.files.with(|files| {
                        let app = &mut files.as_mut()?.app;
                        if app.preferences().launch_at_login == actual {
                            return None;
                        }
                        app.save(&[("launch_at_login", actual.into())])
                            .err()
                            .map(|e| describe(&e))
                    })
                };
                self.message.set(message);
                self.busy.set(false);
            })
        });
    }

    fn can_save(self) -> bool {
        self.ready() && self.dirty()
    }

    fn draft_for_save(self) -> Option<Draft> {
        if !self.can_save() {
            return None;
        }
        let d = self.draft.get();
        let Some(page) = d.invalid() else {
            return Some(d);
        };
        self.page.set(page);
        let target = match page {
            Page::Model if d.remote().is_err() => self.model_address,
            Page::Model => self.model_name,
            Page::Collaboration if d.minutes().is_err() => self.minutes_input,
            Page::Collaboration => self.tokens_input,
            Page::General => self.overlay_choice,
            Page::Devices => self.screen_choice,
            _ => return None,
        };
        self.focus(target);
        None
    }

    fn save(self, ui: Ui) {
        self.save_and_open(ui, false);
    }

    fn save_and_open(self, ui: Ui, open: bool) {
        let Some(d) = self.draft_for_save() else {
            return;
        };
        // Reject new conflicts before registering either key. Leave disabled
        // legacy entries untouched when saving an unrelated preference.
        let old = self.saved.with(Draft::bindings);
        let requested = d.bindings();
        if requested.typing != old.typing && requested.typing_issue().is_some() {
            self.page.set(Page::General);
            self.focus(self.typing_key);
            return;
        }
        if requested != old
            && (requested.voice != old.voice || requested.overlap())
            && requested.voice_issue(ui.prefs.mic_key.get()).is_some()
        {
            self.page.set(Page::General);
            self.focus(self.voice_key);
            return;
        }
        let check_monitor = cfg!(target_os = "macos")
            && d.screen == Screen::Native
            && d.monitor.is_some()
            && self
                .saved
                .with(|s| d.screen != s.screen || d.monitor != s.monitor);
        if check_monitor && self.monitor_issue(&Screens::current()).is_some() {
            self.page.set(Page::Devices);
            return;
        }
        self.message.set(None);
        self.busy.set(true);
        self.owner.run(|| {
            spawn(async move {
                let before = self.saved.get();
                let change_key = requested != old;
                let (candidate, registered) = if change_key {
                    self.acquire(ui, &requested, Some(&old)).await
                } else {
                    (self.active.get(), true)
                };
                let mut ok = false;
                if registered && self.draft.with(|current| *current != d) {
                    // Registration is asynchronous. Never persist an old
                    // device/voice opt-in while the user is changing it.
                    self.message
                        .set(Some("设置已变化，本次未保存，请核对后再保存。".into()));
                } else if registered
                    && check_monitor
                    && self.monitor_issue(&Screens::current()).is_some()
                {
                    self.page.set(Page::Devices);
                } else if registered {
                    let (result, saved) = self.files.with(|files| {
                        let files = files.as_mut().unwrap();
                        let result = files.save(&d);
                        ui.sync_settings(&files.shared);
                        ui.prefs.replace(files.app.preferences().clone());
                        (result, files.draft())
                    });
                    // Each file is atomic. If the second failed, keep its edits pending.
                    if saved.monitor != before.monitor
                        || saved
                            .shared_edits(&before)
                            .is_ok_and(|edits| !edits.is_empty())
                    {
                        ui.confirm.set(None);
                        ui.restart_needed.set(ui.controls.get().running);
                    }
                    ok = result.is_ok();
                    if ok && self.draft.with(|current| *current == d) {
                        // Normalize saved values (e.g. "005" to "5") without
                        // discarding edits to another provider or writing them.
                        let mut next = saved.clone();
                        next.merge_model_inputs(&before, &d);
                        self.draft.set(next);
                        self.monitor_choice.set(None);
                    }
                    self.saved.set(saved);
                    self.message.set(result.err().map(|e| describe(&e)));
                } else {
                    self.page.set(Page::General);
                }
                if change_key {
                    self.finish_keys(ui, &requested, candidate, ok);
                }
                self.busy.set(false);
                if open && ok {
                    self.open_session(ui);
                }
            })
        });
    }

    fn open_session(self, ui: Ui) {
        if !self.standby_ready() || ui.ending.get() || ui.controls.get().running {
            return;
        }
        if ui.confirm.get().is_some() {
            crate::quick(ui);
            return;
        }
        if self.draft.with(Draft::needs_real_screen) {
            self.page.set(Page::Devices);
            self.focus(self.screen_choice);
            return;
        }
        let request = if ui.safety.get().voice_entry() == crate::session::VoiceEntry::Speak {
            Start::Speak(Editor::Quick)
        } else {
            Start::Session(Editor::Quick)
        };
        ui.start_from_settings(request);
    }

    fn cancel_review(self, ui: Ui) {
        if self.review_here.get() {
            self.review_here.set(false);
            ui.confirm.set(None);
        }
    }
}

// A failed registration or write releases only the candidate, never the old key.
fn finish_binding(active: &mut String, next: String, ok: bool) -> Option<String> {
    let unused = if ok {
        std::mem::replace(active, next)
    } else {
        next
    };
    (!unused.is_empty() && !same_key(active, &unused)).then_some(unused)
}

// NSH replaces an existing binding even when the spelling alone changed.
fn same_key(a: &str, b: &str) -> bool {
    let parse = |key| Shortcut::parse(key, cfg!(target_os = "macos")).ok();
    a == b || parse(a).is_some_and(|k| Some(k) == parse(b))
}

/// Welcome-page shortcut. Only stage the choice; normal Save and launch
/// confirmation remain separate actions in the editor.
pub(crate) fn preview_preset(ui: Ui, voice: bool) {
    if !cfg!(target_os = "macos") {
        show(ui, Page::Model);
        return;
    }
    if ui.confirm.get().is_some() {
        crate::quick(ui);
        return;
    }
    let f = ui.settings;
    if f.composing.get() || f.warning.get().is_some() || f.review_here.get() {
        open_window(ui);
        return;
    }
    f.page.set(Page::Model);
    f.pending_preset.set(None);
    f.load(ui, false);
    f.request_preset(voice);
    open_window(ui);
    // An existing settings window can be scrolled well below the presets.
    if !f.audio_file.get() && f.broken.get().is_none() && f.pending_preset.get().is_none() {
        after_answer(move || {
            f.preset_heading.reveal(
                RevealOptions::default()
                    .vertical(ScrollAlignment::Nearest)
                    .animated(false),
            );
        });
    }
}

pub fn show(ui: Ui, page: Page) {
    let f = ui.settings;
    f.page.set(page);
    f.warning.set(None);
    f.pending_preset.set(None);
    if !f.review_here.get() {
        f.load(ui, false);
    }
    open_window(ui);
}

fn open_window(ui: Ui) {
    let f = ui.settings;
    desktop::open_window(
        desktop::window()
            .id("settings")
            .title("Kotodama · 设置")
            .default_size(size(px(680.), px(560.)))
            .attributes(crate::frame((640., 480.)))
            .attributes(move || crate::capture(ui.visible.get()))
            .on_open_change(move |_| {
                f.cancel_review(ui);
                f.warning.set(None);
                f.pending_preset.set(None);
                f.composing.set(false);
            })
            .content(move || pages::window(ui)),
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn only_edited_fields_reach_the_two_files() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("kotodama.toml");
        let app = dir.path().join("app.toml");
        fs::write(&path, "# keep\n[client]\nfps=5\n[gateway]\nmodel='mock'\n").unwrap();
        fs::write(&app, "hotkey=''\n# keep\n").unwrap();
        let mut files = Files::load(&path).unwrap();
        let old = files.draft();
        assert!(old.app_edits(&old).is_empty() && old.shared_edits(&old).unwrap().is_empty());
        let mut next = old.clone();
        next.show_input = false;
        next.glide = false;
        next.screen = Screen::Native;
        next.live = true;
        files.save(&next).unwrap();
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.contains("# keep\n[client]\nfps=5\n"));
        assert!(text.contains("look.glide = false") && text.contains("live = true"));
        assert!(!text.contains("mic") && !text.contains("unsafe_allow_all"));
        assert!(fs::read_to_string(&app).unwrap().starts_with("hotkey=''\n"));
        let mut saved = Files::load(&path).unwrap();
        assert!(!saved.app.preferences().show_in_capture);
        saved.app.save(&[("show_in_capture", true.into())]).unwrap();
        let saved = Files::load(&path).unwrap();
        assert!(saved.app.preferences().show_in_capture);
        assert!(saved.draft() == next);
        assert!(Safety::from_file(&saved.shared).live);
    }

    #[test]
    fn live_test_pattern_is_rejected_before_writing_either_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("kotodama.toml");
        let mut files = Files::load(&path).unwrap();
        let mut draft = files.draft();
        draft.live = true;
        draft.show_input = !draft.show_input;
        assert!(draft.invalid() == Some(Page::Devices));
        assert!(matches!(files.save(&draft), Err(Error::Settings(_))));
        assert!(!path.exists() && !path.with_file_name("app.toml").exists());
        draft.screen = Screen::Native;
        assert!(draft.invalid().is_none());
        files.save(&draft).unwrap();
        let original = fs::read(&path).unwrap();
        draft.screen = Screen::Synthetic;
        assert!(files.save(&draft).is_err());
        assert_eq!(fs::read(&path).unwrap(), original);
        draft.live = false;
        files.save(&draft).unwrap();
        assert!(Files::load(&path).unwrap().draft() == draft);
    }

    #[test]
    fn a_conflict_keeps_the_edit_and_reload_keeps_external_changes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("kotodama.toml");
        let mut files = Files::load(&path).unwrap();
        let old = files.draft();
        let mut edited = old.clone();
        edited.connection = Connection::WebSocket;
        edited.websocket = "ws://localhost:8732".into();
        edited.hotkey = "Ctrl+Shift+K".into();
        let external = "[client]\nmic=true\n# external\n";
        fs::write(&path, external).unwrap();
        let err = files.save(&edited).unwrap_err();
        assert!(describe(&err).contains("文件已被别处修改"));
        assert_eq!(fs::read_to_string(&path).unwrap(), external);
        let mut now = Files::load(&path).unwrap().draft();
        now.merge(&old, edited);
        assert!(now.mic);
        assert_eq!(now.model(), "ws://localhost:8732");
        assert_eq!(now.hotkey, "Ctrl+Shift+K");
    }

    #[test]
    fn collaboration_draft_survives_conflict_reload_and_clear() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("kotodama.toml");
        let mut files = Files::load(&path).unwrap();
        let old = files.draft();
        assert_eq!(old.api_base, "http://127.0.0.1:11434/v1");
        assert_eq!(old.api_model, "qwen3-vl:8b");
        let mut edited = old.clone();
        edited.connection = Connection::Direct;
        edited.api_base = "https://example.test:8443/private/v1".into();
        edited.api_model = "my/vision".into();
        edited.speech_language = "zh-CN".into();
        edited.instructions = "请先解释。\n\n保留 \"引号\"。".into();
        edited.action_speed = ActionSpeed::Deliberate;
        edited.model_speed = ModelSpeed::Thorough;
        edited.teaching = true;
        edited.budget_minutes = "1440".into();
        edited.budget_tokens = "1000000000".into();
        assert!(edited.invalid().is_none());
        let external = "# keep\n[client]\nmic = true\n[gateway]\nbarge_in = false\n";
        fs::write(&path, external).unwrap();
        assert!(matches!(files.save(&edited), Err(Error::Conflict)));
        assert_eq!(fs::read_to_string(&path).unwrap(), external);
        let mut reloaded = Files::load(&path).unwrap();
        let mut merged = reloaded.draft();
        merged.merge(&old, edited.clone());
        edited.mic = true;
        edited.barge_in = false;
        assert!(merged == edited);
        reloaded.save(&merged).unwrap();
        let mut saved = Files::load(&path).unwrap();
        assert!(saved.draft() == merged);
        assert!(saved.shared.remote_model());
        assert_eq!(saved.shared.model_endpoint(), merged.api_base);
        assert_eq!(
            Safety::from_file(&saved.shared).remote.as_deref(),
            Some("https://example.test:8443")
        );
        assert!(!dir.path().join("app.toml").exists());
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.starts_with("# keep\n"));
        assert!(!text.contains("api_key") && !text.contains("KOTODAMA_API_KEY"));

        merged.instructions.clear();
        merged.action_speed = ActionSpeed::Fast;
        merged.model_speed = ModelSpeed::Fast;
        merged.teaching = false;
        merged.budget_minutes = "0".into();
        merged.budget_tokens = "0".into();
        saved.save(&merged).unwrap();
        assert!(Files::load(&path).unwrap().draft() == merged);
        merged.action_speed = ActionSpeed::Balanced;
        merged.model_speed = ModelSpeed::Balanced;
        saved.save(&merged).unwrap();
        assert!(Files::load(&path).unwrap().draft() == merged);
    }

    #[test]
    fn speech_prefetch_round_trips_only_the_edited_key_across_reload() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("kotodama.toml");
        let original = "[gateway]\nmodel = 'direct'\napi_model = 'glm/GLM-5.3-Flash'\nspeech_language = 'zh-CN' # keep\n[other]\ncustom = 42\n";
        fs::write(&path, original).unwrap();
        let mut files = Files::load(&path).unwrap();
        let old = files.draft();
        assert!(!old.speech_prefetch);
        let mut edited = old.clone();
        edited.speech_prefetch = true;
        let external = original.replace("custom = 42", "custom = 43");
        fs::write(&path, &external).unwrap();
        assert!(matches!(files.save(&edited), Err(Error::Conflict)));

        let mut reloaded = Files::load(&path).unwrap();
        let mut merged = reloaded.draft();
        merged.merge(&old, edited);
        assert!(merged.speech_prefetch);
        reloaded.save(&merged).unwrap();
        let enabled = external.replace("[other]", "speech_prefetch = true\n[other]");
        assert_eq!(fs::read_to_string(&path).unwrap(), enabled);
        let mut saved = Files::load(&path).unwrap();
        assert!(saved.draft().speech_prefetch);
        merged.speech_prefetch = false;
        merged.connection = Connection::Mock;
        saved.save(&merged).unwrap();
        assert!(
            fs::read_to_string(&path)
                .unwrap()
                .contains("speech_prefetch = false")
        );
        assert!(Files::load(&path).unwrap().draft() == merged);
    }

    #[test]
    fn speech_prefetch_does_not_save_a_hidden_opt_in() {
        let old = Draft {
            connection: Connection::Direct,
            api_model: "GLM-5.3-Flash".into(),
            speech_language: "en-US".into(),
            ..Default::default()
        };
        assert!(old.offers_speech_prefetch());
        for (connection, model, language) in [
            (Connection::Direct, "not-glm-5.3-flash", "en-US"),
            (Connection::Direct, "glm/glm-5.3-flash", "off"),
            (Connection::Mock, "glm/glm-5.3-flash", "zh-CN"),
        ] {
            let edited = Draft {
                connection,
                api_model: model.into(),
                speech_language: language.into(),
                speech_prefetch: true,
                ..old.clone()
            };
            assert!(!edited.offers_speech_prefetch());
            assert!(
                edited
                    .shared_edits(&old)
                    .unwrap()
                    .iter()
                    .all(|(key, _)| *key != "gateway.speech_prefetch")
            );
        }
    }

    #[test]
    fn budget_checkpoints_are_opt_in_and_survive_conflict_reload() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("kotodama.toml");
        let original = "[gateway]\nbudget_minutes = 20 # keep\nbudget_tokens = 0\n";
        fs::write(&path, original).unwrap();
        let mut files = Files::load(&path).unwrap();
        let mut draft = files.draft();
        assert!(!draft.budget_checkpoints);
        draft.budget_tokens = "6000".into();
        files.save(&draft).unwrap();
        let unchanged = original.replace("tokens = 0", "tokens = 6000");
        assert_eq!(fs::read_to_string(&path).unwrap(), unchanged);

        let old = files.draft();
        draft.budget_checkpoints = true;
        let edits = draft.shared_edits(&old).unwrap();
        assert_eq!(edits.len(), 1);
        assert_eq!(edits[0].0, "gateway.budget_checkpoints");
        let external = unchanged.replace("minutes = 20", "minutes = 30");
        fs::write(&path, &external).unwrap();
        assert!(matches!(files.save(&draft), Err(Error::Conflict)));
        let mut files = Files::load(&path).unwrap();
        let mut merged = files.draft();
        merged.merge(&old, draft);
        assert!(merged.budget_checkpoints);
        assert_eq!(merged.budget_minutes, "30");
        files.save(&merged).unwrap();
        let mut saved = Files::load(&path).unwrap();
        assert!(saved.draft() == merged);
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.contains("budget_checkpoints = true") && text.contains("# keep"));

        merged.budget_checkpoints = false;
        saved.save(&merged).unwrap();
        assert!(Files::load(&path).unwrap().draft() == merged);
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            text.replace("budget_checkpoints = true", "budget_checkpoints = false")
        );
    }

    #[test]
    fn a_reloaded_source_cannot_promote_private_inputs_into_the_next_save() {
        for external in ["direct", "wss://example.test/external"] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("kotodama.toml");
            let old = Files::load(&path).unwrap().draft();
            let mut edited = old.clone();
            edited.api_base = "https://example.test/private".into();
            edited.api_model = "private-model".into();
            edited.speech_language = "en-US".into();
            edited.speech_prefetch = true;
            edited.early_scroll = true;
            edited.early_navigation = true;
            edited.visual_recall = true;
            edited.websocket = "wss://example.test/private".into();
            fs::write(
                &path,
                format!("[gateway]\nmodel='{external}'\nbudget_minutes=7\n"),
            )
            .unwrap();
            let mut files = Files::load(&path).unwrap();
            let mut merged = files.draft();
            merged.merge(&old, edited.clone());
            assert!(merged.connection == Connection::Mock);
            assert_eq!(merged.api_model, edited.api_model);
            assert_eq!(merged.api_base, edited.api_base);
            assert_eq!(merged.speech_language, edited.speech_language);
            assert_eq!(merged.websocket, edited.websocket);
            assert!(
                merged.speech_prefetch
                    && merged.early_scroll
                    && merged.early_navigation
                    && merged.visual_recall
            );
            assert_eq!(merged.budget_minutes, "7");
            merged.fps = 4.;
            files.save(&merged).unwrap();
            let text = fs::read_to_string(&path).unwrap();
            assert!(!text.contains("private") && !text.contains("en-US"));
            assert!(
                !text.contains("speech_prefetch")
                    && !text.contains("early_")
                    && !text.contains("visual_recall")
            );
        }
    }

    #[test]
    fn switching_to_local_ocr_preserves_saved_direct_settings_on_reload() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("kotodama.toml");
        let original = "[gateway]\nmodel = 'direct' # selected\napi_base = 'https://example.test/v1'\napi_model = 'saved-vision'\n";
        fs::write(&path, original).unwrap();
        let mut files = Files::load(&path).unwrap();
        let old = files.draft();
        assert!(files.shared.remote_model());
        let mut edited = old.clone();
        edited.connection = Connection::Local;
        edited.api_base.clear();
        edited.api_model.clear();
        assert!(edited.invalid().is_none());
        assert!(!edited.remote().unwrap());
        assert_eq!(edited.shared_edits(&old).unwrap().len(), 1);

        let external = original.replace("saved-vision", "new-vision");
        fs::write(&path, &external).unwrap();
        assert!(matches!(files.save(&edited), Err(Error::Conflict)));
        let mut reloaded = Files::load(&path).unwrap();
        let mut merged = reloaded.draft();
        merged.merge(&old, edited);
        reloaded.save(&merged).unwrap();
        let saved = Files::load(&path).unwrap();
        let local = saved.draft();
        assert!(local.connection == Connection::Local);
        assert_eq!(local.model(), "local");
        assert_eq!(local.api_model, "new-vision");
        assert_eq!(local.api_base, old.api_base);
        assert_eq!(local.websocket, "ws://localhost:9000");
        assert!(Safety::from_file(&saved.shared).remote.is_none());
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.ends_with(external.split_once(" # selected").unwrap().1));
        assert!(text.contains(" # selected"));
        assert!(!dir.path().join("app.toml").exists());
    }

    #[test]
    fn validate_only_the_selected_connection_and_never_save_inactive_input() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("kotodama.toml");
        let mut files = Files::load(&path).unwrap();
        let old = files.draft();
        let mut d = old.clone();
        d.connection = Connection::Direct;
        d.api_model.clear();
        assert!(d.invalid() == Some(Page::Model));
        d.api_model = old.api_model.clone();
        d.api_base = "https://remote.test/v1?key=private".into();
        assert!(d.invalid() == Some(Page::Model));
        assert!(files.save(&d).is_err());
        assert!(!path.exists());
        d.connection = Connection::Mock;
        assert!(d.shared_edits(&old).unwrap().is_empty());
        d.connection = Connection::WebSocket;
        d.websocket = "wss://example.test/stream".into();
        assert!(d.invalid().is_none());
        files.save(&d).unwrap();
        let text = fs::read_to_string(&path).unwrap();
        assert!(!text.contains("api_base") && !text.contains("private"));
        assert_eq!(files.shared.model_endpoint(), d.websocket);
        for bad in ["", "-1", "+5", "1.5", "1441", "4294967296", "5 分钟"] {
            d.budget_minutes = bad.into();
            assert!(d.invalid() == Some(Page::Collaboration));
            assert!(files.save(&d).is_err());
            assert_eq!(fs::read_to_string(&path).unwrap(), text);
        }
        d.budget_minutes = "005".into();
        for bad in ["", "-1", "+5", "1.5", "1000000001", "18446744073709551616"] {
            d.budget_tokens = bad.into();
            assert!(d.invalid() == Some(Page::Collaboration));
            assert!(files.save(&d).is_err());
            assert_eq!(fs::read_to_string(&path).unwrap(), text);
        }
        d.budget_tokens = "010000".into();
        files.save(&d).unwrap();
        assert_eq!(files.draft().budget_minutes, "5");
        assert_eq!(files.draft().budget_tokens, "10000");
    }

    #[test]
    fn a_broken_file_names_the_position_without_quoting_the_line() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("kotodama.toml");
        let text = "[gateway]\nmodel = 'ws://host/private";
        fs::write(&config, text).unwrap();
        let (app, message) = Files::load(&config).err().unwrap();
        assert!(!app && message.contains("第 2 行") && message.contains("列"));
        assert!(!message.contains("private"));
        assert_eq!(fs::read_to_string(&config).unwrap(), text);
        fs::write(&config, "").unwrap();
        fs::write(dir.path().join("app.toml"), "hotkey = [").unwrap();
        assert!(Files::load(&config).err().unwrap().0);
    }

    #[test]
    fn reject_a_bad_address_and_an_island_without_a_display() {
        for address in [
            "",
            "https://host",
            "ws://",
            "ws:///missing",
            "ws://host:abc",
            "wss://host/private key",
            "direct",
            "mock",
            "local",
        ] {
            let d = Draft {
                connection: Connection::WebSocket,
                websocket: address.into(),
                budget_minutes: "0".into(),
                ..Default::default()
            };
            assert!(d.invalid() == Some(Page::Model));
        }
        let d = Draft {
            budget_minutes: "0".into(),
            budget_tokens: "0".into(),
            overlay: Overlay::On,
            ..Default::default()
        };
        assert!(d.invalid() == Some(Page::General));
    }

    #[test]
    fn check_both_files_before_writing_either() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("kotodama.toml");
        let mut files = Files::load(&path).unwrap();
        let mut edited = files.draft();
        edited.mic = true;
        edited.show_input = false;
        fs::write(dir.path().join("app.toml"), "# changed").unwrap();
        assert!(matches!(files.save(&edited), Err(Error::Conflict)));
        assert!(!path.exists());
    }

    #[test]
    fn only_a_successful_swap_gives_back_the_old_key() {
        let mut active = String::from("Ctrl+K");
        assert_eq!(
            finish_binding(&mut active, "Ctrl+L".into(), false).as_deref(),
            Some("Ctrl+L")
        );
        assert_eq!(active, "Ctrl+K");
        assert_eq!(
            finish_binding(&mut active, "Ctrl+L".into(), true).as_deref(),
            Some("Ctrl+K")
        );
        assert_eq!(active, "Ctrl+L");
        assert_eq!(finish_binding(&mut active, "Control+L".into(), true), None);
        assert_eq!(
            finish_binding(&mut active, "".into(), true).as_deref(),
            Some("Control+L")
        );
        assert!(active.is_empty());
    }

    #[test]
    fn an_alias_must_not_unregister_the_active_shortcut() {
        assert!(same_key("Ctrl+Option+K", "alt+ctrl+k"));
        assert!(!same_key("Ctrl+Alt+K", "Ctrl+Alt+P"));
        assert!(!same_key("Ctrl+Alt+K", "Ctrl+not-a-key"));
        assert!(!same_key("Ctrl+Alt+K", ""));
    }
}

#[cfg(test)]
mod entry_tests {
    use super::*;
    use std::fs;

    #[test]
    fn a_fixed_monitor_and_follow_primary_round_trip_in_one_write() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("kotodama.toml");
        for original in [
            "[client]\r\n  monitor = 0 # chosen\r\nfps = 5\r\n",
            "'client' . 'monitor' = 0\nclient.fps = 5\n# chosen",
            "client = { monitor = 0, fps = 5 } # chosen",
            "client = { fps = 5, monitor = 0 } # chosen",
            "client = { mic = false, 'monitor' = 0, fps = 5 } # chosen",
        ] {
            fs::write(&path, original).unwrap();
            let mut files = Files::load(&path).unwrap();
            let mut draft = files.draft();
            assert_eq!(draft.monitor, Some(0));
            draft.monitor = Some(2);
            draft.screen = Screen::Native;
            files.save(&draft).unwrap();
            let mut files = Files::load(&path).unwrap();
            assert_eq!(files.shared.client().monitor, Some(2));
            draft.monitor = None;
            draft.mic = true;
            files.save(&draft).unwrap();
            let text = fs::read_to_string(&path).unwrap();
            assert!(!text.contains("monitor"), "{text}");
            assert!(
                text.contains("fps = 5") && text.contains("# chosen"),
                "{text}"
            );
            if original.contains("\r\n") {
                assert!(text.contains("  # chosen\r\nfps = 5\r\n"));
            }
            let read = Files::load(&path).unwrap().draft();
            assert_eq!(read.monitor, None);
            assert!(read.screen == Screen::Native && read.mic);
        }
    }

    #[test]
    fn removing_only_the_selected_screen_checks_conflicts_and_keeps_pending_edits() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("kotodama.toml");
        fs::write(&path, "[client]\nmonitor=1").unwrap();
        let mut files = Files::load(&path).unwrap();
        let before = files.draft();
        let mut draft = before.clone();
        draft.monitor = None;
        fs::write(&path, "[client]\nmonitor=1\n# new").unwrap();
        assert!(matches!(files.save(&draft), Err(Error::Conflict)));
        let mut current = Files::load(&path).unwrap();
        let mut merged = current.draft();
        merged.merge(&before, draft);
        current.save(&merged).unwrap();
        assert_eq!(current.draft().monitor, None);
        assert_eq!(fs::read_to_string(&path).unwrap(), "[client]\n# new");
    }

    #[test]
    fn magpie_is_a_safe_draft_even_from_live_with_previously_enabled_optimizations() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("kotodama.toml");
        let original = "[client]\nscreen='native'\nlive=true\nmonitor=2\nspeaker=false\n[gateway]\nbarge_in=false\nspeech_language='off'\nspeech_prefetch=true\nearly_scroll=true\nearly_navigation=true\nvisual_recall=true\n";
        fs::write(&path, original).unwrap();
        let mut files = Files::load(&path).unwrap();
        let mut d = files.draft();
        let prefs = files.app.preferences().clone();
        d.magpie_rehearsal();
        assert_eq!(fs::read_to_string(&path).unwrap(), original);
        assert!(!dir.path().join("app.toml").exists());
        assert!(d.connection == Connection::Direct && d.screen == Screen::Native);
        assert_eq!(d.monitor, Some(2));
        assert!(d.overlay == Overlay::Auto && d.mic && d.speaker && d.barge_in);
        assert!(!d.live && !d.speech_prefetch && !d.early_scroll);
        assert!(!d.early_navigation && !d.visual_recall);
        assert_eq!(d.speech_language, "zh-CN");
        assert_eq!(d.api_model, "glm/glm-5.3-flash");
        assert_eq!(d.api_base, "http://127.0.0.1:3425/v1");
        assert!(d.app_edits(&files.draft()).is_empty());
        files.save(&d).unwrap();
        let read = Files::load(&path).unwrap();
        assert!(read.draft() == d);
        assert_eq!(read.app.preferences(), &prefs);
        assert!(!dir.path().join("app.toml").exists());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn navigation_and_recall_round_trip_independently_and_never_opt_in_while_hidden() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("kotodama.toml");
        let source = "[client]\nscreen='native'\nmic=true\nlive=true\n[gateway]\nmodel='direct'\napi_model='glm/GLM-5.3-Flash'\nspeech_language='zh-CN' # keep\n";
        fs::write(&path, source).unwrap();
        let mut original = Files::load(&path).unwrap();
        let old = original.draft();
        let safety = Safety::from_file(&original.shared);
        assert!(!old.visual_recall && !old.early_navigation);
        let mut edited = old.clone();
        edited.early_navigation = true;
        let edits = edited.shared_edits(&old).unwrap();
        assert_eq!(edits.len(), 1);
        assert_eq!(edits[0].0, "gateway.early_navigation");
        edited.visual_recall = true;
        fs::write(&path, format!("{source}budget_minutes=7\n")).unwrap();
        assert!(matches!(original.save(&edited), Err(Error::Conflict)));
        let mut reloaded = Files::load(&path).unwrap();
        let mut merged = reloaded.draft();
        merged.merge(&old, edited.clone());
        assert_eq!(merged.budget_minutes, "7");
        reloaded.save(&merged).unwrap();
        let mut saved = Files::load(&path).unwrap();
        let active = Safety::from_file(&saved.shared);
        assert!(active.early_navigation && active.visual_recall && active != safety);
        assert!(!active.early_scroll && !active.speech_prefetch);
        assert!(saved.draft() == merged);
        assert!(fs::read_to_string(&path).unwrap().contains("# keep"));

        let mut keyboard = edited.clone();
        keyboard.speech_language = "off".into();
        let edits = keyboard.shared_edits(&old).unwrap();
        assert!(edits.iter().any(|(k, _)| *k == "gateway.visual_recall"));
        assert!(edits.iter().all(|(k, _)| *k != "gateway.early_navigation"));
        for (connection, model) in [
            (Connection::Mock, MAGPIE_MODEL),
            (Connection::Direct, "other"),
        ] {
            let mut hidden = edited.clone();
            hidden.connection = connection;
            hidden.api_model = model.into();
            assert!(
                hidden
                    .shared_edits(&old)
                    .unwrap()
                    .iter()
                    .all(|(k, _)| !matches!(
                        *k,
                        "gateway.early_navigation" | "gateway.visual_recall"
                    ))
            );
        }
        merged.magpie_keyboard();
        assert!(
            !merged.mic
                && !merged.speaker
                && !merged.live
                && !merged.early_navigation
                && !merged.visual_recall
        );
        assert_eq!(merged.speech_language, "off");
        saved.save(&merged).unwrap();
        assert!(Files::load(&path).unwrap().draft() == merged);
        assert!(!dir.path().join("app.toml").exists());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn early_scroll_is_independent_and_safety_changes_invalidate_consent() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("kotodama.toml");
        let direct = "[client]\nscreen='native'\nmic=true\nlive=true\n[gateway]\nmodel='direct'\napi_model='route/GLM-5.3-Flash'\nspeech_language='zh-CN'\n# keep\n";
        fs::write(&path, direct).unwrap();
        let mut files = Files::load(&path).unwrap();
        let before = files.draft();
        let safety = Safety::from_file(&files.shared);
        assert!(!before.early_scroll && !before.speech_prefetch);
        assert!(before.offers_early_scroll());
        let mut d = before.clone();
        d.early_scroll = true;
        let edits = d.shared_edits(&before).unwrap();
        assert_eq!(edits.len(), 1);
        assert_eq!(edits[0].0, "gateway.early_scroll");
        fs::write(&path, format!("{direct}budget_minutes=11\n")).unwrap();
        assert!(matches!(files.save(&d), Err(Error::Conflict)));
        let mut current = Files::load(&path).unwrap();
        let mut merged = current.draft();
        merged.merge(&before, d.clone());
        current.save(&merged).unwrap();
        let mut saved = Files::load(&path).unwrap();
        assert!(saved.draft().early_scroll && !saved.draft().speech_prefetch);
        let enabled = Safety::from_file(&saved.shared);
        assert!(safety != enabled);
        assert!(enabled.early_scroll_notice().is_some());
        assert!(fs::read_to_string(&path).unwrap().contains("# keep"));
        for (connection, model, language) in [
            (Connection::Mock, "glm-5.3-flash", "zh-CN"),
            (Connection::Direct, "glm-5.3-flash", "off"),
            (Connection::Direct, "not-glm-5.3-flash", "zh-CN"),
        ] {
            let mut hidden = d.clone();
            hidden.connection = connection;
            hidden.api_model = model.into();
            hidden.speech_language = language.into();
            assert!(!hidden.offers_early_scroll());
            assert!(
                hidden
                    .shared_edits(&before)
                    .unwrap()
                    .iter()
                    .all(|(k, _)| *k != "gateway.early_scroll")
            );
        }
        merged.early_scroll = false;
        merged.speech_prefetch = true;
        saved.save(&merged).unwrap();
        assert!(!saved.draft().early_scroll && saved.draft().speech_prefetch);
        assert!(
            Safety::from_file(&saved.shared)
                .early_scroll_notice()
                .is_none()
        );
    }

    #[test]
    fn global_voice_is_saved_separately_without_overwriting_the_keyboard() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("kotodama.toml");
        let app = dir.path().join("app.toml");
        fs::write(&app, "hotkey='Ctrl+K' # unchanged\nmic_hotkey='mod+d'\n").unwrap();
        let mut files = Files::load(&path).unwrap();
        let old = files.draft();
        assert!(old.voice_hotkey.is_empty());
        let mut d = old.clone();
        d.voice_hotkey = "Ctrl+Option+M".into();
        assert_eq!(d.app_edits(&old).len(), 1);
        files.save(&d).unwrap();
        assert_eq!(
            Files::load(&path).unwrap().draft().voice_hotkey,
            d.voice_hotkey
        );
        let text = fs::read_to_string(&app).unwrap();
        assert!(text.contains("hotkey='Ctrl+K' # unchanged\nmic_hotkey='mod+d'\n"));
        assert!(!path.exists());
        files.save(&old).unwrap();
        assert!(Files::load(&path).unwrap().draft().voice_hotkey.is_empty());
    }
}
