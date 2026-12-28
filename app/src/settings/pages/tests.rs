//! Exercise the actual NSH controls in memory, without opening desktop windows.

use super::*;
#[cfg(target_os = "macos")]
mod setup;
use nsh_core::element::Root;
use nsh_core::{
    ApproxTextEngine, Command, Core, EventKind, EventPayload, MountBatch, MountItem, NodeId,
    PayloadValue, ROOT_ID, TextEngine,
};

#[component]
fn Panel() -> impl IntoElement {
    let f = Form::new();
    f.draft.update(|s| {
        s.api_base = "http://127.0.0.1:11434/v1".into();
        s.api_model = "qwen3-vl:8b".into();
        s.speech_language = "auto".into();
        s.budget_minutes = "0".into();
        s.budget_tokens = "0".into();
    });
    f.saved.set(f.draft.get());
    view()
        .child(model::page(f))
        .child(collaboration::page(f))
        .child(label(move || {
            f.draft.with(|s| {
                format!(
                    "{:?} {:?} {} {} {} {} {} mic={} live={}",
                    s.action_speed,
                    s.model_speed,
                    s.teaching,
                    s.budget_minutes,
                    s.api_base == "http://127.0.0.1:3425/v1",
                    s.api_model,
                    s.speech_language,
                    s.mic,
                    s.live
                )
            })
        }))
}

fn field_id(batch: &MountBatch, name: &str) -> NodeId {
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
        .unwrap_or_else(|| panic!("missing accessibility label {name}"))
}

fn shows(batch: &MountBatch, content: &str) -> bool {
    batch
        .items
        .iter()
        .any(|item| matches!(item, MountItem::Text { text, .. } if text.text.contains(content)))
}

fn change(core: &mut Core<impl TextEngine>, id: NodeId, value: &str) -> MountBatch {
    core.input_changed(id, value, 1);
    assert!(core.component_event(
        id,
        EventKind::ChangeText,
        &EventPayload::Text {
            text: value.into(),
            count: 1
        }
    ));
    core.commit().unwrap()
}

#[component]
fn SmallWindow() -> impl IntoElement {
    let f = Form::new();
    f.page.set(Page::Model);
    f.draft.update(|s| {
        s.connection = Connection::Direct;
        s.api_base = "http://127.0.0.1:11434/v1".into();
        s.api_model = "qwen3-vl:8b".into();
        s.budget_minutes = "0".into();
        s.budget_tokens = "1000000001".into();
    });
    on_key("mod+s", move |_| assert!(f.draft_for_save().is_none()));
    // The minimum window with the sidebar, title and dirty footer reserved.
    view()
        .flex_1()
        .pl(px(188.))
        .pr(px(20.))
        .pt(px(BAR + 12.))
        .pb(px(58.))
        .child(dynamic(move || {
            let content = match f.page.get() {
                Page::Model => model::page(f),
                Page::Collaboration => collaboration::page(f),
                _ => unreachable!(),
            };
            scroll().flex_1().min_h_0().focusable(true).child(content)
        }))
}

fn save_shortcut(core: &mut Core<impl TextEngine>, initial: &MountBatch) -> MountBatch {
    let key = initial
        .items
        .iter()
        .find_map(|item| match item {
            MountItem::Keymap(keys) => keys.bindings().iter().find(|key| {
                key.in_text && matches!(key.keystroke.to_string().as_str(), "cmd+s" | "ctrl+s")
            }),
            _ => None,
        })
        .expect("save must work while editing text");
    assert!(core.component_event(
        ROOT_ID,
        EventKind::KeyCommand,
        &EventPayload::Value(PayloadValue::Number(key.id.into())),
    ));
    apply_scroll_commands(core)
}

fn apply_scroll_commands(core: &mut Core<impl TextEngine>) -> MountBatch {
    let mut batch = MountBatch::default();
    // Apply the commands a native scroll view would report back after mounting.
    for _ in 0..3 {
        core.run_component_tasks();
        let update = core.commit();
        core.take_events(&mut Vec::new());
        if let Some(update) = update {
            for item in update.items {
                if let MountItem::Command {
                    id,
                    command: Command::ScrollTo { x, y, .. },
                } = item
                {
                    core.set_scroll_offset(id, point(x, y), u32::MAX);
                }
                batch.items.push(item);
            }
        }
    }
    batch
}

fn assert_inline(core: &Core<impl TextEngine>, batch: &MountBatch, input: NodeId, message: &str) {
    let error = batch
        .items
        .iter()
        .find_map(|item| match item {
            MountItem::Text { id, text, .. } if text.text.contains(message) => Some(*id),
            _ => None,
        })
        .expect("inline validation message");
    assert!(batch.items.iter().any(|item| matches!(item, MountItem::ViewProps { id, props }
        if *id == input && props.accessibility.description.as_deref().is_some_and(|s| s.contains(message)))));
    let field = core.measure(input).unwrap();
    let hint = core.measure(error).unwrap();
    let gap = hint.page.y.0 - field.page.y.0 - field.frame.size.height.0;
    let bottom = hint.page.y.0 + hint.frame.size.height.0;
    assert!((0.0..=6.0).contains(&gap) && hint.page.x == field.page.x);
    assert!(
        field.page.y.0 >= 64. && bottom <= 422.,
        "{message} at {hint:?}"
    );
    assert!(hint.frame.size.height.0 > 0. && hint.page.x.0 + hint.frame.size.width.0 <= 620.);
}

#[test]
fn keyboard_save_keeps_the_invalid_control_and_feedback_visible_at_640_by_480() {
    #[cfg(target_os = "macos")]
    let engine = nsh_platform_macos::CoreTextEngine::default();
    #[cfg(not(target_os = "macos"))]
    let engine = ApproxTextEngine;
    let mut core = Core::new(engine, size(px(640.), px(480.)));
    core.mount_root(&Root::of::<SmallWindow>());
    let initial = core.commit().unwrap();
    let base = field_id(&initial, "API 基址");
    let invalid = change(&mut core, base, "http://example.test/v1");
    let saved = save_shortcut(&mut core, &initial);
    assert!(saved.items.iter().any(|item| matches!(item,
        MountItem::Command { id, command: Command::Focus } if *id == base)));
    assert!(!saved.items.iter().any(|item| matches!(
        item,
        MountItem::Command {
            command: Command::ScrollTo { .. },
            ..
        }
    )));
    assert_inline(&core, &invalid, base, "远程请用 HTTPS");
    let fixed = change(&mut core, base, "https://example.test/v1");
    assert!(shows(&fixed, "https://example.test"));
    assert!(fixed.items.iter().any(|item| matches!(item,
        MountItem::ViewProps { id, props } if *id == base && props.accessibility.description.is_none())));

    // The next error is offscreen and on a page that has not mounted yet.
    let saved = save_shortcut(&mut core, &initial);
    let tokens = field_id(&saved, "会话 Token 预算");
    assert!(saved.items.iter().any(|item| matches!(item,
        MountItem::Command { id, command: Command::Focus } if *id == tokens)));
    assert!(saved.items.iter().any(|item| matches!(item,
        MountItem::Command { command: Command::ScrollTo { y, .. }, .. } if y.0 > 0.)));
    assert_inline(&core, &saved, tokens, "Token 数须为");
}

#[test]
fn keyboard_save_follows_the_active_model_fields_after_switching_modes() {
    let mut core = Core::new(ApproxTextEngine, size(px(640.), px(480.)));
    core.mount_root(&Root::of::<SmallWindow>());
    let initial = core.commit().unwrap();
    let name = field_id(&initial, "模型名称");
    let invalid = change(&mut core, name, "");
    let saved = save_shortcut(&mut core, &initial);
    assert!(saved.items.iter().any(|item| matches!(item,
        MountItem::Command { id, command: Command::Focus } if *id == name)));
    assert_inline(&core, &invalid, name, "请填写模型名称");

    assert!(core.component_event(
        field_id(&initial, "WebSocket"),
        EventKind::Press,
        &EventPayload::None
    ));
    let switched = core.commit().unwrap();
    let websocket = field_id(&switched, "模型地址");
    let saved = save_shortcut(&mut core, &initial);
    assert!(saved.items.iter().any(|item| matches!(item,
        MountItem::Command { id, command: Command::Focus } if *id == websocket)));
    assert_inline(&core, &switched, websocket, "请填写完整的 ws://");
}

#[test]
fn magpie_preset_prefills_direct_without_activating_input() {
    let mut core = Core::new(ApproxTextEngine, size(px(432.), px(1400.)));
    core.mount_root(&Root::of::<Panel>());
    let initial = core.commit().unwrap();
    let mut click = |batch: &MountBatch, name: &str| {
        assert!(core.component_event(field_id(batch, name), EventKind::Press, &EventPayload::None));
        core.commit().unwrap()
    };
    let direct = click(&initial, "直连 API");
    let preset = click(&direct, "使用 Magpie 的 GLM-5.3-Flash");
    assert!(shows(&preset, "true glm/glm-5.3-flash"));
    assert!(shows(&preset, "mic=false live=false"));
    #[cfg(target_os = "macos")]
    {
        assert!(shows(&preset, "zh-CN mic=false"));
        let english = click(&direct, "直连听写 · 英语");
        assert!(shows(&english, "en-US mic=false"));
        let disabled = click(&direct, "直连听写 · 关闭");
        assert!(shows(&disabled, "off mic=false"));
        let auto = click(&direct, "直连听写 · 自动");
        assert!(shows(&auto, "KOTODAMA_TRANSCRIPTION_MODEL"));
    }
}

#[test]
fn speech_prefetch_is_opt_in_for_mac_flash_dictation_only() {
    use nsh_core::{AccessibilityRole, Checked};

    let mut core = Core::new(ApproxTextEngine, size(px(432.), px(1800.)));
    core.mount_root(&Root::of::<Panel>());
    let initial = core.commit().unwrap();
    let mut click = |batch: &MountBatch, name: &str| {
        assert!(core.component_event(field_id(batch, name), EventKind::Press, &EventPayload::None));
        core.commit().unwrap()
    };
    let title = "说话时预取 · GLM-5.3-Flash";
    let direct = click(&initial, "直连 API");
    assert!(!shows(&direct, title));
    let preset = click(&direct, "使用 Magpie 的 GLM-5.3-Flash");
    if !cfg!(target_os = "macos") {
        assert!(!shows(&preset, title));
        return;
    }
    let id = field_id(&preset, title);
    let checked = |batch: &MountBatch, state| {
        batch.items.iter().any(|item| {
            matches!(item, MountItem::ViewProps { id: node, props }
            if *node == id && props.accessibility.role == AccessibilityRole::Switch
                && props.accessibility.state.checked == Some(state))
        })
    };
    assert!(checked(&preset, Checked::False));
    for phrase in [
        "一次请求",
        "一张屏幕画面",
        "简短转写",
        "不含音频",
        "上游",
        "额外消耗 Token",
        "等你说完",
    ] {
        assert!(shows(&preset, phrase), "{phrase}");
    }
    assert!(checked(&click(&preset, title), Checked::True));
    assert!(checked(&click(&preset, title), Checked::False));
    let off = click(&direct, "直连听写 · 关闭");
    assert!(
        off.items
            .iter()
            .any(|item| matches!(item, MountItem::Delete { id: node } if *node == id))
    );
}

#[test]
fn four_model_options_fit_and_local_ocr_explains_the_offline_workflow() {
    let mut core = Core::new(ApproxTextEngine, size(px(432.), px(1500.)));
    core.mount_root(&Root::of::<Panel>());
    let initial = core.commit().unwrap();
    assert!(shows(&initial, "帮我圈出屏幕右上角"));
    let mock = field_id(&initial, "模拟 mock");
    assert!(initial.items.iter().any(|item| matches!(item,
        MountItem::ViewProps { id, props } if *id == mock && props.accessibility.state.selected
    )));
    let row_y = core.measure(mock).unwrap().page.y;
    for name in ["模拟 mock", "本机识字", "直连 API", "WebSocket"] {
        let button = field_id(&initial, name);
        let m = core.measure(button).unwrap();
        assert_eq!(m.page.y, row_y);
        assert!(m.page.x.0 >= 0. && m.page.x.0 + m.frame.size.width.0 <= 432.);
        assert!(
            initial.items.iter().any(|item| matches!(item,
                MountItem::Frame { id, frame } if *id == button
                    && (92.0..=100.0).contains(&frame.size.width.0) && frame.size.height.0 >= 30.
            )),
            "{name}"
        );
    }
    let ocr = field_id(&initial, "本机识字");
    assert!(core.component_event(ocr, EventKind::Press, &EventPayload::None));
    let local = core.commit().unwrap();
    for phrase in [
        "圈出保存按钮",
        "点击“发送”",
        "第二个",
        "批准",
        "演练模式",
        "OCR",
        "无需 API 密钥",
        "不支持语音输入",
        "macOS",
        "Windows",
        "Linux",
        "Tesseract",
    ] {
        assert!(shows(&local, phrase), "{phrase}");
    }
    assert!(!shows(&local, "检测本机模型"));
    assert!(!shows(&local, "KOTODAMA_API_KEY"));
    assert!(core.component_event(
        field_id(&initial, "教学模式"),
        EventKind::Press,
        &EventPayload::None
    ));
    assert!(shows(&core.commit().unwrap(), "教学模式只标注目标"));
    assert!(core.component_event(mock, EventKind::Press, &EventPayload::None));
    assert!(shows(&core.commit().unwrap(), "离线演示"));
}

#[test]
fn budget_checkbox_is_accessible_and_can_be_toggled_without_editing_limits() {
    use nsh_core::{AccessibilityRole, Checked};

    let mut core = Core::new(ApproxTextEngine, size(px(432.), px(1500.)));
    core.mount_root(&Root::of::<Panel>());
    let initial = core.commit().unwrap();
    let title = "每 10% 提醒，首次用到一半时暂停确认";
    let id = field_id(&initial, title);
    let has_state = |batch: &MountBatch, checked| {
        batch.items.iter().any(|item| {
            matches!(item, MountItem::ViewProps { id: node, props }
            if *node == id && props.accessibility.role == AccessibilityRole::Checkbox
                && props.accessibility.state.checked == Some(checked))
        })
    };
    assert!(shows(&initial, title));
    assert!(shows(&initial, "时长和 Token 分别计算"));
    assert!(has_state(&initial, Checked::False));
    let row = core.measure(id).unwrap();
    assert!(row.frame.size.height.0 >= 38.);
    assert!(row.page.x.0 + row.frame.size.width.0 <= 432.);

    assert!(core.component_event(id, EventKind::Press, &EventPayload::None));
    let enabled = core.commit().unwrap();
    assert!(has_state(&enabled, Checked::True) && shows(&enabled, "✓"));
    let minutes = field_id(&initial, "会话时长预算（分钟）");
    let tokens = field_id(&initial, "会话 Token 预算");
    assert!(!enabled.items.iter().any(|item| matches!(item,
        MountItem::InputValue { id, .. } if *id == minutes || *id == tokens)));
    assert!(core.component_event(id, EventKind::Press, &EventPayload::None));
    assert!(has_state(&core.commit().unwrap(), Checked::False));
}

#[test]
fn narrow_panel_exposes_editable_controls_and_reacts_to_changes() {
    // Content width in the smallest window, after the sidebar and page padding.
    let mut core = Core::new(ApproxTextEngine, size(px(432.), px(1400.)));
    core.mount_root(&Root::of::<Panel>());
    let initial = core.commit().unwrap();
    let instructions = field_id(&initial, "常驻指令");
    assert!(initial.items.iter().any(|item| matches!(item, MountItem::Input { id, config }
        if *id == instructions && config.multiline && config.submit_behavior == Some(SubmitBehavior::Newline))));
    assert!(shows(&change(&mut core, instructions, "甲\n乙"), "3 字"));
    let minutes = field_id(&initial, "会话时长预算（分钟）");
    assert!(shows(
        &change(&mut core, minutes, "1441"),
        "请输入 0 到 1440"
    ));
    let tokens = field_id(&initial, "会话 Token 预算");
    assert!(shows(
        &change(&mut core, tokens, "1000000001"),
        "Token 数须为"
    ));
    for name in [
        "会话时长预算 · 30 分钟",
        "操作速度 · 慢速",
        "模型速度 · 深入",
        "教学模式",
    ] {
        assert!(core.component_event(
            field_id(&initial, name),
            EventKind::Press,
            &EventPayload::None
        ));
    }
    assert!(shows(
        &core.commit().unwrap(),
        "Deliberate Thorough true 30"
    ));
    assert!(core.component_event(
        field_id(&initial, "直连 API"),
        EventKind::Press,
        &EventPayload::None
    ));
    let direct = core.commit().unwrap();
    assert!(shows(&direct, "KOTODAMA_TRANSCRIPTION_MODEL"));
    assert!(shows(&direct, "KOTODAMA_API_KEY"));
    let detect = field_id(&direct, "检测本机模型");
    let base = field_id(&direct, "API 基址");
    assert!(
        direct
            .items
            .iter()
            .any(|item| matches!(item, MountItem::Frame { id, frame }
        if *id == base && frame.size.width.0 > 250. && frame.size.width.0 < 400.))
    );
    let remote = change(&mut core, base, "https://example.test:8443/private/v1");
    assert!(
        remote
            .items
            .iter()
            .any(|item| matches!(item, MountItem::Delete { id } if *id == detect))
    );
    assert!(shows(&remote, "https://example.test:8443"));
    assert!(!shows(&remote, "private"));
}

#[component]
fn LocalPicker() -> impl IntoElement {
    use model::Discovery;
    let d = signal(Draft::default());
    let state = signal(Discovery::Idle);
    view()
        .child(model::discovery_panel(d, state, move || {
            state.set(Discovery::Loading)
        }))
        .child(
            press(move || state.set(Discovery::Finished(Err("本机服务未启动".into()))))
                .accessibility_label("模拟失败"),
        )
        .child(
            press(move || {
                state.set(Discovery::Finished(Ok(vec![
                    "vision:8b".into(),
                    "visual:4b".into(),
                ])))
            })
            .accessibility_label("模拟成功"),
        )
        .child(label(move || {
            d.with(|s| format!("当前模型 {}", s.api_model))
        }))
}

#[test]
fn local_picker_requires_a_click_then_waits_for_the_user_to_choose() {
    let mut core = Core::new(ApproxTextEngine, size(px(398.), px(380.)));
    core.mount_root(&Root::of::<LocalPicker>());
    let initial = core.commit().unwrap();
    assert!(shows(&initial, "检测本机模型") && !shows(&initial, "正在检测"));
    let mut click = |id| {
        assert!(core.component_event(id, EventKind::Press, &EventPayload::None));
        core.commit().unwrap()
    };
    let check = field_id(&initial, "检测本机模型");
    assert!(shows(&click(check), "正在检测"));
    assert!(shows(
        &click(field_id(&initial, "模拟失败")),
        "本机服务未启动"
    ));
    assert!(shows(&click(check), "正在检测"));
    let results = click(field_id(&initial, "模拟成功"));
    assert!(shows(&results, "支持图片输入"));
    assert!(!shows(&results, "当前模型 vision"));
    let selected = click(field_id(&results, "选择模型 visual:4b"));
    assert!(shows(&selected, "当前模型 visual:4b"));
}

#[cfg(target_os = "macos")]
#[test]
fn first_run_rehearsal_and_early_scroll_are_separate_explicit_actions() {
    use nsh_core::Checked;

    let mut core = Core::new(ApproxTextEngine, size(px(432.), px(2500.)));
    core.mount_root(&Root::of::<Panel>());
    let initial = core.commit().unwrap();
    let press = |core: &mut Core<_>, id| {
        assert!(core.component_event(id, EventKind::Press, &EventPayload::None));
        core.commit().unwrap()
    };
    let early = "提前滚动 · GLM-5.3-Flash";
    let prefetch = "说话时预取 · GLM-5.3-Flash";
    let navigation = "提前导航 · GLM-5.3-Flash";
    let recall = "画面回顾 · GLM-5.3-Flash";
    assert!(!shows(&initial, early));
    assert!(!shows(&initial, navigation) && !shows(&initial, recall));
    assert!(shows(&initial, "可能经 Magpie 转发至云端"));
    let filled = press(&mut core, field_id(&initial, "一键填入演练设置"));
    assert!(shows(
        &filled,
        "true glm/glm-5.3-flash zh-CN mic=true live=false"
    ));
    assert!(shows(&filled, "核对显示器并保存"));
    let early = field_id(&filled, early);
    let prefetch = field_id(&filled, prefetch);
    let navigation = field_id(&filled, navigation);
    let recall = field_id(&filled, recall);
    let checked = |batch: &MountBatch, node, state| {
        batch.items.iter().any(|item|
        matches!(item, MountItem::ViewProps { id, props } if *id == node && props.accessibility.state.checked == Some(state)))
    };
    assert!(checked(&filled, early, Checked::False));
    assert!(checked(&filled, prefetch, Checked::False));
    assert!(checked(&filled, navigation, Checked::False));
    assert!(checked(&filled, recall, Checked::False));
    for phrase in [
        "无需同时打开预取",
        "向下滚动一屏",
        "整句话说完前",
        "一次滚动",
        "无法撤销",
        "不会提前点击或输入",
        "白名单中的常用应用",
        "切换标签页",
        "唯一匹配的安全按钮",
        "不会提前输入、发送或提交",
        "明确询问刚才的画面",
        "短时保留的关键帧发送给模型",
    ] {
        assert!(shows(&filled, phrase), "{phrase}");
    }
    let enabled = press(&mut core, early);
    assert!(checked(&enabled, early, Checked::True));
    assert!(!checked(&enabled, prefetch, Checked::True));
    let navigate = press(&mut core, navigation);
    assert!(checked(&navigate, navigation, Checked::True));
    assert!(!checked(&navigate, recall, Checked::True));
    let thorough = press(&mut core, field_id(&initial, "模型速度 · 深入"));
    assert!(shows(&thorough, "当前不会提前滚动"));
    let teaching = press(&mut core, field_id(&initial, "教学模式"));
    assert!(shows(&teaching, "处于教学模式"));
    let custom = change(&mut core, field_id(&initial, "常驻指令"), "private");
    assert!(shows(&custom, "已设置常驻指令"));
    assert!(!shows(&custom, "private"));
    press(&mut core, field_id(&initial, "清空常驻指令"));
    let off = press(&mut core, field_id(&filled, "直连听写 · 关闭"));
    for node in [early, prefetch, navigation] {
        assert!(
            off.items
                .iter()
                .any(|item| matches!(item, MountItem::Delete { id } if *id == node))
        );
    }
    assert!(checked(&press(&mut core, recall), recall, Checked::True));
}

#[cfg(target_os = "macos")]
#[component]
fn ScrollConsent() -> impl IntoElement {
    let f = Form::new();
    f.draft.update(|s| {
        s.magpie_rehearsal();
        s.early_scroll = true;
        s.early_navigation = true;
        s.barge_in = false;
    });
    view().child(model::page(f)).child(control_page(f))
}

#[cfg(target_os = "macos")]
#[test]
fn real_operation_confirmation_explains_the_separate_scroll_opt_in() {
    let mut core = Core::new(ApproxTextEngine, size(px(432.), px(2800.)));
    core.mount_root(&Root::of::<ScrollConsent>());
    let initial = core.commit().unwrap();
    assert!(shows(&initial, "「说话打断模型」已关闭"));
    assert!(!shows(&initial, "确认开启真实操作"));
    assert!(core.component_event(
        field_id(&initial, "真实操作"),
        EventKind::Press,
        &EventPayload::None
    ));
    let prompt = core.commit().unwrap();
    assert!(shows(&prompt, crate::session::EARLY_SCROLL_NOTICE));
    assert!(shows(&prompt, crate::session::EARLY_NAVIGATION_NOTICE));
    assert!(shows(&prompt, "确认开启真实操作"));
    assert!(!shows(&prompt, "每次开始会话仍需确认"));
}

#[cfg(target_os = "macos")]
#[component]
fn MacInputs() -> impl IntoElement {
    let ui = Ui::fixture();
    let f = ui.settings;
    f.draft.update(|d| {
        d.hotkey = "Control+Option+K".into();
        d.screen = Screen::Native;
    });
    view()
        .child(voice_binding(ui))
        .child(display_picker(ui))
        .child(label(move || {
            f.draft
                .with(|d| format!("voice={} monitor={:?}", d.voice_hotkey, d.monitor))
        }))
}

#[cfg(target_os = "macos")]
#[test]
fn display_and_voice_controls_detect_a_reordered_display_or_aliased_key_in_place() {
    use nsh_core::desktop::{Display, DisplayId};
    let mut core = Core::new(ApproxTextEngine, size(px(398.), px(900.)));
    let screen = |id, left, width| {
        let frame = bounds(point(px(left), px(0.)), size(px(width), px(800.)));
        Display::new(DisplayId(id), frame, frame, id == 1)
    };
    let main = screen(1, 0., 1400.);
    let secondary = screen(2, -800., 800.);
    core.set_displays([main.clone(), secondary].into());
    core.mount_root(&Root::of::<MacInputs>());
    let initial = core.commit().unwrap();
    let key = field_id(&initial, "全局语音快捷键");
    let input = core.measure(key).unwrap();
    assert!(input.frame.size.width.0 > 120.);
    for name in ["使用 Ctrl+Option+M", "关闭全局语音快捷键", "跟随主屏幕"] {
        let item = core.measure(field_id(&initial, name)).unwrap();
        assert!(
            item.page.x.0 >= 0. && item.page.x.0 + item.frame.size.width.0 <= 398.,
            "{name}"
        );
    }
    assert!(shows(
        &change(&mut core, key, "ALT+ctrl+k"),
        "与快捷输入冲突"
    ));
    assert!(shows(
        &change(&mut core, key, "Command+D"),
        "窗口内切麦键冲突"
    ));
    let press = |core: &mut Core<_>, name| {
        assert!(core.component_event(
            field_id(&initial, name),
            EventKind::Press,
            &EventPayload::None
        ));
        core.commit().unwrap()
    };
    assert!(shows(
        &press(&mut core, "使用 Ctrl+Option+M"),
        "voice=Ctrl+Option+M"
    ));
    assert!(shows(
        &press(&mut core, "使用 Ctrl+Option+V"),
        "voice=Ctrl+Option+V"
    ));
    assert!(shows(
        &press(&mut core, "使用 Ctrl+Shift+M"),
        "voice=Ctrl+Shift+M"
    ));
    let picked = press(&mut core, "显示器 2 · 800 × 800 点 · 左侧");
    assert!(shows(&picked, "monitor=Some(1)"));
    core.set_displays([main.clone(), screen(3, 1400., 1280.)].into());
    assert!(shows(&core.commit().unwrap(), "顺序已变"));
    core.set_displays([main].into());
    assert!(shows(&core.commit().unwrap(), "已断开"));
    assert!(shows(&press(&mut core, "跟随主屏幕"), "monitor=None"));
    assert!(shows(
        &press(&mut core, "关闭全局语音快捷键"),
        "voice= monitor=None"
    ));
}

#[cfg(target_os = "macos")]
#[component]
fn FirstSetup() -> impl IntoElement {
    let ui = Ui::fixture();
    let f = ui.settings;
    f.active
        .set(Bindings::new(ui.prefs.get().hotkey, String::new()));
    f.load(ui, false);
    f.page.set(Page::Model);
    ui.draft(Editor::Quick).set("不随启动发送".into());
    view().flex_1().child(window(ui)).child(label(move || {
        let saved = f.saved.get();
        format!(
            "saved={} mic={} speaker={} live={} prompt={:?} running={} {}",
            saved.connection == Connection::Direct,
            saved.mic,
            saved.speaker,
            saved.live,
            ui.confirm.get(),
            ui.controls.get().running,
            ui.draft(Editor::Quick).get()
        )
    }))
}

#[cfg(target_os = "macos")]
#[test]
fn preset_buttons_save_only_on_request_and_hand_off_to_an_explicit_launch_choice() {
    use nsh_core::desktop::{Display, DisplayId};
    use nsh_core::element::Environment;
    use nsh_core::platform::Os;
    for (preset, expected, grant) in [
        (
            "填入键盘演练设置",
            "mic=false speaker=false live=false prompt=Some(Session(Quick))",
            "同意并记住到退出",
        ),
        (
            "一键填入演练设置",
            "mic=true speaker=true live=false prompt=Some(Speak(Quick))",
            "同意开麦并记住到退出",
        ),
    ] {
        let mut core = Core::new(ApproxTextEngine, size(px(640.), px(480.)));
        let rect = bounds(point(px(0.), px(0.)), size(px(1440.), px(900.)));
        core.set_displays([Display::new(DisplayId(1), rect, rect, true)].into());
        core.set_environment(Environment {
            os: Os::MacOs,
            ..Default::default()
        });
        core.mount_root(&Root::of::<FirstSetup>());
        let initial = core.commit().unwrap();
        assert!(shows(&initial, "saved=false") && shows(&initial, "prompt=None running=false"));
        assert!(core.component_event(
            field_id(&initial, preset),
            EventKind::Press,
            &EventPayload::None
        ));
        let draft = core.commit().unwrap();
        assert!(!shows(&draft, "saved=true") && !shows(&draft, "prompt=Some"));
        assert!(shows(&draft, "保存并开始"));
        let save = field_id(&draft, "保存并开始");
        assert!(core.component_event(save, EventKind::Press, &EventPayload::None));
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        let review = loop {
            core.run_component_tasks();
            if let Some(batch) = core.commit()
                && shows(&batch, expected)
            {
                break batch;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "no launch confirmation for {preset}"
            );
            std::thread::yield_now();
        };
        assert!(shows(&review, "running=false 不随启动发送"));
        assert!(shows(&review, "开始后会录制主屏幕"));
        assert!(shows(&review, "仅同意这一次"));
        assert!(core.component_event(
            field_id(&review, grant),
            EventKind::Press,
            &EventPayload::None
        ));
        assert!(shows(
            &core.commit().unwrap(),
            "prompt=None running=true 不随启动发送"
        ));
    }
}

#[cfg(target_os = "macos")]
#[component]
fn ReloadDuringPause() -> impl IntoElement {
    for shared in [false, true] {
        let ui = Ui::fixture();
        let f = ui.settings;
        f.active
            .set(Bindings::new(ui.prefs.get().hotkey, String::new()));
        f.load(ui, false);
        let mut s = kotodama_app_core::State::default();
        s.session_id = Some("paused".into());
        s.usage = Some(kotodama_app_core::Usage {
            paused: true,
            ..Default::default()
        });
        ui.state.set(s.into());
        if shared {
            std::fs::write(ui.config.get(), "[gateway]\nbudget_minutes=12\n").unwrap();
        } else {
            std::fs::write(
                ui.config.get().with_file_name("app.toml"),
                "show_input=false\n",
            )
            .unwrap();
        }
        f.load(ui, true);
        assert_eq!(ui.restart_needed.get(), shared);
        assert!(ui.controls.get().paused && !ui.ending.get());
    }
    label("仍在等待用户决定")
}

#[cfg(target_os = "macos")]
#[test]
fn app_only_reload_does_not_prompt_to_restart_a_paused_session() {
    let mut core = Core::new(ApproxTextEngine, size(px(432.), px(300.)));
    core.mount_root(&Root::of::<ReloadDuringPause>());
    assert!(shows(&core.commit().unwrap(), "仍在等待用户决定"));
}
