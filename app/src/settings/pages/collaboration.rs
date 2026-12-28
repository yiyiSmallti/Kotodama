use super::*;

pub(super) const ICON: &str = r#"<path d="M5 3h10a2 2 0 0 1 2 2v7a2 2 0 0 1-2 2H9l-4 3v-3a2 2 0 0 1-2-2V5a2 2 0 0 1 2-2zM6.5 7h7M6.5 10h4"/>"#;

fn instructions(d: Signal<Draft>) -> View {
    group()
        .child(
            row()
                .child(heading("常驻指令"))
                .child(view().flex_1())
                .child(hint(move || {
                    d.with(|s| format!("{} 字", s.instructions.chars().count()))
                }))
                .child(
                    control("清空", move || d.update(|s| s.instructions.clear()))
                        .accessibility_label("清空常驻指令")
                        .disabled(move || d.with(|s| s.instructions.is_empty())),
                ),
        )
        .child(
            field(
                "常驻指令",
                move || d.with(|s| s.instructions.clone()),
                move |v| d.update(|s| s.instructions = v),
            )
            .multiline(true)
            .submit_behavior(SubmitBehavior::Newline)
            .placeholder("例如，始终用中文回复。操作前先说明下一步。")
            .h(px(94.))
            .py(px(8.))
            .line_height(px(19.)),
        )
        .child(hint(
            "每次会话都会把这些指令发给模型。回车换行，留空关闭。请勿填写密码或密钥。",
        ))
        .child(when(
            move || {
                d.with(|s| {
                    s.has_instructions()
                        && s.offers_visual_recall()
                        && (s.visual_recall
                            || s.offers_early_scroll()
                                && (s.speech_prefetch || s.early_scroll || s.early_navigation))
                })
            },
            || {
                hint("常驻指令会暂停画面回顾、预取、提前滚动和提前导航。清空并保存可解除这一限制。")
                    .text_color(WARN)
                    .accessibility_live_region(|| nsh_core::LiveRegion::Polite)
            },
        ))
}

fn pace(d: Signal<Draft>) -> View {
    let action = |title, speed| {
        choice(
            title,
            move || d.with(|s| s.action_speed == speed),
            move || d.update(|s| s.action_speed = speed),
        )
        .accessibility_label(format!("操作速度 · {title}"))
    };
    let model = |title, speed| {
        choice(
            title,
            move || d.with(|s| s.model_speed == speed),
            move || d.update(|s| s.model_speed = speed),
        )
        .accessibility_label(format!("模型速度 · {title}"))
    };
    group()
        .child(toggle(
            "教学模式",
            "请模型边讲解边标注操作位置。",
            move || d.with(|s| s.teaching),
            move |v| d.update(|s| s.teaching = v),
        ))
        .child(rule())
        .child(line(
            "操作速度",
            "调整鼠标和键盘的操作节奏。",
            trough()
                .child(action("慢速", ActionSpeed::Deliberate))
                .child(action("均衡", ActionSpeed::Balanced))
                .child(action("快速", ActionSpeed::Fast)),
        ))
        .child(rule())
        .child(line(
            "模型速度",
            "偏好更快响应或更仔细地思考。",
            trough()
                .child(model("快速", ModelSpeed::Fast))
                .child(model("均衡", ModelSpeed::Balanced))
                .child(model("深入", ModelSpeed::Thorough)),
        ))
        .child(hint("教学模式和模型速度的效果取决于所选模型服务。"))
}

fn checkpoints(d: Signal<Draft>) -> impl IntoElement {
    const TITLE: &str = "每 10% 提醒，首次用到一半时暂停确认";
    const HELP: &str = "时长和 Token 分别计算。设为不限的项目不会触发提醒或暂停。";
    let checked = move || d.with(|s| s.budget_checkpoints);
    nsh_base::checkbox()
        .accessibility_label(TITLE)
        .accessibility_hint(HELP)
        .checked(checked)
        .on_change(move |value: &bool| d.update(|s| s.budget_checkpoints = *value))
        .flex_row()
        .items_start()
        .gap_2()
        .rounded(px(6.))
        .focus_visible(|s| s.outline(px(2.)).outline_color(WARM))
        .indicator(
            view()
                .size(px(18.))
                .rounded(px(5.))
                .border_1()
                .border_color(move || if checked() { INK } else { MUTED })
                .bg(move || if checked() { INK } else { PAPER })
                .items_center()
                .justify_center()
                .child(when(checked, || {
                    label("✓")
                        .accessibility_elements_hidden(true)
                        .text_color(PAPER)
                        .line_height(px(16.))
                        .font_weight(FontWeight::BOLD)
                })),
        )
        .child(
            view()
                .flex_1()
                .min_w_0()
                .gap_1()
                .child(label(TITLE).line_height(px(18.)))
                .child(hint(HELP)),
        )
}

fn budget(f: Form) -> View {
    let d = f.draft;
    let preset = |title, minutes: i64| {
        choice(
            title,
            move || d.with(|s| s.minutes().ok() == Some(minutes)),
            move || d.update(|s| s.budget_minutes = minutes.to_string()),
        )
        .accessibility_label(format!("会话时长预算 · {title}"))
    };
    group()
        .child(heading("会话预算"))
        .child(
            row()
                .items_start()
                .child(
                    view().flex_1().min_w_0().gap_1()
                        .child(label("时长（分钟）"))
                        .child(checked_field(
                            f.minutes_input,
                            field(
                                "会话时长预算（分钟）",
                                move || d.with(|s| s.budget_minutes.clone()),
                                move |v| d.update(|s| s.budget_minutes = v),
                            ).keyboard_type(KeyboardType::Number),
                            move || d.with(|s| s.minutes().is_err()),
                            "请输入 0 到 1440 之间的整数分钟。",
                        )),
                )
                .child(
                    view().flex_1().min_w_0().gap_1()
                        .child(label("Token 数"))
                        .child(checked_field(
                            f.tokens_input,
                            field(
                                "会话 Token 预算",
                                move || d.with(|s| s.budget_tokens.clone()),
                                move |v| d.update(|s| s.budget_tokens = v),
                            ).keyboard_type(KeyboardType::Number),
                            move || d.with(|s| s.tokens().is_err()),
                            "Token 数须为 0 到 10 亿之间的整数。",
                        )),
                ),
        )
        .child(
            row().flex_wrap().child(hint("常用时长")).child(trough()
                .child(preset("不限", 0))
                .child(preset("15 分钟", 15))
                .child(preset("30 分钟", 30))
                .child(preset("60 分钟", 60))),
        )
        .child(hint("每次会话单独计算，填 0 不限。时长最多 1440 分钟，Token 最多 10 亿。达到任一上限会暂停，你可以选择继续。"))
        .child(hint("每次回复结束后检查 Token 用量，最后一次回复可能超出预算。模型未返回 usage 字段时无法计量。"))
        .child(rule())
        .child(checkpoints(d))
}

pub(super) fn page(f: Form) -> View {
    view()
        .gap_3()
        .child(instructions(f.draft))
        .child(pace(f.draft))
        .child(budget(f))
}
