//! Exercise the actual NSH controls in memory, without opening desktop windows.

use super::*;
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
fn four_model_options_fit_and_local_ocr_explains_the_offline_workflow() {
    let mut core = Core::new(ApproxTextEngine, size(px(432.), px(1500.)));
    core.mount_root(&Root::of::<Panel>());
    let initial = core.commit().unwrap();
    assert!(shows(&initial, "帮我圈出屏幕右上角"));
    let mock = field_id(&initial, "模拟 mock");
    assert!(initial.items.iter().any(|item| matches!(item,
        MountItem::ViewProps { id, props } if *id == mock && props.accessibility.state.selected
    )));
    for name in ["模拟 mock", "本机识字", "直连 API", "WebSocket"] {
        let button = field_id(&initial, name);
        assert!(
            initial.items.iter().any(|item| matches!(item,
                MountItem::Frame { id, frame } if *id == button
                    && (145.0..=200.0).contains(&frame.size.width.0) && frame.size.height.0 >= 26.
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
