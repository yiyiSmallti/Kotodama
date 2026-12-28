//! Register by physical shortcut and choose its role only after Save succeeds.
//! Re-registering an alias in NSH would replace the previous handler immediately.
use super::*;
use crate::session::MicKey;
use nsh_core::desktop::Key;

#[derive(Clone, Debug, Default, PartialEq)]
pub(super) struct Bindings {
    pub typing: String,
    pub voice: String,
}

#[derive(Debug, PartialEq)]
enum Role {
    Typing,
    Voice,
}

// Global shortcuts are exclusive on macOS. Compare parsed keys so aliases
// cannot steal window commands, while e.g. Ctrl+Option+F remains available.
fn reserved(key: &Shortcut) -> Option<&'static str> {
    let apple = cfg!(target_os = "macos");
    if (key.meta, key.ctrl, key.alt) != (apple, !apple, false) {
        return None;
    }
    match (key.shift, key.key) {
        (false, Key::Char('f')) => Some("与「查找」快捷键冲突，请换一个组合。"),
        (false, Key::Char('s')) => Some("与「保存」快捷键冲突，请换一个组合。"),
        (false, Key::Char('q' | 'w')) => Some("与退出或关闭窗口快捷键冲突，请换一个组合。"),
        (false, Key::Char('a' | 'c' | 'v' | 'x' | 'y' | 'z')) | (true, Key::Char('z')) => {
            Some("与文本编辑快捷键冲突，请换一个组合。")
        }
        _ => None,
    }
}

impl Bindings {
    pub(super) fn new(typing: String, voice: String) -> Self {
        Self {
            typing,
            voice: if cfg!(target_os = "macos") {
                voice
            } else {
                String::new()
            },
        }
    }

    fn role(&self, key: &str) -> Option<Role> {
        if key.is_empty() {
            None
        } else if same_key(key, &self.typing) {
            Some(Role::Typing)
        } else if same_key(key, &self.voice) {
            Some(Role::Voice)
        } else {
            None
        }
    }

    pub(super) fn typing_issue(&self) -> Option<&'static str> {
        if self.typing.is_empty() {
            return None;
        }
        match Shortcut::parse(&self.typing, cfg!(target_os = "macos")) {
            Ok(key) => reserved(&key),
            Err(_) => Some("无法识别快捷输入组合，请用 + 连接修饰键和按键。"),
        }
    }

    pub(super) fn overlap(&self) -> bool {
        !self.voice.is_empty() && same_key(&self.typing, &self.voice)
    }

    pub(super) fn voice_issue(&self, local: MicKey) -> Option<&'static str> {
        if self.voice.is_empty() {
            return None;
        }
        if self.overlap() {
            return Some("与快捷输入冲突，请换一个语音组合。");
        }
        if local.conflicts(&self.voice) {
            return Some("与窗口内切麦键冲突，请换一个组合。");
        }
        let Ok(key) = Shortcut::parse(&self.voice, true) else {
            return Some("无法识别这个组合，请用 + 连接修饰键和按键。");
        };
        if let Some(reason) = reserved(&key) {
            return Some(reason);
        }
        // Never intercept ordinary typing, Return, Escape, the input-source
        // switch or the editor's common shortcuts as a global microphone key.
        let command = key.meta || key.ctrl;
        if !command
            || !matches!(key.key, Key::Char(_) | Key::F(_))
            || (!key.alt
                && !(key.meta && key.ctrl)
                && (key.edits_text() || matches!(key.key, Key::Char('s' | 'q' | 'w'))))
        {
            return Some("请用 Ctrl 或 Command 搭配字母或功能键，避开编辑和输入法按键。");
        }
        None
    }

    // A failed save releases only newly acquired keys. On a swap both
    // registrations stay alive and the dispatch table changes atomically.
    fn finish(&mut self, next: Self, ok: bool) -> Vec<String> {
        let unused = [
            finish_binding(&mut self.typing, next.typing, ok),
            finish_binding(&mut self.voice, next.voice, ok),
        ];
        unused
            .into_iter()
            .flatten()
            .filter(|key| self.role(key).is_none())
            .collect()
    }
}

impl Draft {
    pub(super) fn bindings(&self) -> Bindings {
        Bindings::new(self.hotkey.clone(), self.voice_hotkey.clone())
    }
}

impl Form {
    pub fn typing_label(self) -> Option<String> {
        self.active.with(|keys| {
            Shortcut::parse(&keys.typing, cfg!(target_os = "macos"))
                .ok()
                .map(|key| key.label_for(nsh_core::element::os()))
        })
    }

    pub fn voice_label(self) -> Option<String> {
        self.active.with(|keys| {
            Shortcut::parse(&keys.voice, true)
                .ok()
                .map(|key| key.label_for(nsh_core::platform::Os::MacOs))
        })
    }

    pub fn register(self, ui: Ui, typing: String, voice: String) {
        let requested = Bindings::new(typing, voice);
        self.busy.set(true);
        self.owner.run(|| {
            spawn(async move {
                // Cold start and explicit reload are independent: a bad
                // voice entry never prevents typing, and vice versa.
                let (next, _) = self.acquire(ui, &requested, None).await;
                self.finish_keys(ui, &requested, next, true);
                self.busy.set(false);
            })
        });
    }

    async fn register_key(self, ui: Ui, key: &str) -> bool {
        if key.is_empty() || self.active.with(|old| old.role(key).is_some()) {
            return true;
        }
        let pressed = key.to_owned();
        desktop::register_global_shortcut(key, move || {
            match self.active.with(|keys| keys.role(&pressed)) {
                Some(Role::Typing) => crate::quick_shortcut(ui),
                Some(Role::Voice) => ui.voice_shortcut(),
                None => {} // staged but not saved, or already released
            }
        })
        .await
    }

    pub(super) async fn acquire(
        self,
        ui: Ui,
        requested: &Bindings,
        before: Option<&Bindings>,
    ) -> (Bindings, bool) {
        let mut next = requested.clone();
        let old = self.active.get();
        let mut ok = true;
        let issue = next.voice_issue(ui.prefs.mic_key.get());
        if before.is_some_and(|saved| saved.typing == next.typing) {
            next.typing.clone_from(&old.typing);
        } else if let Some(reason) = next.typing_issue() {
            self.key_error.set(Some(reason.into()));
            next.typing.clone_from(&old.typing);
            ok = false;
        } else {
            self.key_error.set(None);
            if !self.register_key(ui, &next.typing).await {
                self.key_error.set(Some(if old.typing.is_empty() {
                    "快捷输入不可用，请换一个组合。".into()
                } else {
                    "快捷输入不可用，原快捷键仍然有效。".into()
                }));
                next.typing.clone_from(&old.typing);
                ok = false;
            }
        }
        // A disabled legacy binding must not block fixing the other key.
        // Always check for collisions with a fallback typing registration.
        if before.is_some_and(|saved| saved.voice == next.voice) && !next.overlap() {
            next.voice.clone_from(&old.voice);
        } else if let Some(reason) = issue.or_else(|| next.voice_issue(ui.prefs.mic_key.get())) {
            self.voice_error.set(Some(reason.into()));
            next.voice.clear();
            ok = false;
        } else {
            self.voice_error.set(None);
            if !self.register_key(ui, &next.voice).await {
                self.voice_error
                    .set(Some(if before.is_some() && !old.voice.is_empty() {
                        "语音快捷键不可用，原组合仍然有效。".into()
                    } else {
                        "语音快捷键不可用，请换一个组合。".into()
                    }));
                // On an external reload never leave an old, unadvertised
                // key armed for voice. A failed Save rolls both keys back.
                next.voice.clear();
                ok = false;
            }
        }
        (next, ok)
    }

    pub(super) fn finish_keys(self, ui: Ui, requested: &Bindings, next: Bindings, ok: bool) {
        let mut active = self.active.get();
        for key in active.finish(next, ok) {
            desktop::unregister_global_shortcut(&key);
        }
        if ok {
            if self.active.get() != active {
                ui.forget_standby();
            }
            // Editing a field clears its inline error. Only the actual
            // registrations tell us whether a legacy conflict is resolved.
            ui.shortcut_failed.set(
                !same_key(&requested.typing, &active.typing)
                    || !same_key(&requested.voice, &active.voice),
            );
        }
        self.active.set(active);
    }
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::*;

    fn pair(typing: &str, voice: &str) -> Bindings {
        Bindings::new(typing.into(), voice.into())
    }

    #[test]
    fn both_global_roles_respect_window_shortcuts_and_their_aliases() {
        for (key, command) in [
            ("mod+f", "查找"),
            ("CommandOrControl+F", "查找"),
            ("META+f", "查找"),
            ("CMD+S", "保存"),
            ("super+s", "保存"),
            ("command+w", "关闭"),
            ("mod+q", "退出"),
            ("cmd+c", "编辑"),
            ("shift+cmd+z", "编辑"),
        ] {
            assert!(
                pair(key, "").typing_issue().unwrap().contains(command),
                "{key}"
            );
            assert!(
                pair("", key)
                    .voice_issue(MicKey::Standard)
                    .unwrap()
                    .contains(command),
                "{key}"
            );
        }
        for key in [
            "",
            "ctrl+option+f",
            "Ctrl+F",
            "cmd+shift+f",
            "option+ctrl+s",
            "cmd+ctrl+f",
        ] {
            assert!(pair(key, "").typing_issue().is_none(), "{key}");
            assert!(
                pair("", key).voice_issue(MicKey::Standard).is_none(),
                "{key}"
            );
        }
    }

    #[test]
    fn voice_key_is_opt_in_and_leaves_text_ime_and_local_keys_alone() {
        let input = "Ctrl+Option+K";
        for bad in [
            "k",
            "shift+m",
            "option+x",
            "mod+s",
            "ctrl+space",
            "cmd+escape",
            "ctrl+return",
            "Ctrl+not-a-key",
            "CTRL+ctrl+M",
            "alt+control+k",
            "CommandOrControl+D",
        ] {
            assert!(
                pair(input, bad).voice_issue(MicKey::Standard).is_some(),
                "{bad}"
            );
        }
        assert!(pair(input, "mod+d").voice_issue(MicKey::Shift).is_none());
        assert!(
            pair(input, "SHIFT+CMD+D")
                .voice_issue(MicKey::Shift)
                .is_some()
        );
        for good in [
            "",
            "Ctrl+Option+M",
            "option+ctrl+v",
            "ctrl+shift+m",
            "cmd+shift+k",
        ] {
            assert!(
                pair(input, good).voice_issue(MicKey::Standard).is_none(),
                "{good}"
            );
        }
        assert_eq!(pair(input, "control+alt+k").role(input), Some(Role::Typing));
        assert_eq!(pair(input, "").role(""), None);
    }

    #[test]
    fn a_failed_write_or_swapped_alias_never_unregisters_a_live_key() {
        let mut active = pair("Ctrl+Option+K", "Ctrl+Option+M");
        let original = active.clone();
        let swapped = pair("Alt+Control+M", "alt+ctrl+k");
        assert!(active.finish(swapped.clone(), false).is_empty());
        assert_eq!(active, original);
        assert!(active.finish(swapped.clone(), true).is_empty());
        assert_eq!(active.role("Ctrl+Option+K"), Some(Role::Voice));
        assert_eq!(active.role("Ctrl+Option+M"), Some(Role::Typing));
        assert_eq!(
            active.finish(pair("Ctrl+X", "ctrl+alt+m"), false),
            ["Ctrl+X"]
        );
        assert_eq!(active, swapped);
        assert_eq!(active.finish(pair("Ctrl+Alt+M", ""), true), ["alt+ctrl+k"]);
        assert_eq!(active.role("ctrl+option+k"), None);
        assert_eq!(active.role("ctrl+alt+m"), Some(Role::Typing));
    }
}

#[cfg(all(test, target_os = "macos"))]
mod events {
    use super::*;
    use crate::session::Editor;
    use nsh_core::desktop::{DesktopCommand, Display, DisplayId};
    use nsh_core::element::{Environment, Root};
    use nsh_core::platform::Os;
    use nsh_core::{
        ApproxTextEngine, Command, Core, EventKind, EventPayload, MountBatch, MountItem, NodeId,
        PayloadValue, ROOT_ID,
    };

    #[component]
    fn Host() -> impl IntoElement {
        let ui = Ui::fixture();
        std::fs::write(ui.config.get(), "[client]\nscreen='native'\nmic=true\nlive=true\n[gateway]\nmodel='direct'\napi_model='glm/glm-5.3-flash'\nspeech_language='zh-CN'\nearly_scroll=true\n").unwrap();
        ui.draft(Editor::Main).set("主草稿".into());
        ui.draft(Editor::Quick).set("快捷草稿".into());
        ui.settings
            .register(ui, "Ctrl+Option+K".into(), "Ctrl+Option+M".into());
        let inspect = signal(0);
        view()
            .child(crate::views::main(ui))
            .child(
                crate::views::press(move || inspect.update(|v| *v += 1))
                    .accessibility_label("检查状态"),
            )
            .child(text(move || {
                format!(
                    "{} {} {:?} running={} open={} {} {}",
                    inspect.get(),
                    ui.settings.voice_label().is_some(),
                    ui.confirm.get(),
                    ui.controls.get().running,
                    ui.popup.get().is_some(),
                    ui.draft(Editor::Main).get(),
                    ui.draft(Editor::Quick).get()
                )
            }))
    }

    fn event(core: &mut Core<ApproxTextEngine>, id: u32, registered: Option<bool>) {
        let mut fields = vec![("id", PayloadValue::Number(id.into()))];
        if let Some(ok) = registered {
            fields.push(("registered", PayloadValue::Bool(ok)));
        }
        assert!(core.component_event(ROOT_ID, EventKind::Menu, &EventPayload::Map(fields)));
    }

    fn pump(core: &mut Core<ApproxTextEngine>, until: impl Fn(&MountBatch) -> bool) -> MountBatch {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        loop {
            core.run_component_tasks();
            if let Some(batch) = core.commit()
                && until(&batch)
            {
                return batch;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "headless event not delivered"
            );
            std::thread::yield_now();
        }
    }

    fn registration(batch: &MountBatch) -> Option<(u32, Shortcut)> {
        batch.items.iter().find_map(|item| match item {
            MountItem::Command {
                command: Command::Desktop(command),
                ..
            } => match command.as_ref() {
                DesktopCommand::RegisterGlobalShortcut { id, shortcut } => Some((*id, *shortcut)),
                _ => None,
            },
            _ => None,
        })
    }

    fn has(batch: &MountBatch, value: &str) -> bool {
        batch
            .items
            .iter()
            .any(|item| matches!(item, MountItem::Text { text, .. } if text.text.contains(value)))
    }

    fn node(batch: &MountBatch, name: &str) -> NodeId {
        batch
            .items
            .iter()
            .find_map(|item| match item {
                MountItem::ViewProps { id, props }
                    if props.accessibility.label.as_deref() == Some(name) =>
                {
                    Some(*id)
                }
                _ => None,
            })
            .unwrap_or_else(|| panic!("missing {name}"))
    }

    fn core() -> Core<ApproxTextEngine> {
        let mut core = Core::new(ApproxTextEngine, size(px(520.), px(840.)));
        core.set_environment(Environment {
            os: Os::MacOs,
            ..Default::default()
        });
        let frame = bounds(point(px(0.), px(0.)), size(px(1440.), px(900.)));
        core.set_displays([Display::new(DisplayId(1), frame, frame, true)].into());
        core
    }

    #[component]
    fn LegacyShortcuts() -> impl IntoElement {
        const LEGACY: &str = "hotkey='mod+f'\nvoice_hotkey='CMD+S' # old\n";
        let ui = Ui::fixture();
        let f = ui.settings;
        let path = ui.config.get().with_file_name("app.toml");
        std::fs::write(&path, LEGACY).unwrap();
        f.load(ui, false);
        view()
            .child(
                crate::views::press(move || {
                    // Editing the typing field also clears an old collision message.
                    f.voice_error.set(None);
                    f.draft.update(|d| d.hotkey = "Ctrl+Option+K".into());
                    f.save(ui);
                })
                .accessibility_label("修正快捷输入"),
            )
            .child(
                crate::views::press(move || {
                    f.draft
                        .update(|d| d.voice_hotkey = "Control+Option+M".into());
                    f.save(ui);
                })
                .accessibility_label("修正语音"),
            )
            .child(
                crate::views::press(move || {
                    std::fs::write(ui.config.get().with_file_name("app.toml"), LEGACY).unwrap();
                    f.load(ui, true);
                })
                .accessibility_label("重新载入冲突组合"),
            )
            .child(text(move || {
                assert!(!ui.controls.get().running && ui.confirm.get().is_none());
                assert!(!ui.config.get().exists());
                if f.busy.get() {
                    return "等待注册".to_owned();
                }
                let app = std::fs::read_to_string(&path).unwrap();
                assert!(app.contains("# old"));
                let keys = f.active.get();
                let saved = f.saved.with(Draft::bindings);
                assert_eq!(keys.role("cmd+f"), None);
                assert_eq!(keys.role("mod+s"), None);
                if saved.typing == "mod+f" {
                    assert_eq!(app, LEGACY);
                    assert!(f.key_error.get().unwrap().contains("查找"));
                    assert!(f.voice_error.get().unwrap().contains("保存"));
                    assert!(keys.voice.is_empty());
                } else {
                    assert_eq!(keys.typing, saved.typing);
                }
                if keys.voice.is_empty() {
                    assert!(app.contains("voice_hotkey='CMD+S'"));
                } else {
                    assert_eq!(keys.voice, saved.voice);
                }
                format!(
                    "active={}/{} failed={}",
                    keys.typing,
                    keys.voice,
                    ui.shortcut_failed.get()
                )
            }))
    }

    #[test]
    fn legacy_conflicts_are_not_registered_or_rewritten_and_can_be_fixed_individually() {
        let mut core = core();
        core.mount_root(&Root::of::<LegacyShortcuts>());
        let initial = core.commit().unwrap();
        assert!(registration(&initial).is_none());
        let blocked = pump(&mut core, |b| {
            assert!(registration(b).is_none());
            has(b, "active=/ failed=true")
        });
        assert!(!has(&blocked, "failed=false"));
        for (name, expected, result) in [
            (
                "修正快捷输入",
                "Ctrl+Option+K",
                "active=Ctrl+Option+K/ failed=true",
            ),
            (
                "修正语音",
                "Ctrl+Option+M",
                "active=Ctrl+Option+K/Control+Option+M failed=false",
            ),
        ] {
            assert!(core.component_event(
                node(&initial, name),
                EventKind::Press,
                &EventPayload::None
            ));
            let (id, key) = registration(&pump(&mut core, |b| registration(b).is_some())).unwrap();
            assert_eq!(key, Shortcut::parse(expected, true).unwrap());
            event(&mut core, id, Some(true));
            pump(&mut core, |b| {
                assert!(registration(b).is_none());
                has(b, result)
            });
        }
        // On an explicit external reload, keep only the working typing
        // fallback. An unadvertised previous voice key must not stay armed.
        assert!(core.component_event(
            node(&initial, "重新载入冲突组合"),
            EventKind::Press,
            &EventPayload::None
        ));
        pump(&mut core, |b| {
            assert!(registration(b).is_none());
            has(b, "active=Ctrl+Option+K/ failed=true")
        });
    }

    #[test]
    fn rejected_voice_registration_keeps_the_keyboard_active() {
        let mut core = core();
        core.mount_root(&Root::of::<Host>());
        let initial = core.commit().unwrap();
        let inspect = node(&initial, "检查状态");
        let next =
            |core: &mut Core<_>| registration(&pump(core, |b| registration(b).is_some())).unwrap();
        let (typing, _) = registration(&initial).unwrap_or_else(|| next(&mut core));
        event(&mut core, typing, Some(true));
        let (voice, _) = next(&mut core);
        event(&mut core, voice, Some(false));
        pump(&mut core, |b| has(b, "有快捷键不可用"));
        event(&mut core, typing, None);
        assert!(core.component_event(inspect, EventKind::Press, &EventPayload::None));
        let after = core.commit().unwrap();
        assert!(has(
            &after,
            "false None running=false open=true 主草稿 快捷草稿"
        ));
    }

    // Simulate NSH's platform replies, never invoking Carbon, a TCC API,
    // a model, a native window or any helper executable.
    #[test]
    fn native_registration_dispatches_two_independent_keys_and_respects_ime_and_consent() {
        let mut core = core();
        core.mount_root(&Root::of::<Host>());
        let initial = core.commit().unwrap();
        let input = node(&initial, "消息");
        let inspect = node(&initial, "检查状态");
        let next =
            |core: &mut Core<_>| registration(&pump(core, |b| registration(b).is_some())).unwrap();
        let (typing, key) = registration(&initial).unwrap_or_else(|| next(&mut core));
        assert_eq!(key, Shortcut::parse("control+alt+k", true).unwrap());
        event(&mut core, typing, Some(true));
        let (voice, key) = next(&mut core);
        assert_ne!(typing, voice);
        assert_eq!(key, Shortcut::parse("option+ctrl+m", true).unwrap());
        event(&mut core, voice, Some(true));
        pump(&mut core, |b| has(b, "true None running=false open=false"));
        let check = |core: &mut Core<_>, expected: &str| {
            assert!(core.component_event(inspect, EventKind::Press, &EventPayload::None));
            let batch = core.commit().unwrap();
            assert!(has(&batch, expected), "expected {expected}");
            assert!(has(&batch, "主草稿 快捷草稿"));
        };
        let composition = |core: &mut Core<_>, active| {
            assert!(core.component_event(
                input,
                EventKind::CompositionChange,
                &EventPayload::Map(vec![
                    ("composing", PayloadValue::Bool(active)),
                    (
                        "text",
                        PayloadValue::Str(if active { "zu" } else { "" }.into())
                    )
                ])
            ));
        };
        composition(&mut core, true);
        event(&mut core, voice, None);
        check(&mut core, "None running=false open=false");
        composition(&mut core, false);
        event(&mut core, typing, None);
        check(&mut core, "None running=false open=true");
        event(&mut core, typing, None);
        check(&mut core, "None running=false open=false");
        for _ in 0..2 {
            event(&mut core, voice, None);
            check(&mut core, "Some(Speak(Quick)) running=false open=true");
        }
    }
}
