//! Settings-only interactions with a temporary configuration and synthetic NSH events.

use super::*;
use nsh_core::desktop::{Display, DisplayId};
use nsh_core::element::Environment;
use nsh_core::platform::Os;

fn core() -> Core<ApproxTextEngine> {
    let mut core = Core::new(ApproxTextEngine, size(px(640.), px(480.)));
    core.set_environment(Environment {
        os: Os::MacOs,
        ..Default::default()
    });
    let frame = bounds(point(px(0.), px(0.)), size(px(1440.), px(900.)));
    core.set_displays([Display::new(DisplayId(1), frame, frame, true)].into());
    core
}

fn fixture() -> Ui {
    let ui = Ui::fixture();
    ui.settings
        .active
        .set(Bindings::new(ui.prefs.get().hotkey, String::new()));
    ui
}

fn click(core: &mut Core<impl TextEngine>, batch: &MountBatch, name: &str) -> MountBatch {
    assert!(core.component_event(field_id(batch, name), EventKind::Press, &EventPayload::None));
    core.commit().unwrap()
}

#[component]
fn AdvancedSettings() -> impl IntoElement {
    let ui = fixture();
    ui.settings.load(ui, false);
    ui.settings.page.set(Page::Advanced);
    window(ui)
}

#[test]
fn frame_rates_fit_the_minimum_window_and_select_the_displayed_pair() {
    use nsh_platform_macos::CoreTextEngine;
    let mut core = Core::new(CoreTextEngine::default(), size(px(640.), px(480.)));
    core.mount_root(&Root::of::<AdvancedSettings>());
    let initial = core.commit().unwrap();
    assert!(shows(&initial, "动态 24 帧/秒 · 静止 2 帧/秒"));
    let mut right = 188.;
    let mut row_y = None;
    for (fps, idle) in [(4, 1), (8, 1), (12, 2), (24, 2), (30, 2), (60, 2)] {
        let name = format!("画面帧率上限 · {fps} 帧");
        let button = field_id(&initial, &name);
        let m = core.measure(button).unwrap();
        assert_eq!(m.page.y, *row_y.get_or_insert(m.page.y));
        assert!(m.page.x.0 >= right && m.frame.size.width.0 >= 48.);
        right = m.page.x.0 + m.frame.size.width.0;
        assert!(right <= 620. && m.page.y.0 + m.frame.size.height.0 <= 422.);
        let changed = click(&mut core, &initial, &name);
        assert!(shows(
            &changed,
            &format!("动态 {fps} 帧/秒 · 静止 {idle} 帧/秒")
        ));
        assert!(changed.items.iter().any(|item| matches!(item,
            MountItem::ViewProps { id, props } if *id == button && props.accessibility.state.selected)));
    }
}

#[component]
fn CompactModel() -> impl IntoElement {
    let ui = fixture();
    ui.settings.load(ui, false);
    ui.settings.page.set(Page::Model);
    effect(move || {
        assert!(!ui.config.get().exists() && !ui.controls.get().running);
        assert!(ui.confirm.get().is_none() && !ui.standby_enabled());
    });
    window(ui)
}

#[test]
fn compact_presets_leave_both_direct_inputs_visible_at_640_by_480() {
    use nsh_platform_macos::CoreTextEngine;
    for action in ["直连 API", "填入键盘演练设置", "一键填入演练设置"] {
        let mut core = Core::new(CoreTextEngine::default(), size(px(640.), px(480.)));
        core.mount_root(&Root::of::<CompactModel>());
        let initial = core.commit().unwrap();
        let parent = |id| {
            initial
                .items
                .iter()
                .find_map(|item| match item {
                    MountItem::Insert { parent, child, .. } if *child == id => Some(*parent),
                    _ => None,
                })
                .unwrap()
        };
        let details = field_id(&initial, "演练详情");
        let card = parent(parent(details));
        let open = |batch: &MountBatch, expanded| {
            batch.items.iter().any(|item| {
                matches!(item,
            MountItem::ViewProps { id, props } if *id == details
                && props.accessibility.state.expanded == Some(expanded))
            })
        };
        assert!(open(&initial, false));
        assert!(shows(&initial, "可能经 Magpie 转发至云端"));
        assert!(!shows(&initial, "中文听写资源"));
        let collapsed_height = core.measure(card).unwrap().frame.size.height;
        let fields = click(&mut core, &initial, action);
        let card_height = core.measure(card).unwrap().frame.size.height.0;
        let name = field_id(&fields, "模型名称");
        let api = field_id(&fields, "API 基址");
        let field = core.measure(name).unwrap();
        let base = core.measure(api).unwrap();
        assert_eq!(
            card_height, collapsed_height.0,
            "{action} moved the model fields"
        );
        assert!(card_height <= 76., "{action} card height {card_height}");
        let expected = if action == "直连 API" {
            kotodama_app_core::settings::direct_defaults().1
        } else {
            MAGPIE_MODEL
        };
        assert!(fields.items.iter().any(|item| matches!(item,
            MountItem::InputValue { id, text, .. } if *id == name && text == expected)));
        for label in [
            "填入键盘演练设置",
            "一键填入演练设置",
            "演练详情",
            "直连 API",
            "WebSocket",
            "本机识字",
            "模拟 mock",
        ] {
            let m = core.measure(field_id(&initial, label)).unwrap();
            assert!(m.page.x.0 >= 188. && m.page.x.0 + m.frame.size.width.0 <= 620.);
            assert!(m.page.y.0 >= 64. && m.page.y.0 + m.frame.size.height.0 <= field.page.y.0);
        }
        assert!(field.page.y.0 + field.frame.size.height.0 <= base.page.y.0);
        assert!(base.page.y.0 + base.frame.size.height.0 <= 422.);
        let expanded = click(&mut core, &initial, "演练详情");
        assert!(open(&expanded, true));
        for phrase in [
            "真实屏幕",
            "关闭真实操作",
            "音频留在 Mac",
            "中文听写资源",
            "不会自动授权",
            "一键待命",
        ] {
            assert!(shows(&expanded, phrase), "{phrase}");
        }
        if action == "一键填入演练设置" {
            field_id(&expanded, "使用 Ctrl+Option+M");
        }
        let collapsed = click(&mut core, &initial, "演练详情");
        assert!(open(&collapsed, false));
        assert_eq!(core.measure(card).unwrap().frame.size.height.0, card_height);
        assert_eq!(core.measure(name).unwrap().page.y, field.page.y);
    }
}

fn scroll_model(core: &mut Core<ApproxTextEngine>, batch: &MountBatch) {
    let scroll = batch
        .items
        .iter()
        .find_map(|item| match item {
            MountItem::Create {
                id,
                kind: nsh_core::ViewKind::Scroll,
                ..
            } => Some(*id),
            _ => None,
        })
        .unwrap();
    core.set_scroll_offset(scroll, point(px(0.), px(900.)), u32::MAX);
}

#[test]
fn permissions_only_offer_continuation_for_a_blocked_retry() {
    for retry in [false, true] {
        assert!(permission_guidance(false, retry).is_none());
    }
    assert_eq!(
        permission_guidance(true, true),
        Some("授权后回到任务，点『重新检查并继续』。若客户端仍缺少权限，请保留进度并重新开始。")
    );
    assert!(!permission_guidance(true, false).unwrap().contains("继续"));
}

#[component]
fn DraftDuringRelaunch() -> impl IntoElement {
    let ui = fixture();
    ui.settings.load(ui, false);
    ui.draft(crate::session::Editor::Quick)
        .set("保留草稿".into());
    effect(move || {
        assert!(!ui.ending.get());
        assert_eq!(ui.draft(crate::session::Editor::Quick).get(), "保留草稿");
    });
    relaunch_control(ui, || "权限有变化")
}

#[test]
fn relaunch_does_not_silently_discard_an_unsent_draft() {
    let mut core = core();
    core.mount_root(&Root::of::<DraftDuringRelaunch>());
    let initial = core.commit().unwrap();
    let prompt = click(&mut core, &initial, "重启 App");
    assert!(shows(&prompt, "未发送的草稿"));
    let cancelled = click(&mut core, &prompt, "取消重启");
    assert!(shows(&cancelled, "权限有变化"));
}

#[component]
fn LiveSettings() -> impl IntoElement {
    let ui = fixture();
    std::fs::write(ui.config.get(), "[client]\nscreen='native'\nlive=true\n").unwrap();
    let f = ui.settings;
    f.load(ui, false);
    f.page.set(Page::Model);
    view().flex_1().child(window(ui)).child(label(move || {
        let d = f.draft.get();
        assert!(f.saved.with(|s| s.live && s.screen == Screen::Native));
        assert!(ui.confirm.get().is_none() && !ui.controls.get().running);
        format!("native={} live={}", d.screen == Screen::Native, d.live)
    }))
}

#[test]
fn keyboard_save_returns_to_the_screen_choice_and_both_fixes_are_explicit() {
    let mut core = core();
    core.mount_root(&Root::of::<LiveSettings>());
    let model = core.commit().unwrap();
    assert!(shows(&model, "真实屏幕 · 跟随主屏幕"));
    field_id(&model, "查看权限");
    let devices = click(&mut core, &model, "核对显示器");
    assert!(shows(&devices, "会话开始后将录制所选屏幕"));
    let changed = click(&mut core, &devices, "测试画面");
    assert!(shows(&changed, "测试画面不会录制你的桌面"));
    assert!(shows(&changed, "真实操作需要真实屏幕") && shows(&changed, "native=false live=true"));
    let back = click(&mut core, &model, "模型");
    assert!(shows(&back, "测试画面 · 看不到桌面"));
    let saved = save_shortcut(&mut core, &model);
    let native = field_id(&saved, "真实屏幕");
    assert!(saved.items.iter().any(|item| matches!(item,
        MountItem::Command { id, command: Command::Focus } if *id == native)));
    assert!(shows(&saved, "真实操作需要真实屏幕"));
    assert!(shows(
        &click(&mut core, &saved, "真实屏幕"),
        "native=true live=true"
    ));
    let invalid = click(&mut core, &saved, "测试画面");
    assert!(shows(
        &click(&mut core, &invalid, "改为演练"),
        "native=false live=false"
    ));
    let control = click(&mut core, &model, "控制与安全");
    let choose = click(&mut core, &control, "选择真实屏幕");
    assert!(!shows(&choose, "确认开启真实操作"));
    assert!(shows(
        &click(&mut core, &choose, "真实屏幕"),
        "native=true live=false"
    ));
}

#[component]
fn VoiceSettings() -> impl IntoElement {
    let ui = fixture();
    let f = ui.settings;
    f.load(ui, false);
    f.page.set(Page::Model);
    f.request_preset(true);
    let original = f.draft.get();
    view().flex_1().child(window(ui)).child(label(move || {
        let d = f.draft.get();
        let mut expected = original.clone();
        expected.connection = d.connection;
        expected.speech_language = d.speech_language.clone();
        expected.mic = d.mic;
        assert!(
            d == expected,
            "switching models must not change other preferences"
        );
        assert!(!ui.config.get().exists() && !ui.controls.get().running);
        format!("only_text={} mic={}", d.text_only(), d.mic)
    }))
}

#[test]
fn text_only_choices_warn_before_muting_and_do_not_restore_the_mic() {
    for option in ["本机识字", "模拟 mock", "直连听写 · 关闭"] {
        let mut core = core();
        core.mount_root(&Root::of::<VoiceSettings>());
        let mut initial = core.commit().unwrap();
        assert!(shows(&initial, "only_text=false mic=true"));
        if option == "直连听写 · 关闭" {
            // NSH culls controls outside the viewport on the long direct page.
            scroll_model(&mut core, &initial);
            if let Some(batch) = core.commit() {
                initial.items.extend(batch.items);
            }
        }
        let text = click(&mut core, &initial, option);
        assert!(shows(&text, "仅支持文字") && shows(&text, "only_text=true mic=true"));
        let button = field_id(&text, "关闭麦克风");
        let m = core.measure(button).unwrap();
        assert!(m.page.y.0 > 0. && m.page.y.0 + m.frame.size.height.0 <= 480.);
        let muted = click(&mut core, &text, "关闭麦克风");
        assert!(shows(&muted, "only_text=true mic=false"));
        let back = if option == "直连听写 · 关闭" {
            "直连听写 · 简体中文"
        } else {
            "直连 API"
        };
        assert!(shows(
            &click(&mut core, &initial, back),
            "only_text=false mic=false"
        ));
    }
}

#[component]
fn ScrolledPreview() -> impl IntoElement {
    let ui = fixture();
    let mut files = Files::load(&ui.config.get()).unwrap();
    files.save(&files.draft().with_preset(false)).unwrap();
    ui.settings.load(ui, false);
    ui.settings.page.set(Page::Model);
    desktop::window()
        .id("settings")
        .default_size(size(px(640.), px(480.)))
        .content(move || {
            view().flex_1().child(window(ui)).child(
                control("切换预设", move || {
                    preview_preset(ui, true);
                    assert!(ui.settings.draft.with(|d| d.mic));
                    assert!(!ui.settings.saved.with(|d| d.mic));
                    assert!(ui.confirm.get().is_none() && !ui.controls.get().running);
                })
                .accessibility_label("切换预设"),
            )
        })
}

#[test]
fn preview_reveals_the_preset_when_the_model_page_is_already_scrolled() {
    let mut core = core();
    core.mount_root(&Root::of::<ScrolledPreview>());
    let initial = core.commit().unwrap();
    assert!(shows(&initial, "键盘演练会录屏，不开麦"));
    assert!(!shows(&initial, "核对显示器并保存"));
    let heading = initial
        .items
        .iter()
        .find_map(|item| match item {
            MountItem::Text { id, text, .. } if text.text.contains("快速演练") => Some(*id),
            _ => None,
        })
        .unwrap();
    scroll_model(&mut core, &initial);
    core.commit();
    assert!(core.measure(heading).unwrap().page.y.0 < 0.);
    assert!(core.component_event(
        field_id(&initial, "切换预设"),
        EventKind::Press,
        &EventPayload::None
    ));
    apply_scroll_commands(&mut core);
    let top = core.measure(heading).unwrap().page.y.0;
    assert!((52.0..360.0).contains(&top), "preset heading at {top}");
}

#[component]
fn WelcomePreview() -> impl IntoElement {
    let ui = fixture();
    let f = ui.settings;
    preview_preset(ui, true);
    assert!(f.page.get() == Page::Model && f.draft.get() == f.saved.get().with_preset(true));
    f.draft.update(|d| {
        d.api_model = "custom".into();
        d.instructions = "private draft".into();
        d.budget_minutes = "43".into();
        d.monitor = Some(1);
    });
    let before = f.draft.get();
    preview_preset(ui, false);
    assert!(f.draft.get() == before && f.pending_preset.get() == Some(false));
    assert!(!f.standby_ready() && !f.can_save());
    view()
        .flex_1()
        .child(control("预览", move || preview_preset(ui, false)).accessibility_label("预览"))
        .child(label(move || {
            assert!(
                !ui.config.get().exists() && !ui.config.get().with_file_name("app.toml").exists()
            );
            assert!(
                !ui.controls.get().running && ui.confirm.get().is_none() && !ui.standby_enabled()
            );
            let d = f.draft.get();
            assert!(d == before || d == before.with_preset(false));
            format!(
                "custom={} pending={:?}",
                d == before,
                f.pending_preset.get()
            )
        }))
}

#[test]
fn preview_requires_a_choice_and_keeps_unrelated_edits_without_saving() {
    let mut core = core();
    core.mount_root(&Root::of::<WelcomePreview>());
    let initial = core.commit().unwrap();
    assert!(shows(&initial, "有未保存的设置") && !shows(&initial, "保存并开始"));
    assert!(!shows(&initial, "private draft"));
    save_shortcut(&mut core, &initial);
    let kept = click(&mut core, &initial, "保留当前草稿");
    assert!(shows(&kept, "custom=true pending=None"));
    let again = click(&mut core, &initial, "预览");
    let applied = click(&mut core, &again, "填入键盘演练");
    assert!(shows(&applied, "custom=false pending=None"));
    assert!(shows(&applied, "保存并开始"));
}

#[component]
fn PreviewGuards() -> impl IntoElement {
    let ui = fixture();
    let f = ui.settings;
    f.load(ui, false);
    f.draft.update(|d| d.api_base = "unfinished".into());
    assert!(!f.dirty() && f.has_draft_edits());
    let before = f.draft.get();
    preview_preset(ui, true);
    assert!(f.draft.get() == before && f.pending_preset.get() == Some(true));
    f.pending_preset.set(None);
    f.accept_preset(true);
    assert!(f.draft.get() == before);
    f.composing.set(true);
    preview_preset(ui, false);
    assert!(f.draft.get() == before && f.pending_preset.get().is_none());
    f.composing.set(false);
    f.draft.set(f.saved.get());
    let audio = "[client]\naudio_file='never-open.wav'\n";
    std::fs::write(ui.config.get(), audio).unwrap();
    preview_preset(ui, true);
    assert!(f.audio_file.get() && !f.has_draft_edits());
    assert_eq!(std::fs::read_to_string(ui.config.get()).unwrap(), audio);
    assert!(!ui.controls.get().running && ui.confirm.get().is_none());
    label("preserved")
}

#[test]
fn preview_preserves_inactive_fields_composition_and_file_audio() {
    let mut core = core();
    core.mount_root(&Root::of::<PreviewGuards>());
    assert!(shows(&core.commit().unwrap(), "preserved"));
}

#[component]
fn ShortcutEditor() -> impl IntoElement {
    let ui = fixture();
    let f = ui.settings;
    let app = ui.config.get().with_file_name("app.toml");
    let original = "hotkey='Ctrl+Option+K'\nvoice_hotkey='Ctrl+Option+M'\n";
    std::fs::write(&app, original).unwrap();
    f.active.set(Bindings::new(
        "Ctrl+Option+K".into(),
        "Ctrl+Option+M".into(),
    ));
    f.load(ui, false);
    let old = f.active.get();
    effect(move || {
        assert!(!f.busy.get() && f.active.get() == old && f.saved.with(Draft::bindings) == old);
        assert_eq!(std::fs::read_to_string(&app).unwrap(), original);
        assert!(
            !ui.config.get().exists() && !ui.controls.get().running && ui.confirm.get().is_none()
        );
    });
    window(ui)
}

#[test]
fn reserved_keys_block_save_and_launch_and_focus_the_conflicting_field() {
    for (name, alias, message) in [
        ("快捷键", "CommandOrControl+F", "与「查找」快捷键冲突"),
        ("快捷键", "mod+s", "与「保存」快捷键冲突"),
        ("全局语音快捷键", "cmd+F", "与「查找」快捷键冲突"),
        ("全局语音快捷键", "META+S", "与「保存」快捷键冲突"),
    ] {
        let mut core = core();
        core.mount_root(&Root::of::<ShortcutEditor>());
        let initial = core.commit().unwrap();
        assert!(shows(
            &change(&mut core, field_id(&initial, name), alias),
            message
        ));
        let model = click(&mut core, &initial, "模型");
        click(&mut core, &model, "直连 API");
        assert!(core.component_event(
            field_id(&model, "保存并开始"),
            EventKind::Press,
            &EventPayload::None
        ));
        let rejected = apply_scroll_commands(&mut core);
        let input = field_id(&rejected, name);
        assert!(shows(&rejected, message));
        assert!(rejected.items.iter().any(|item| matches!(item,
            MountItem::Command { id, command: Command::Focus } if *id == input)));
        assert!(rejected.items.iter().any(|item| matches!(item,
            MountItem::InputValue { id, text, .. } if *id == input && text == alias)));
        save_shortcut(&mut core, &initial);
    }
}

#[component]
fn HiddenInputs() -> impl IntoElement {
    let ui = fixture();
    let f = ui.settings;
    f.load(ui, false);
    f.page.set(Page::Model);
    desktop::window()
        .id("settings")
        .default_size(size(px(640.), px(480.)))
        .content(move || {
            view()
                .flex_1()
                .child(window(ui))
                .child(
                    control("重新打开模型", move || {
                        assert!(!f.dirty() && f.has_draft_edits());
                        let draft = f.draft.get();
                        show(ui, Page::Model);
                        assert!(f.draft.get() == draft);
                        assert!(!ui.controls.get().running && ui.confirm.get().is_none());
                    })
                    .accessibility_label("重新打开模型"),
                )
                .child(label(move || {
                    let saved = f.saved.get();
                    if saved.fps == 4. {
                        let text = std::fs::read_to_string(ui.config.get()).unwrap();
                        assert!(!text.contains("private") && !text.contains("gateway"));
                        assert!(saved.connection == Connection::Mock && !saved.mic);
                        assert_eq!((saved.fps, saved.idle_fps), (4., 1.));
                        assert_eq!((saved.max_edge, saved.jpeg_quality), (1600, 88));
                    }
                    format!(
                        "saved-fps={} busy={} model-edited={}",
                        saved.fps,
                        f.busy.get(),
                        f.draft.with(|d| d.api_model != saved.api_model)
                    )
                }))
        })
}

#[test]
fn ordinary_entry_reload_and_picture_save_keep_both_inactive_model_drafts_private() {
    let mut core = core();
    core.mount_root(&Root::of::<HiddenInputs>());
    let initial = core.commit().unwrap();
    let direct = click(&mut core, &initial, "直连 API");
    change(
        &mut core,
        field_id(&direct, "API 基址"),
        "private incomplete",
    );
    change(&mut core, field_id(&direct, "模型名称"), "private model");
    let ws = click(&mut core, &initial, "WebSocket");
    change(
        &mut core,
        field_id(&ws, "模型地址"),
        "wss://example.test/private",
    );
    click(&mut core, &initial, "模拟 mock");
    let advanced = click(&mut core, &initial, "高级");
    click(&mut core, &initial, "重新打开模型");
    let picture = click(&mut core, &initial, "高级");
    assert!(shows(&advanced, "帧率上限"));
    click(&mut core, &picture, "画面帧率上限 · 4 帧");
    click(&mut core, &picture, "画面清晰度 · 清晰");
    let saved = save_shortcut(&mut core, &initial);
    assert!(shows(&saved, "saved-fps=4 busy=false"));
    assert!(shows(&saved, "还原未保存的模型草稿"));
    assert!(core.component_event(
        field_id(&picture, "重新加载配置文件"),
        EventKind::Press,
        &EventPayload::None
    ));
    apply_scroll_commands(&mut core);
    assert!(core.component_event(
        field_id(&initial, "重新打开模型"),
        EventKind::Press,
        &EventPayload::None
    ));
    let model = apply_scroll_commands(&mut core);
    for (source, fields) in [
        (
            "直连 API",
            &[
                ("API 基址", "private incomplete"),
                ("模型名称", "private model"),
            ][..],
        ),
        (
            "WebSocket",
            &[("模型地址", "wss://example.test/private")][..],
        ),
    ] {
        let page = click(&mut core, &model, source);
        for &(label, value) in fields {
            let field = field_id(&page, label);
            assert!(
                page.items.iter().any(|item| matches!(item,
                MountItem::InputValue { id, text, .. } if *id == field && text == value)),
                "{label}"
            );
        }
    }
}

#[component]
fn UncheckedConfig() -> impl IntoElement {
    let ui = fixture();
    std::fs::write(ui.config.get(), "[gateway]\nunsafe_allow_all=true\n").unwrap();
    ui.settings.load(ui, false);
    ui.settings.draft.update(|d| *d = d.with_preset(true));
    ui.settings.page.set(Page::Model);
    window(ui)
}

#[test]
fn missing_strict_frame_checks_disable_only_options_that_require_them() {
    let mut core = Core::new(ApproxTextEngine, size(px(640.), px(2800.)));
    core.mount_root(&Root::of::<UncheckedConfig>());
    let batch = core.commit().unwrap();
    assert!(shows(&batch, "无法启用画面回顾"));
    for (name, blocked) in [
        ("画面回顾", true),
        ("提前滚动", true),
        ("提前导航", true),
        ("说话时预取", false),
    ] {
        let node = field_id(&batch, &format!("{name} · GLM-5.3-Flash"));
        assert!(
            batch
                .items
                .iter()
                .any(|item| matches!(item, MountItem::ViewProps {id,props}
            if *id == node && props.accessibility.state.disabled == blocked))
        );
    }
}

#[component]
fn RestrictedOptions() -> impl IntoElement {
    let ui = fixture();
    let f = ui.settings;
    let mut files = Files::load(&ui.config.get()).unwrap();
    let mut d = files.draft().with_preset(true);
    d.visual_recall = true;
    d.instructions = "only in the editor".into();
    files.save(&d).unwrap();
    f.load(ui, false);
    f.page.set(Page::Model);
    view().flex_1().child(window(ui)).child(label(move || {
        let d = f.draft.get();
        assert!(f.saved.with(|s| s.has_instructions() && s.visual_recall));
        format!(
            "instructions={} recall={}",
            d.has_instructions(),
            d.visual_recall
        )
    }))
}

#[test]
fn instructions_block_new_opt_ins_keep_saved_choices_and_allow_revocation() {
    use nsh_core::Checked;
    let mut core = Core::new(ApproxTextEngine, size(px(640.), px(2800.)));
    core.mount_root(&Root::of::<RestrictedOptions>());
    let initial = core.commit().unwrap();
    assert!(shows(&initial, "已设置常驻指令") && !shows(&initial, "only in the editor"));
    let recall = "画面回顾 · GLM-5.3-Flash";
    let blocked = |batch: &MountBatch, id, disabled, checked| {
        assert!(batch.items.iter().any(|item| matches!(item,
            MountItem::ViewProps { id: node, props } if *node == id
                && props.accessibility.state.disabled == disabled
                && props.accessibility.state.checked == Some(checked))));
    };
    for name in [
        "说话时预取 · GLM-5.3-Flash",
        "提前滚动 · GLM-5.3-Flash",
        "提前导航 · GLM-5.3-Flash",
    ] {
        blocked(&initial, field_id(&initial, name), true, Checked::False);
    }
    let id = field_id(&initial, recall);
    blocked(&initial, id, false, Checked::True);
    let revoked = click(&mut core, &initial, recall);
    blocked(&revoked, id, true, Checked::False);
    assert!(shows(&revoked, "instructions=true recall=false"));
    let edit = click(&mut core, &initial, "修改常驻指令");
    field_id(&edit, "常驻指令");
    let cleared = click(&mut core, &edit, "清空常驻指令");
    assert!(shows(&cleared, "instructions=false recall=false"));
    let model = click(&mut core, &initial, "模型");
    blocked(&model, field_id(&model, recall), false, Checked::False);
    assert!(!shows(&model, "暂不可用"));
    assert!(shows(
        &click(&mut core, &model, recall),
        "instructions=false recall=true"
    ));
    let preferences = click(&mut core, &initial, "协作偏好");
    let instructions = field_id(&preferences, "常驻指令");
    assert!(!shows(
        &change(&mut core, instructions, "  "),
        "会暂停画面回顾"
    ));
    assert!(shows(
        &change(&mut core, instructions, "custom"),
        "会暂停画面回顾"
    ));
}
