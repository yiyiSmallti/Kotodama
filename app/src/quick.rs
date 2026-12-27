//! The popup has two states. A system prompt is deliberately content-free.
//! Only an explicit visit mounts the editor and the last exchange.
use super::*;

// COOL is a conversation bubble background. Use a separate foreground
// colour for the speaker and mic indicator on the near-black quick panel.
const SPEECH_INK: AdaptiveColor = AdaptiveColor::rgb(0x9dcaff, 0x9dcaff);

pub(crate) fn quick(ui: Ui) -> impl IntoElement {
    provide_context(Night);
    dynamic(move || {
        if ui.uninvited.get() {
            passive(ui).into_element()
        } else {
            untracked(|| conversation(ui)).into_element()
        }
    })
}

fn passive(ui: Ui) -> View {
    row()
        .p(px(10.))
        .rounded(px(20.))
        .bg(BLACK)
        .child(
            label(move || {
                let s = ui.state.get();
                if s.budget_paused() {
                    "会话已暂停"
                } else if !s.tools.is_empty() || !s.confirmations.is_empty() {
                    "有操作等待确认"
                } else {
                    "会话需要处理"
                }
            })
            .min_w_0()
            .flex_1()
            .text_color(WARM_LIGHT),
        )
        .child(when(move || ui.controls.get().connected, move || stop(ui)))
        .child(primary("查看", move || crate::quick(ui)))
}

fn stop(ui: Ui) -> ButtonElement {
    press(move || ui.stop())
        .accessibility_label("停手")
        .disabled(move || ui.ending.get())
        .h(px(32.))
        .px(px(7.))
        .gap(px(3.))
        .rounded_full()
        .bg(tone(WARN).opacity(0.12))
        .child(glyph(icon::HAND, tone(WARN)))
        .child(label("停手").text_color(tone(WARN)))
}

fn heading(ui: Ui) -> View {
    row()
        .gap(px(6.))
        .px(px(13.))
        .pt(px(6.))
        .child(view().w(px(7.)).h(px(7.)).rounded_full().bg(move || {
            let s = ui.state.get();
            if s.speaking {
                SPEECH_INK
            } else if s.mic_on || ui.controls.get().connected {
                WARM_LIGHT
            } else {
                WHITE.opacity(0.4)
            }
        }))
        .child(
            label(move || {
                let c = ui.controls.get();
                let s = ui.state.get();
                let status = if ui.ending.get() {
                    "结束中"
                } else if c.connected {
                    words::activity(&s)
                } else if c.running {
                    c.status
                } else if s.error.is_some() {
                    "会话出错"
                } else if !s.conversation.is_empty() {
                    "会话已结束"
                } else {
                    "快捷对话"
                };
                let mode = if live(ui) {
                    "真实操作"
                } else if !c.running && ui.safety.get().live {
                    "真实操作需确认"
                } else {
                    "演练"
                };
                if s.input_steps > 0 && c.connected {
                    format!("{status} · {mode} · 本次 {} 步", s.input_steps)
                } else {
                    format!("{status} · {mode}")
                }
            })
            .min_w_0()
            .flex_1()
            .number_of_lines(1)
            .text_size(px(12.))
            .text_color(move || if live(ui) { tone(WARN) } else { WHITE }),
        )
        .child(when(
            move || ui.state.get().mic_available,
            move || {
                label(move || words::audio(&ui.state.get(), ui.running_safety.get().audio_file))
                    .text_size(px(12.))
                    .text_color(move || {
                        if ui.state.get().mic_on {
                            WARM_LIGHT
                        } else {
                            tone(MUTED)
                        }
                    })
            },
        ))
        .child(when(
            move || ui.offers_pause(),
            move || {
                press(move || ui.command(QuickCommand::PauseTask))
                    .accessibility_label("暂停任务")
                    .disabled(move || !ui.can_command())
                    .h(px(26.))
                    .px(px(9.))
                    .rounded_full()
                    .bg(WHITE.opacity(0.11))
                    .hover(|s| s.bg(WHITE.opacity(0.2)))
                    .child(label("暂停").text_color(WHITE).text_size(px(12.)))
            },
        ))
        .child(
            press(move || ui.close_quick())
                .h(px(28.))
                .px(px(3.))
                .accessibility_label("收起快捷框")
                .child(label("收起").text_color(tone(MUTED)).text_size(px(12.))),
        )
}

fn preview(lines: Vec<words::Row>) -> View {
    let mut body = view().gap(px(5.));
    for line in lines {
        let ink = if line.mine { SPEECH_INK } else { WARM_LIGHT };
        body = body.child(
            row()
                .items_start()
                .gap(px(7.))
                .child(
                    label(line.caption)
                        .text_color(ink)
                        .text_size(px(12.))
                        .line_height(px(19.)),
                )
                .child(
                    label(line.text)
                        .flex_1()
                        .min_w_0()
                        .line_height(px(19.))
                        .number_of_lines(if line.mine { 2 } else { 3 }),
                ),
        );
    }
    body
}

fn next_step(ui: Ui) -> View {
    let recent = computed(move || words::recent(&ui.state.get()));
    view()
        .gap(px(6.))
        .child(dynamic(move || preview(recent.get())))
        .child(when(
            move || !ui.controls.get().running && ui.confirm.get().is_none(),
            move || {
                row()
                    .child(
                        label(move || {
                            let safety = ui.safety.get();
                            match safety.voice_entry() {
                                VoiceEntry::Model if safety.voice == VoiceRoute::Mock => {
                                    "模拟模式，先打字试试"
                                }
                                VoiceEntry::Model if safety.voice == VoiceRoute::DictationOff => {
                                    "语音转写未开启"
                                }
                                VoiceEntry::Model => "本机识字仅支持文字",
                                VoiceEntry::Devices => "可打字，语音需开启麦克风",
                                VoiceEntry::AudioFile => "已指定音频文件",
                                VoiceEntry::Speak => "开麦前会请你确认",
                            }
                        })
                        .flex_1()
                        .min_w_0()
                        .text_color(tone(MUTED))
                        .text_size(px(12.)),
                    )
                    .child(voice_entry(ui, Editor::Quick))
            },
        ))
        .child(when(
            move || ui.needs_voice_setup(),
            move || setup_running(ui),
        ))
}

fn conversation(ui: Ui) -> View {
    let editor = Editor::Quick;
    let composing = signal(false);
    let (input, enter) = field(ui, editor, composing);
    let line = view()
        .child(heading(ui))
        .child(
            row()
                .items_end()
                .gap(px(5.))
                .px(px(9.))
                .py(px(5.))
                .child(
                    input
                        .flex_1()
                        .min_w_0()
                        .min_h(px(32.))
                        .max_h(px(90.))
                        .px(px(4.))
                        .py(px(7.)),
                )
                .child(when(move || ui.controls.get().connected, move || stop(ui)))
                .child(when(move || ui.has_mic(), move || mic(ui)))
                .child(
                    press(move || ui.submit(editor, composing.get()))
                        .accessibility_label(move || SharedString::from(ui.controls.get().send))
                        .disabled(move || !ui.can_send(editor, composing.get()))
                        .w(px(32.))
                        .h(px(32.))
                        .rounded_full()
                        .bg(tone(INK))
                        .hover(|s| s.opacity(0.88))
                        .child(glyph(icon::SEND, BLACK)),
                ),
        )
        .child(when(
            move || ui.controls.get().paused,
            move || {
                label(move || enter.get().hint())
                    .text_size(px(12.))
                    .text_color(move || {
                        if matches!(enter.get(), PauseKey::Ready(_)) {
                            WARM_LIGHT
                        } else {
                            tone(MUTED)
                        }
                    })
                    .number_of_lines(1)
                    .px(px(14.))
                    .pb(px(6.))
            },
        ));

    // Decision buttons occupy the top of the scroll area. Incoming words
    // below them must not move a target while the pointer is down.
    let expanded = signal(false);
    let details = view()
        .px(px(12.))
        .pb(px(10.))
        .gap(px(7.))
        .child(unsafe_note(ui))
        .child(start_prompt(ui, editor))
        .child(questions(ui))
        .child(when(
            move || ui.controls.get().paused,
            move || session_bar(ui, editor, composing),
        ))
        .child(dynamic(move || {
            error(ui).map(|e| {
                row()
                    .child(
                        label(e)
                            .text_color(tone(WARN))
                            .number_of_lines(3)
                            .flex_1()
                            .min_w_0(),
                    )
                    .child(if ui.blocked.get() {
                        control("查看权限", move || {
                            settings::show(ui, settings::Page::Permissions)
                        })
                    } else if ui.offers_retry() {
                        control("继续执行", move || ui.command(QuickCommand::RetryTask))
                            .disabled(move || !ui.can_command())
                    } else {
                        control("查看记录", move || crate::show_main(ui))
                    })
            })
        }))
        .child(next_step(ui))
        .child(
            row()
                .flex_wrap()
                .gap(px(5.))
                .child(control("对话记录", move || crate::show_main(ui)).px(px(9.)))
                .child(when(
                    move || ui.controls.get().connected && !ui.controls.get().paused,
                    move || {
                        control(
                            move || {
                                if expanded.get() {
                                    "收起选项"
                                } else {
                                    "会话选项"
                                }
                            },
                            move || expanded.update(|v| *v = !*v),
                        )
                        .px(px(9.))
                    },
                ))
                .child(view().flex_1())
                .child(when(
                    move || ui.controls.get().running && !ui.controls.get().paused,
                    move || {
                        control("结束会话", move || ui.end())
                            .px(px(9.))
                            .disabled(move || ui.ending.get())
                    },
                )),
        )
        .child(when(
            move || expanded.get() && ui.controls.get().connected && !ui.controls.get().paused,
            move || session_bar(ui, editor, composing),
        ));
    let dock = computed(move || ui.state.get().dock);
    let review = computed(move || {
        let s = ui.state.get();
        (
            ui.confirm.get(),
            s.confirmations.first().map(|q| q.action_id.clone()),
            s.tools.first().map(|t| t.number),
            s.budget_paused(),
            s.error.is_some(),
            ui.error.get().is_some(),
        )
    });
    quick_panel(
        move || dock.get(),
        line,
        details,
        move || {
            review.get();
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::Safety;
    use kotodama_app_core::{Confirmation, Line, Speaker};
    use nsh_core::desktop::{Display, DisplayId};
    use nsh_core::element::Root;
    use nsh_core::{ApproxTextEngine, Core, MountBatch, MountItem, NodeId};

    fn pending() -> Ui {
        let ui = Ui::fixture();
        ui.draft(Editor::Quick).set("私密草稿".into());
        ui.running_safety.replace(Safety {
            mic: true,
            voice: VoiceRoute::DirectLocal,
            ..Default::default()
        });
        let mut s = State::default();
        s.session_id = Some("test".into());
        s.mic_available = true;
        s.mic_on = true;
        s.speaking = true;
        s.confirmations.push(Confirmation {
            action_id: "a".into(),
            action: kotodama_proto::Action::Wait { duration_ms: 500 },
            question: "私密问题".into(),
            reason: String::new(),
            yes: "允许".into(),
            no: "拒绝".into(),
        });
        for (speaker, text) in [(Speaker::User, "私密转写"), (Speaker::Model, "正在回复")] {
            s.conversation.push_back(Line {
                speaker,
                text: text.into(),
                is_final: false,
            });
        }
        ui.state.set(s.into());
        ui
    }

    #[component]
    fn Passive() -> impl IntoElement {
        let ui = pending();
        ui.uninvited.set(true);
        quick(ui)
    }

    #[component]
    fn Invited() -> impl IntoElement {
        quick(pending())
    }

    #[component]
    fn Streaming() -> impl IntoElement {
        let ui = pending();
        view().child(quick(ui)).child(
            press(move || {
                ui.state.update(|value| {
                    let s = std::sync::Arc::make_mut(value);
                    s.speaking = false;
                    for line in &mut s.conversation {
                        line.is_final = true;
                    }
                    s.conversation.back_mut().unwrap().text = "最终回复".into();
                });
            })
            .accessibility_label("模拟回显"),
        )
    }

    #[component]
    fn Cold() -> impl IntoElement {
        let ui = Ui::fixture();
        ui.safety.update(|s| {
            s.voice = VoiceRoute::DirectLocal;
            s.mic = true;
        });
        quick(ui)
    }

    #[component]
    fn Main() -> impl IntoElement {
        let ui = Ui::fixture();
        ui.safety.update(|s| {
            s.voice = VoiceRoute::DirectLocal;
            s.mic = true;
        });
        ui.draft(Editor::Main).set("保留输入".into());
        ui.confirm.set(Some(Start::Speak(Editor::Main)));
        crate::views::main(ui)
    }

    fn find(batch: &MountBatch, name: &str) -> NodeId {
        batch
            .items
            .iter()
            .find_map(|item| match item {
                MountItem::ViewProps { id, props }
                    if props.accessibility.label.as_deref() == Some(name) =>
                {
                    Some(*id)
                }
                MountItem::Text { id, text, .. } if text.text == name => Some(*id),
                _ => None,
            })
            .unwrap_or_else(|| panic!("missing {name}"))
    }

    #[test]
    fn passive_review_does_not_mount_an_editor_or_reveal_content() {
        let mut core = Core::new(ApproxTextEngine, size(px(320.), px(400.)));
        core.mount_root(&Root::of::<Passive>());
        let batch = core.commit().unwrap();
        find(&batch, "有操作等待确认");
        find(&batch, "查看");
        assert!(!batch.items.iter().any(|item| match item {
            MountItem::Input { .. }
            | MountItem::InputValue { .. }
            | MountItem::Command {
                command: nsh_core::Command::Focus,
                ..
            } => true,
            MountItem::Text { text, .. } =>
                text.text.contains("私密") || text.text.contains("正在回复"),
            _ => false,
        }));
    }

    #[test]
    fn a_final_transcript_updates_in_place_without_focus_or_editor_changes() {
        use nsh_core::{EventKind, EventPayload};
        let mut core = Core::new(ApproxTextEngine, size(px(320.), px(480.)));
        core.mount_root(&Root::of::<Streaming>());
        let initial = core.commit().unwrap();
        let editor = find(&initial, "消息");
        let approval = find(&initial, "允许");
        let button = find(&initial, "模拟回显");
        let before = core.measure(approval).unwrap().page;
        assert!(core.component_event(button, EventKind::Press, &EventPayload::None));
        let update = core.commit().unwrap();
        find(&update, "最终回复");
        find(&update, "麦克风已开");
        assert_eq!(core.measure(approval).unwrap().page, before);
        assert!(core.measure(editor).is_some());
        assert!(!update.items.iter().any(|item| matches!(
            item,
            MountItem::Input { .. }
                | MountItem::InputValue { .. }
                | MountItem::Command {
                    command: nsh_core::Command::Focus,
                    ..
                }
        )));
    }

    #[test]
    fn narrow_popup_keeps_correction_and_decisions_above_the_live_transcript() {
        let mut core = Core::new(ApproxTextEngine, size(px(320.), px(400.)));
        let bounds = bounds(point(px(0.), px(0.)), size(px(320.), px(400.)));
        core.set_displays([Display::new(DisplayId(1), bounds, bounds, true)].into());
        core.mount_root(&Root::of::<Invited>());
        let batch = core.commit().unwrap();
        let position = |name| {
            let m = core.measure(find(&batch, name)).unwrap();
            assert!(
                m.page.x.0 >= 0.
                    && m.page.x.0 + m.frame.size.width.0 <= 320.
                    && m.frame.size.width.0 > 0.,
                "{name}: {m:?}"
            );
            m.page.y.0
        };
        for name in [
            "正在收音",
            "消息",
            "停手",
            "关闭麦克风并打断本轮",
            "发送",
            "拒绝",
            "允许",
        ] {
            assert!(position(name) < 330., "{name}");
        }
        assert!(position("允许") < position("私密转写"));
        assert!(position("你 · 转写中") < position("模型 · 回复中"));
        find(&batch, "正在回复");
    }

    #[test]
    fn cold_speech_is_visible_and_a_main_window_prompt_keeps_the_editor() {
        let mut core = Core::new(ApproxTextEngine, size(px(320.), px(400.)));
        core.mount_root(&Root::of::<Cold>());
        let batch = core.commit().unwrap();
        find(&batch, "开始说话");
        find(&batch, "开麦前会请你确认");
        let mut core = Core::new(ApproxTextEngine, size(px(420.), px(560.)));
        core.mount_root(&Root::of::<Main>());
        let batch = core.commit().unwrap();
        for name in ["同意并开麦", "取消", "消息"] {
            let m = core.measure(find(&batch, name)).unwrap();
            assert!(
                m.page.y.0 > 0. && m.page.y.0 + m.frame.size.height.0 <= 560.,
                "{name}: {m:?}"
            );
        }
    }
}
