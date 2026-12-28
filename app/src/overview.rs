//! Shared entry points for the record window and explicitly opened popup.
//! A system-invited popup must never mount these controls or their content.
use super::*;
use kotodama_proto::{Action, ActionStatus};

pub(super) fn presets(ui: Ui) -> bool {
    cfg!(target_os = "macos")
        && !ui.controls.get().running
        && ui.safety.get().voice == VoiceRoute::Mock
        && ui.confirm.get().is_none()
}

pub(super) fn preset_buttons(ui: Ui) -> View {
    row()
        .flex_wrap()
        .gap(px(6.))
        .child(
            control("键盘演练", move || settings::preview_preset(ui, false))
                .accessibility_label("配置 Magpie 键盘演练")
                .disabled(move || ui.composing())
                .px(px(10.)),
        )
        .child(
            control("语音演练", move || settings::preview_preset(ui, true))
                .accessibility_label("配置 Magpie 语音演练")
                .disabled(move || ui.composing())
                .px(px(10.)),
        )
}

pub(super) fn switch_voice(ui: Ui) -> impl IntoElement {
    when(
        move || ui.can_switch_to_voice(),
        move || {
            press(move || ui.switch_to_voice())
                .disabled(move || ui.composing())
                .accessibility_label("切换到语音，先核对设置")
                .rounded_full()
                .bg(tone(FILL))
                .h(px(30.))
                .px(px(8.))
                .gap_1()
                .child(glyph(icon::MIC, tone(WARM)))
                .child(label("切换到语音").text_size(px(12.)))
        },
    )
}

/// A compact status, never the contents of a keystroke, app name, or an
/// executor error. The full record is a separate, explicit destination.
fn last_step(s: &State) -> Option<String> {
    if s.session_id.is_none() || s.actions.len() <= s.closed_actions() {
        return None;
    }
    let entry = s.actions.back()?;
    let verb = match &entry.action {
        Action::Click { .. } => "点击",
        Action::MouseMove { .. } => "移动",
        Action::MouseDown { .. } => "按下",
        Action::MouseUp { .. } => "松开",
        Action::Drag { .. } => "拖动",
        Action::Scroll { .. } => "滚动",
        Action::TypeText { .. } => "输入",
        Action::Key { .. } | Action::HoldKey { .. } => "按键",
        Action::LaunchApp { .. } => "打开应用",
        Action::Wait { .. } => "等待",
    };
    let state = match entry.status {
        None if s
            .confirmations
            .iter()
            .any(|q| q.action_id == entry.action_id) =>
        {
            "待确认"
        }
        None => "等待结果",
        Some(ActionStatus::Done) if entry.mode == Mode::DryRun => "已演练",
        Some(ActionStatus::Done) => "已执行",
        Some(ActionStatus::Failed) => "失败",
        Some(ActionStatus::Cancelled) => "已取消",
        Some(ActionStatus::Blocked) => "已拦截",
        Some(ActionStatus::Stale) => "已跳过",
    };
    Some(format!("{verb} · {state}"))
}

pub(super) fn connection(ui: Ui, editor: Editor) -> View {
    let step = computed(move || last_step(&ui.state.get()));
    let shortcut = |name, path, target, text: fn(crate::session::Safety) -> String| {
        let fill = tone(FILL);
        press(move || settings::show(ui, target))
            .accessibility_label(name)
            .rounded(px(6.))
            .px(px(3.))
            .h(px(26.))
            .gap(px(4.))
            .hover(move |s| s.bg(fill))
            .child(glyph(path, tone(MUTED)))
            .child(
                label(move || format!("{} ›", text(ui.active_setup())))
                    .text_size(px(12.))
                    .text_color(tone(INK))
                    .number_of_lines(1),
            )
    };
    row()
        .gap(px(6.))
        .flex_wrap()
        .child(shortcut(
            "模型设置",
            icon::SPARK,
            settings::Page::Model,
            |s| {
                if s.model.is_empty() {
                    "模型设置".into()
                } else {
                    s.model
                }
            },
        ))
        .child(shortcut(
            "画面与声音设置",
            icon::SCREEN,
            settings::Page::Devices,
            |s| s.source(),
        ))
        .child(view().flex_1())
        .child(dynamic(move || {
            let title = step.get()?;
            Some(
                press(move || {
                    if editor == Editor::Quick {
                        crate::show_record(ui, Page::Actions);
                    } else {
                        ui.visit(Page::Actions);
                    }
                })
                .accessibility_label("查看最近动作")
                .h(px(26.))
                .px(px(5.))
                .rounded(px(6.))
                .bg(tone(COOL))
                .child(label(format!("{title} ›")).text_size(px(12.))),
            )
        }))
}

pub(super) fn clear_button(ui: Ui) -> ButtonElement {
    control(
        move || {
            if ui.cleared.get().is_some() {
                "已送达"
            } else {
                "清除标注"
            }
        },
        move || ui.command(QuickCommand::Clear),
    )
    .accessibility_label("清除标注")
    .px(px(8.))
    .min_w(px(68.))
    .disabled(move || !ui.can_command())
}

// Keep the message readable even if two routes are needed. A permission
// check and a fresh session are different actions from replaying a draft.
pub(super) fn recovery(ui: Ui, editor: Editor) -> impl IntoElement {
    let issue = computed(move || {
        let message = error(ui)?;
        Some((
            message,
            ui.blocked.get(),
            ui.offers_retry(),
            ui.can_retry_start(),
        ))
    });
    dynamic(move || {
        let (message, blocked, retry, restart) = issue.get()?;
        let mut actions = row().gap(px(5.)).flex_wrap().justify_end();
        if blocked {
            actions = actions.child(
                control("查看权限", move || {
                    settings::show(ui, settings::Page::Permissions)
                })
                .px(px(9.)),
            );
        }
        if !blocked && !retry {
            actions = actions.child(
                control("查看日志", move || {
                    if editor == Editor::Quick {
                        crate::show_record(ui, Page::Logs);
                    } else {
                        ui.visit(Page::Logs);
                    }
                })
                .px(px(9.)),
            );
        }
        if retry {
            actions = actions.child(
                primary(
                    if blocked {
                        "重新检查并继续"
                    } else {
                        "继续执行"
                    },
                    move || ui.command(QuickCommand::RetryTask),
                )
                .px(px(10.))
                .disabled(move || !ui.can_command()),
            );
        } else if restart {
            actions = actions.child(primary("重新开始", move || ui.retry_from(editor)).px(px(10.)));
        }
        Some(
            view()
                .px(px(10.))
                .py(px(7.))
                .gap(px(5.))
                .rounded(px(12.))
                .bg(tone(WARN).opacity(0.1))
                .child(
                    label(message)
                        .text_color(tone(WARN))
                        .line_height(px(18.))
                        .accessibility_live_region(|| nsh_core::LiveRegion::Polite),
                )
                .child(actions),
        )
    })
}

fn seed(ui: Ui, text: &'static str) -> ButtonElement {
    let draft = ui.draft(Editor::Main);
    let available = move || {
        draft.with(String::is_empty)
            && !ui.composing()
            && ui.confirm.get().is_none()
            && !ui.controls.get().paused
    };
    press(move || {
        if available() {
            draft.set(text.into());
        }
    })
    .disabled(move || !available())
    .accessibility_label(format!("填入草稿，{text}"))
    .min_h(px(30.))
    .px(px(10.))
    .rounded_full()
    .border_1()
    .border_color(RULE)
    .hover(|s| s.bg(FILL))
    .child(label(text).text_size(px(12.)))
}

pub(super) fn welcome(ui: Ui) -> impl IntoElement {
    view()
        .min_h(relative(1.))
        .items_center()
        .justify_center()
        .gap(px(10.))
        .py(px(12.))
        .child(orb(42.).mb(px(2.)))
        .child(
            label(move || {
                if ui.controls.get().paused {
                    "会话已暂停"
                } else if ui.running_safety.get().audio_file && ui.state.get().mic_on {
                    "正在使用音频文件"
                } else if ui.has_mic()
                    && ui.state.get().mic_on
                    && ui.running_safety.get().voice_entry() == VoiceEntry::Speak
                {
                    "说吧，我在听"
                } else if ui.controls.get().running {
                    "输入你想做的事"
                } else {
                    "想让我做点什么？"
                }
            })
            .text_size(px(20.))
            .font_weight(FontWeight::SEMIBOLD),
        )
        .child(
            label(move || {
                let s = ui.active_setup();
                if !ui.controls.get().running && s.live {
                    "开始前会请你确认真实操作"
                } else if !s.screen {
                    "只使用测试画面，看不到你的桌面"
                } else if !live(ui) && !s.live {
                    "可查看屏幕，不会操作鼠标或键盘"
                } else {
                    ui.mode_label()
                }
            })
            .text_color(MUTED)
            .text_center(),
        )
        .child(when(
            move || !ui.controls.get().paused,
            move || {
                dynamic(move || {
                    let s = ui.active_setup();
                    let first = match s.voice {
                        VoiceRoute::Mock | VoiceRoute::TextOnly => "怎么开始",
                        _ if s.screen => "介绍一下当前画面",
                        _ => "怎么复制",
                    };
                    let second = if s.island && s.voice != VoiceRoute::TextOnly {
                        "帮我圈出屏幕右上角"
                    } else if s.voice == VoiceRoute::Mock {
                        "怎么复制"
                    } else if s.voice == VoiceRoute::TextOnly && s.island {
                        "圈出保存按钮"
                    } else {
                        "怎么撤销"
                    };
                    row()
                        .flex_wrap()
                        .justify_center()
                        .child(seed(ui, first))
                        .child(
                            (s.voice != VoiceRoute::TextOnly || s.island).then(|| seed(ui, second)),
                        )
                })
            },
        ))
        .child(when(
            move || !ui.controls.get().running && !ui.can_retry_start(),
            move || {
                primary("开始会话", move || {
                    ui.start(Start::Session(Editor::Main), false)
                })
                .disabled(move || ui.ending.get() || ui.confirm.get().is_some())
                .min_h(px(36.))
                .px(px(22.))
                .rounded_full()
                .mt(px(3.))
            },
        ))
        .child(when(
            move || presets(ui),
            move || {
                view()
                    .items_center()
                    .gap(px(8.))
                    .mt(px(6.))
                    .child(
                        label("用 Magpie 5.3 Flash 查看真实屏幕")
                            .text_color(MUTED)
                            .text_size(px(12.)),
                    )
                    .child(preset_buttons(ui))
            },
        ))
}
