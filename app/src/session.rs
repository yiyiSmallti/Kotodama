//! The commands behind the menu and both windows.

use std::env;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use kotodama_app_core::settings::{self, AppSettings, Overlay, Preferences, Screen, Settings};
use kotodama_app_core::{Command, Mode, Programs, Session, State, Status};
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

#[derive(Clone, Default, PartialEq)]
pub struct Safety {
    pub live: bool,
    pub screen: bool,
    pub mic: bool,
    pub allow_all: bool,
    /// The island should be there to ask.
    pub island: bool,
    pub remote: Option<String>,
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
            .then(|| destination(&file.gateway().model));
        Self {
            live: file.client().live,
            mic: file.client().mic && file.client().audio_file.is_none(),
            screen: file.client().screen == Screen::Native,
            allow_all: file.gateway().unsafe_allow_all,
            island: cfg!(any(target_os = "macos", windows))
                && file.client().screen == Screen::Native
                && file.client().overlay != Overlay::Off,
            remote,
        }
    }

    fn mode(&self, confirmed: bool) -> Option<Mode> {
        if !confirmed && (self.live || self.screen || self.remote.is_some()) {
            None
        } else if self.live {
            Some(Mode::Live)
        } else {
            Some(Mode::DryRun)
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
pub enum Start {
    Session,
    Send(Editor),
}

impl Start {
    /// Whose window asks for the confirmation.
    pub fn editor(self) -> Editor {
        match self {
            Self::Session => Editor::Quick,
            Self::Send(editor) => editor,
        }
    }
}

#[derive(Clone, PartialEq)]
struct Pending {
    editor: Editor,
    text: String,
    sent: u64,
    retry: usize,
}

#[derive(Debug, PartialEq)]
enum Delivery {
    Waiting,
    Clear,
    Edited,
    Interrupted,
}

impl Pending {
    fn delivery(&self, sent: u64, retry: usize, status: Status, draft: &str) -> Delivery {
        let stopped = matches!(status, Status::Failed | Status::NotRunning);
        // The worker resets its retry count after a minute of stable service.
        let reconnecting = status == Status::Starting && retry > 0;
        if sent != self.sent {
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
    pub prefs: Stored<Preferences>,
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
    pub uninvited: Stored<bool>,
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
        let prefs = AppSettings::load(&config);
        let error = signal(None);
        if !matches!(&prefs, Ok(p) if p.error().is_none()) {
            error.set(Some("无法读取 app.toml，暂用默认设置".into()));
        }
        let safety = Safety::load(&config).unwrap_or_else(|e| {
            error.set(Some(format!("配置有误 · {e}")));
            Safety::default()
        });
        let state = signal_with(session.snapshot(), SignalEquals::Never);
        let starting = signal(None);
        let prefs = prefs.map(|p| p.preferences().clone()).unwrap_or_default();
        let ui = Self {
            session: stored(session),
            config: stored(config),
            settings: Form::new(),
            restart_needed: signal(false),
            restarting: stored(false),
            relaunch: stored(false),
            visible: signal(prefs.show_in_capture),
            prefs: stored(prefs),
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
            uninvited: stored(false),
            pending: signal(None),
            starting,
            ending: signal(false),
            quitting: stored(false),
        };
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

    pub fn draft(self, editor: Editor) -> Signal<String> {
        match editor {
            Editor::Main => self.main,
            Editor::Quick => self.quick,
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
        if self.state.with(|old| Arc::ptr_eq(old, &s)) {
            return;
        }
        self.starting.set(None);
        self.state.set(s.clone());
        let stopped = matches!(s.status(), Status::Failed | Status::NotRunning);
        if let Some(p) = self.pending.get() {
            let draft = self.draft(p.editor);
            match draft.with(|text| p.delivery(s.sent, s.retry, s.status(), text)) {
                Delivery::Waiting => return,
                Delivery::Interrupted => self.error.set(Some("消息未发送，已保留草稿".into())),
                Delivery::Edited => {}
                Delivery::Clear => {
                    draft.set(String::new());
                    if p.editor == Editor::Quick {
                        self.close_quick();
                    }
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
                self.start(Start::Session, false);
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

    pub fn toggle(self) {
        if self.controls.get().running {
            self.end();
        } else {
            self.start(Start::Session, false);
        }
    }

    pub fn start(self, request: Start, confirmed: bool) {
        if self.ending.get() || self.starting.get().is_some() || self.quitting.get() {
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
            Start::Session if controls.running => return,
            Start::Session => None,
            Start::Send(editor) => {
                let text = self.draft(editor).get();
                if self.pending.with(Option::is_some) || !controls.can_send(&text, false) {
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
            let approved =
                confirmed && self.confirm.get() == Some(request) && safety == self.safety.get();
            self.safety.set(safety.clone());
            if let Err(message) = permissions::check(&safety) {
                self.confirm.set(None);
                self.error.set(Some(message.into()));
                self.blocked.set(true);
                editor::show(self, Page::Permissions);
                return;
            }
            let Some(mode) = safety.mode(approved) else {
                self.confirm.set(Some(request));
                if request.editor() == Editor::Quick {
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
            self.pending.set(Some(Pending {
                editor,
                text: text.clone(),
                sent: s.sent,
                retry: if controls.running { s.retry } else { 0 },
            }));
            session.send(Command::Say { text });
        }
    }

    fn end(self) {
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

    pub fn mic(self) {
        let session = self.session.get();
        let s = session.snapshot();
        if s.mic_available && !self.ending.get() {
            session.send(Command::Listen { on: !s.mic_on });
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
    fn clear_only_the_draft_that_reached_the_client() {
        let pending = Pending {
            editor: Editor::Quick,
            text: "好".into(),
            sent: 2,
            retry: 0,
        };
        use Status::{Failed, Idle, Starting};
        assert_eq!(pending.delivery(2, 0, Starting, "好"), Delivery::Waiting);
        assert_eq!(pending.delivery(2, 1, Idle, "好"), Delivery::Interrupted);
        assert_eq!(pending.delivery(2, 0, Failed, "好"), Delivery::Interrupted);
        assert_eq!(pending.delivery(3, 0, Idle, "好"), Delivery::Clear);
        assert_eq!(pending.delivery(3, 0, Idle, "好的"), Delivery::Edited);
        let pending = Pending {
            retry: 1,
            ..pending
        };
        assert_eq!(pending.delivery(2, 1, Idle, "好"), Delivery::Waiting);
        assert_eq!(
            pending.delivery(2, 1, Starting, "好"),
            Delivery::Interrupted
        );
    }
}
