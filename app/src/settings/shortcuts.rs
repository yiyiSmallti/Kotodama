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

    pub(super) fn voice_issue(&self, local: MicKey) -> Option<&'static str> {
        if self.voice.is_empty() {
            return None;
        }
        if same_key(&self.typing, &self.voice) {
            return Some("与快捷输入冲突，请换一个语音组合。");
        }
        if local.conflicts(&self.voice) {
            return Some("与窗口内切麦键冲突，请换一个组合。");
        }
        let Ok(key) = Shortcut::parse(&self.voice, true) else {
            return Some("无法识别这个组合，请用 + 连接修饰键和按键。");
        };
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
                let (next, _) = self.acquire(ui, requested, None).await;
                self.finish_keys(ui, next, true);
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
        mut next: Bindings,
        before: Option<&Bindings>,
    ) -> (Bindings, bool) {
        let old = self.active.get();
        let mut ok = true;
        let issue = next.voice_issue(ui.prefs.mic_key.get());
        if before.is_some_and(|saved| saved.typing == next.typing) {
            next.typing.clone_from(&old.typing);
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
        if let Some(reason) = issue.or_else(|| next.voice_issue(ui.prefs.mic_key.get())) {
            self.voice_error.set(Some(reason.into()));
            next.voice.clear();
            ok = false;
        } else if before.is_some_and(|saved| saved.voice == next.voice) {
            next.voice.clone_from(&old.voice);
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

    pub(super) fn finish_keys(self, ui: Ui, next: Bindings, ok: bool) {
        let mut active = self.active.get();
        for key in active.finish(next, ok) {
            desktop::unregister_global_shortcut(&key);
        }
        if ok {
            if self.active.get() != active {
                ui.forget_standby();
            }
            ui.shortcut_failed.set(
                (self.key_error.get().is_some() && active.typing.is_empty())
                    || (self.voice_error.get().is_some() && active.voice.is_empty()),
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
    use nsh_core::desktop::DesktopCommand;
    use nsh_core::element::{Environment, Root};
    use nsh_core::platform::Os;
    use nsh_core::{
        ApproxTextEngine, Command, Core, EventKind, EventPayload, MountBatch, MountItem, NodeId,
        PayloadValue, ROOT_ID,
    };

    #[component]
    fn Host() -> impl IntoElement {
        let ui = Ui::fixture();
        std::fs::write(ui.config.get(), "[client]\nmic=true\nlive=true\n[gateway]\nmodel='direct'\napi_model='glm/glm-5.3-flash'\nspeech_language='zh-CN'\nearly_scroll=true\n").unwrap();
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

    #[test]
    fn rejected_voice_registration_keeps_the_keyboard_active() {
        let mut core = Core::new(ApproxTextEngine, size(px(520.), px(840.)));
        core.set_environment(Environment {
            os: Os::MacOs,
            ..Default::default()
        });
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
        let mut core = Core::new(ApproxTextEngine, size(px(520.), px(840.)));
        core.set_environment(Environment {
            os: Os::MacOs,
            ..Default::default()
        });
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
