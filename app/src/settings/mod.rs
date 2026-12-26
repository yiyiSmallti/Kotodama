//! Keep the two files the user read until a save or an explicit reload.

mod pages;

use std::path::Path;

use kotodama_app_core::settings::{
    AppSettings, Error, Mouse, Overlay, Screen, Settings, Value, remote_model,
};
use nsh_core::desktop::Shortcut;
use nsh_core::element::desktop;
use nsh_core::prelude::*;

use crate::session::{Safety, Ui};

#[derive(Clone, Copy, Default, PartialEq)]
pub enum Page {
    #[default]
    General,
    Model,
    Devices,
    Control,
    Permissions,
    Advanced,
}

#[derive(Clone, Copy, PartialEq)]
enum Warning {
    Live,
    KillSwitch,
}

#[derive(Clone, Default, PartialEq)]
struct Draft {
    hotkey: String,
    show_input: bool,
    overlay: Overlay,
    border: f32,
    glide: bool,
    reduce_motion: bool,
    model: String,
    screen: Screen,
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
        let old = self.draft();
        let shared = next.shared_edits(&old);
        let app = next.app_edits(&old);
        if !shared.is_empty() {
            if !app.is_empty() {
                self.app.check()?;
            }
            self.shared.save(&shared)?;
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
        Draft {
            hotkey: p.hotkey.clone(),
            show_input: p.show_input,
            overlay: c.overlay,
            border: c.look.border,
            glide: c.look.glide,
            reduce_motion: c.look.reduce_motion,
            model: g.model.clone(),
            screen: c.screen,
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

impl Draft {
    fn invalid(&self) -> Option<Page> {
        if remote_model(&self.model).is_err() {
            Some(Page::Model)
        } else if self.overlay == Overlay::On && self.screen == Screen::Synthetic {
            Some(Page::General)
        } else {
            None
        }
    }

    fn shared_edits(&self, old: &Self) -> Edits {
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
        if self.mouse != old.mouse {
            edits.push(("client.mouse", mouse.into()));
        }
        if self.border != old.border {
            edits.push(("client.look.border", f64::from(self.border).into()));
        }
        if self.model != old.model {
            edits.push(("gateway.model", self.model.clone().into()));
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
            ("client.live", old.live, self.live),
            ("client.kill_switch", old.kill_switch, self.kill_switch),
        ] {
            if before != after {
                edits.push((key, after.into()));
            }
        }
        edits
    }

    fn app_edits(&self, old: &Self) -> Edits {
        let mut edits = Vec::new();
        if self.hotkey != old.hotkey {
            edits.push(("hotkey", self.hotkey.clone().into()));
        }
        if self.show_input != old.show_input {
            edits.push(("show_input", self.show_input.into()));
        }
        edits
    }

    // Reload brings in external changes without silently discarding pending edits.
    fn merge(&mut self, old: &Self, edited: Self) {
        macro_rules! keep {
            ($($field:ident),*) => {
                $(if old.$field != edited.$field { self.$field = edited.$field; })*
            };
        }
        keep!(
            hotkey,
            show_input,
            overlay,
            border,
            glide,
            reduce_motion,
            model,
            screen,
            mic,
            speaker,
            barge_in,
            live,
            mouse,
            kill_switch
        );
    }
}

#[derive(Clone, Copy)]
pub struct Form {
    owner: Owner,
    page: Signal<Page>,
    files: Stored<Option<Files>>,
    saved: Signal<Draft>,
    draft: Signal<Draft>,
    broken: Signal<Option<(bool, String)>>,
    message: Signal<Option<String>>,
    warning: Signal<Option<Warning>>,
    busy: Signal<bool>,
    login: Signal<Option<bool>>,
    active: Stored<String>,
    key_error: Signal<Option<String>>,
}

impl Form {
    pub fn new() -> Self {
        Self {
            owner: Owner::current(),
            page: signal(Page::General),
            files: stored(None),
            saved: signal(Draft::default()),
            draft: signal(Draft::default()),
            broken: signal(None),
            message: signal(None),
            warning: signal(None),
            busy: signal(false),
            login: signal(None),
            active: stored(String::new()),
            key_error: signal(None),
        }
    }

    fn audio_file(self) -> bool {
        self.files.with(|files| {
            files
                .as_ref()
                .is_some_and(|x| x.shared.client().audio_file.is_some())
        })
    }

    fn dirty(self) -> bool {
        self.draft.with(|d| self.saved.with(|s| s != d))
    }

    /// Takes effect at once, and stays if the file can be written.
    pub fn show_in_capture(self, ui: Ui, on: bool) {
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
        if self.busy.get() && self.files.with(|f| f.is_some()) || !reload && self.dirty() {
            return;
        }
        let files = match Files::load(&ui.config.get()) {
            Ok(files) => files,
            Err(e) => {
                self.broken.set(Some(e));
                return;
            }
        };
        let mut next = files.draft();
        let saved = next.clone();
        next.merge(&self.saved.get(), self.draft.get());
        let key = saved.hotkey.clone();
        self.broken.set(None);
        self.message.set(None);
        self.warning.set(None);
        self.saved.set(saved);
        self.draft.set(next);
        ui.visible.set(files.app.preferences().show_in_capture);
        ui.prefs.replace(files.app.preferences().clone());
        ui.safety.set(Safety::from_file(&files.shared));
        ui.confirm.set(None);
        if reload && ui.controls.get().running {
            ui.restart_needed.set(true);
        }
        self.files.replace(Some(files));
        if reload {
            ui.blocked.set(false);
            ui.error.set(None);
        }
        if !self.busy.get() && (reload || !same_key(&self.active.get(), &key)) {
            self.register(ui, key);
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

    // Register under the app owner so closing this window never releases the key.
    pub fn register(self, ui: Ui, key: String) {
        self.busy.set(true);
        self.owner.run(|| {
            spawn(async move {
                let ok = self.try_key(ui, &key).await;
                self.finish_key(ui, key, ok);
                self.busy.set(false);
            })
        });
    }

    async fn try_key(self, ui: Ui, key: &str) -> bool {
        self.key_error.set(None);
        let old = self.active.get();
        if key.is_empty()
            || same_key(&old, key)
            || desktop::register_global_shortcut(key, move || crate::quick(ui)).await
        {
            return true;
        }
        ui.shortcut_failed.set(old.is_empty());
        self.key_error.set(Some(if old.is_empty() {
            "快捷键不可用，请换一个组合。".into()
        } else {
            "快捷键不可用，原快捷键仍然有效。".into()
        }));
        false
    }

    fn finish_key(self, ui: Ui, key: String, ok: bool) {
        self.active.with(|active| {
            if let Some(release) = finish_binding(active, key, ok) {
                desktop::unregister_global_shortcut(&release);
            }
        });
        if ok {
            ui.shortcut_failed.set(false);
        }
    }

    fn can_save(self) -> bool {
        self.dirty()
            && self.broken.get().is_none()
            && !self.busy.get()
            && self.warning.get().is_none()
    }

    fn save(self, ui: Ui) {
        if !self.can_save() {
            return;
        }
        let d = self.draft.get();
        if let Some(page) = d.invalid() {
            self.page.set(page);
            return;
        }
        self.message.set(None);
        self.busy.set(true);
        self.owner.run(|| {
            spawn(async move {
                let before = self.saved.get();
                let change_key = d.hotkey != before.hotkey;
                let registered = !change_key || self.try_key(ui, &d.hotkey).await;
                let mut ok = false;
                if registered {
                    let (result, saved) = self.files.with(|files| {
                        let files = files.as_mut().unwrap();
                        let result = files.save(&d);
                        ui.safety.set(Safety::from_file(&files.shared));
                        ui.prefs.replace(files.app.preferences().clone());
                        (result, files.draft())
                    });
                    // Each file is atomic. If the second failed, keep its edits pending.
                    if !saved.shared_edits(&before).is_empty() {
                        ui.confirm.set(None);
                        ui.restart_needed.set(ui.controls.get().running);
                    }
                    self.saved.set(saved);
                    ok = result.is_ok();
                    self.message.set(result.err().map(|e| describe(&e)));
                } else {
                    self.page.set(Page::General);
                }
                if change_key {
                    self.finish_key(ui, d.hotkey, ok);
                }
                self.busy.set(false);
            })
        });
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

pub fn show(ui: Ui, page: Page) {
    let f = ui.settings;
    f.page.set(page);
    f.warning.set(None);
    f.load(ui, false);
    desktop::open_window(
        desktop::window()
            .id("settings")
            .title("Kotodama · 设置")
            .default_size(size(px(680.), px(560.)))
            .attributes(crate::frame((640., 480.)))
            .attributes(move || crate::capture(ui.visible.get()))
            .on_open_change(move |_| f.warning.set(None))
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
        assert!(old.app_edits(&old).is_empty() && old.shared_edits(&old).is_empty());
        let mut next = old.clone();
        next.show_input = false;
        next.glide = false;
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
    fn a_conflict_keeps_the_edit_and_reload_keeps_external_changes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("kotodama.toml");
        let mut files = Files::load(&path).unwrap();
        let old = files.draft();
        let mut edited = old.clone();
        edited.model = "ws://localhost:8732".into();
        edited.hotkey = "Ctrl+Shift+K".into();
        let external = "[client]\nmic=true\n# external\n";
        fs::write(&path, external).unwrap();
        let err = files.shared.save(&edited.shared_edits(&old)).unwrap_err();
        assert!(describe(&err).contains("文件已被别处修改"));
        assert_eq!(fs::read_to_string(&path).unwrap(), external);
        let mut now = Files::load(&path).unwrap().draft();
        now.merge(&old, edited);
        assert!(now.mic);
        assert_eq!(now.model, "ws://localhost:8732");
        assert_eq!(now.hotkey, "Ctrl+Shift+K");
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
        ] {
            let d = Draft {
                model: address.into(),
                ..Default::default()
            };
            assert!(d.invalid() == Some(Page::Model));
        }
        let d = Draft {
            model: "mock".into(),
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
