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
                } else if ui.offers_retry() {
                    "任务已暂停"
                } else if s.turn == kotodama_app_core::Turn::NeedsUser {
                    "需要你接手"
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
                    ui.activity()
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
                                    if cfg!(target_os = "macos") {
                                        "可打字试用，或配置 Magpie 语音"
                                    } else {
                                        "模拟模式，先打字试试"
                                    }
                                }
                                VoiceEntry::Model if safety.voice == VoiceRoute::DictationOff => {
                                    "语音转写未开启"
                                }
                                VoiceEntry::Model => "本机识字仅支持文字",
                                VoiceEntry::Devices => "可打字，语音需开启麦克风",
                                VoiceEntry::AudioFile => "已指定音频文件",
                                VoiceEntry::Speak if ui.standby_enabled() => {
                                    "已待命，按语音键即可说话"
                                }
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
    let composing = ui.quick_composing;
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
                .child(speaker(ui))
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
        .child(handoff_note(ui))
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
                    } else if ui.can_retry_start() {
                        control("重新开始", move || ui.retry_start())
                    } else if ui.offers_retry() {
                        control("继续执行", move || ui.command(QuickCommand::RetryTask))
                            .disabled(move || !ui.can_command())
                    } else {
                        control("查看记录", move || crate::show_main(ui))
                    })
            })
        }))
        .child(keep_task(ui, editor))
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
    let anchor = computed(move || (ui.state.get().dock, ui.quick_display()));
    let review = computed(move || {
        let s = ui.state.get();
        (
            ui.confirm.get().map(|request| (request, ui.safety.get())),
            s.confirmations.first().map(|q| q.action_id.clone()),
            s.tools.first().map(|t| t.number),
            s.budget_paused(),
            s.error.is_some(),
            ui.error.get().is_some(),
        )
    });
    quick_panel(
        move || anchor.get(),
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
        s.speaker_available = true;
        s.speaker_on = true;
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
    fn PlaybackOnly() -> impl IntoElement {
        let ui = pending();
        ui.state.update(|value| {
            let s = std::sync::Arc::make_mut(value);
            s.mic_available = false;
            s.mic_on = false;
            s.speaking = false;
        });
        view().flex_1().child(crate::views::main(ui)).child(
            press(move || {
                ui.state.update(|value| {
                    std::sync::Arc::make_mut(value).speaker_on = false;
                });
            })
            .accessibility_label("模拟静音回执"),
        )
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
    fn main_speaker_works_without_mic_and_tracks_receipts_during_review() {
        use nsh_core::{EventKind, EventPayload};
        let mut core = Core::new(ApproxTextEngine, size(px(420.), px(560.)));
        core.mount_root(&Root::of::<PlaybackOnly>());
        let initial = core.commit().unwrap();
        let selected = |batch: &MountBatch, name, on| {
            let button = find(batch, name);
            assert!(batch.items.iter().any(|item| matches!(item,
                MountItem::ViewProps { id, props } if *id == button
                    && props.accessibility.state.selected == on
                    && !props.accessibility.state.disabled
            )));
        };
        selected(&initial, "关闭扬声器", true);
        find(&initial, "扬声器已开");
        let editor = find(&initial, "消息");
        let approval = find(&initial, "允许");
        let before = core.measure(approval).unwrap().page;
        let receipt = find(&initial, "模拟静音回执");
        assert!(core.component_event(receipt, EventKind::Press, &EventPayload::None));
        let update = core.commit().unwrap();
        selected(&update, "打开扬声器", false);
        find(&update, "扬声器已关");
        assert_eq!(core.measure(approval).unwrap().page, before);
        assert!(core.measure(editor).is_some());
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
            "关闭麦克风",
            "关闭扬声器",
            "发送",
            "拒绝",
            "允许",
        ] {
            assert!(position(name) < 330., "{name}");
        }
        let mut right = 0.;
        for name in ["消息", "停手", "关闭麦克风", "关闭扬声器", "发送"] {
            let m = core.measure(find(&batch, name)).unwrap();
            assert!(m.page.x.0 >= right, "{name}: {m:?}");
            assert!(m.frame.size.width.0 >= if name == "消息" { 96. } else { 32. });
            right = m.page.x.0 + m.frame.size.width.0;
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

    #[cfg(target_os = "macos")]
    mod quick {
        use super::*;
        use kotodama_app_core::settings::Settings;
        use nsh_core::{EventKind, EventPayload, ViewKind};
        use nsh_platform_macos::CoreTextEngine;

        fn voice_fixture(live: bool, features: &str) -> Ui {
            let ui = Ui::fixture();
            // The real voice button reloads this private fixture file on every press.
            let config = format!(
                "[client]\nscreen='native'\nmic=true\nlive={live}\n\
                     [gateway]\nmodel='direct'\napi_base='{}'\napi_model='{}'\n\
                     speech_language='zh-CN'\nbarge_in=true\n\
                     {features}\n",
                settings::MAGPIE_BASE,
                settings::MAGPIE_MODEL
            );
            std::fs::write(ui.config.get(), config).unwrap();
            ui.sync_settings(&Settings::load(&ui.config.get()).unwrap());
            ui.popup
                .replace(Some(nsh_core::element::desktop::current_window()));
            ui
        }

        fn unapproved(ui: Ui) -> impl IntoElement {
            // Watch the launch boundary too: the fixture never delivers a device receipt.
            effect(move || {
                if let Some(request) = ui.confirm.get() {
                    assert_eq!(request, Start::Speak(Editor::Quick));
                }
                assert!(!ui.standby_enabled() && !ui.controls.get().running);
                let running = ui.running_safety.get();
                assert!(!running.mic && !running.screen && !ui.state.get().mic_on);
            });
            crate::views::quick(ui)
        }

        #[component]
        fn Rehearsal() -> impl IntoElement {
            unapproved(voice_fixture(false, ""))
        }

        #[component]
        fn Live() -> impl IntoElement {
            unapproved(voice_fixture(
                true,
                "early_navigation=true\nvisual_recall=true",
            ))
        }

        #[component]
        fn NavigationOnly() -> impl IntoElement {
            unapproved(voice_fixture(true, "early_navigation=true"))
        }

        #[component]
        fn RecallOnly() -> impl IntoElement {
            unapproved(voice_fixture(false, "visual_recall=true"))
        }

        #[component]
        fn Remember() -> impl IntoElement {
            let mut ui = voice_fixture(false, "");
            // No worker notifies the fixture of session end. Render the idle controls
            // again only after the real approval handler has requested a launch.
            let controls = ui.controls;
            let idle = controls.get();
            ui.controls = computed(move || {
                let current = controls.get();
                if current.running && ui.standby_enabled() {
                    idle
                } else {
                    current
                }
            });
            crate::views::quick(ui)
        }

        struct Popup {
            core: Core<CoreTextEngine>,
            batch: MountBatch,
            scroll: NodeId,
            area: Bounds<Points>,
        }

        impl Popup {
            fn open(root: Root, width: f32, height: f32) -> Self {
                let area = bounds(point(px(0.), px(0.)), size(px(width), px(height)));
                // Use the app's Chinese line wrapping without opening a native window.
                let mut core = Core::new(CoreTextEngine::default(), area.size);
                core.set_displays([Display::new(DisplayId(1), area, area, true)].into());
                core.mount_root(&root);
                let batch = core.commit().unwrap();
                let scroll = batch
                    .items
                    .iter()
                    .find_map(|item| match item {
                        MountItem::Create {
                            id,
                            kind: ViewKind::Scroll,
                        } => Some(*id),
                        _ => None,
                    })
                    .unwrap();
                Self {
                    core,
                    batch,
                    scroll,
                    area,
                }
            }

            fn frame(&self, id: NodeId) -> Bounds<Points> {
                let m = self.core.measure(id).unwrap();
                bounds(m.page, m.frame.size)
            }

            fn visible(&self, id: NodeId, name: &str) -> Bounds<Points> {
                let viewport = self.frame(self.scroll).intersect(&self.area);
                let rect = self.frame(id);
                assert!(
                    !rect.is_empty() && rect.is_contained_within(&viewport),
                    "{name}: {rect:?} in {viewport:?}"
                );
                rect
            }

            fn text(&self, phrase: &str) -> Option<NodeId> {
                self.batch.items.iter().find_map(|item| match item {
                    MountItem::Text { id, text, .. } if text.text.contains(phrase) => Some(*id),
                    _ => None,
                })
            }

            fn line(&self, phrase: &str) -> Bounds<Points> {
                let id = self
                    .text(phrase)
                    .unwrap_or_else(|| panic!("missing text {phrase}"));
                self.visible(id, phrase)
            }

            fn button(&self, name: &str) -> NodeId {
                // A label such as “取消” may be a text child of the press target.
                let mut path = Vec::new();
                self.core.key_path(find(&self.batch, name), &mut path);
                let id = path
                    .into_iter()
                    .find(|&id| self.core.listens(id, EventKind::Press))
                    .unwrap_or_else(|| panic!("missing enabled button {name}"));
                self.visible(id, name);
                id
            }

            fn click(&mut self, name: &str) {
                let id = self.button(name);
                assert!(
                    self.core
                        .component_event(id, EventKind::Press, &EventPayload::None)
                );
                self.batch = self.core.commit().unwrap();
            }
        }

        #[test]
        fn standby_disclosure_precedes_both_choices_and_cancel_keeps_devices_off() {
            let mut panel = Popup::open(Root::of::<Rehearsal>(), crate::WIDTH, 768.);
            panel.line("开麦前会请你确认");
            panel.click("开始说话");
            let remember = panel.frame(panel.button("同意开麦并记住到退出"));
            let once = panel.frame(panel.button("同意并开麦"));
            for phrase in [
                "直接开麦并录制这块屏幕",
                "键盘呼出不会开麦",
                "可能转发到云端",
                "可从菜单栏取消授权",
            ] {
                let note = panel.line(phrase);
                assert!(note.bottom() <= remember.top().min(once.top()), "{phrase}");
            }
            panel.click("取消");
            panel.line("开麦前会请你确认");
            panel.click("开始说话");
            panel.button("同意开麦并记住到退出");
        }

        #[test]
        fn remembering_consent_changes_the_next_idle_microphone_hint() {
            let mut panel = Popup::open(Root::of::<Remember>(), crate::WIDTH, 768.);
            panel.click("开始说话");
            panel.click("同意开麦并记住到退出");
            panel.line("已待命，按语音键即可说话");
        }

        #[test]
        fn live_navigation_and_recall_are_visible_before_mic_confirmation_without_standby() {
            let mut panel = Popup::open(Root::of::<Live>(), 320., 768.);
            panel.click("开始说话");
            let accept = panel.frame(panel.button("确认真实操作并开麦"));
            for phrase in [
                "已开启提前导航",
                "不会提前输入、发送或提交",
                "已开启画面回顾",
                "短时保留的关键帧发送给模型",
                "私人信息",
            ] {
                assert!(panel.line(phrase).bottom() <= accept.top(), "{phrase}");
            }
            assert!(panel.text("记住到退出").is_none());
            panel.click("取消");
            panel.line("开麦前会请你确认");
        }

        #[test]
        fn each_optional_disclosure_can_appear_alone_and_precludes_standby() {
            let navigation = "已开启提前导航";
            let recall = "已开启画面回顾";
            for (root, shown, hidden, action) in [
                (
                    Root::of::<NavigationOnly>(),
                    navigation,
                    recall,
                    "确认真实操作并开麦",
                ),
                (Root::of::<RecallOnly>(), recall, navigation, "同意并开麦"),
            ] {
                let mut panel = Popup::open(root, crate::WIDTH, 768.);
                panel.click("开始说话");
                let accept = panel.frame(panel.button(action));
                assert!(panel.line(shown).bottom() <= accept.top());
                assert!(panel.text(hidden).is_none() && panel.text("记住到退出").is_none());
                panel.click("取消");
            }
        }

        #[test]
        fn short_popup_can_scroll_to_the_disclosures_and_actions() {
            for (root, notices, action) in [
                (
                    Root::of::<Rehearsal>(),
                    ["直接开麦并录制", "可从菜单栏取消授权"],
                    "同意开麦并记住到退出",
                ),
                (
                    Root::of::<Live>(),
                    ["已开启提前导航", "已开启画面回顾"],
                    "确认真实操作并开麦",
                ),
            ] {
                let mut panel = Popup::open(root, 320., 400.);
                panel.click("开始说话");
                let viewport = panel.frame(panel.scroll);
                let content = panel
                    .batch
                    .items
                    .iter()
                    .find_map(|item| match item {
                        MountItem::ScrollContent { id, size } if *id == panel.scroll => Some(*size),
                        _ => None,
                    })
                    .unwrap();
                let end = (content.height - viewport.size.height).max(px(0.));
                panel
                    .core
                    .set_scroll_offset(panel.scroll, point(px(0.), end), u32::MAX);
                for phrase in notices {
                    panel.line(phrase);
                }
                panel.button(action);
                panel.click("取消");
            }
        }
    }
}

#[cfg(all(test, target_os = "macos"))]
mod screen_review {
    use super::*;
    use crate::session::Safety;
    use nsh_core::desktop::{Display, DisplayId};
    use nsh_core::element::Root;
    use nsh_core::{ApproxTextEngine, Core, MountItem, ViewKind};

    #[component]
    fn LiveReview() -> impl IntoElement {
        let ui = Ui::fixture();
        ui.safety.set(Safety {
            live: true,
            direct: true,
            mic: true,
            screen: true,
            monitor: Some(1),
            target: ui.screens.with(|screens| screens.target(Some(1))),
            voice: VoiceRoute::DirectLocal,
            early_scroll: true,
            kill_switch: true,
            ..Default::default()
        });
        ui.confirm.set(Some(Start::Speak(Editor::Quick)));
        quick(ui)
    }

    #[test]
    fn live_prompt_discloses_the_exact_screen_and_irreversible_scroll_before_the_button() {
        let mut core = Core::new(ApproxTextEngine, size(px(320.), px(900.)));
        let primary = bounds(point(px(0.), px(0.)), size(px(1400.), px(900.)));
        let left = bounds(point(px(-320.), px(42.)), size(px(320.), px(410.)));
        core.set_displays(
            [
                Display::new(DisplayId(1), primary, primary, true),
                Display::new(DisplayId(2), left, left, false),
            ]
            .into(),
        );
        core.mount_root(&Root::of::<LiveReview>());
        let batch = core.commit().unwrap();
        let line = |needle: &str| {
            batch
                .items
                .iter()
                .find_map(|item| match item {
                    MountItem::Text { id, text, .. } if text.text.contains(needle) => {
                        Some(core.measure(*id).unwrap())
                    }
                    _ => None,
                })
                .unwrap_or_else(|| panic!("missing {needle}"))
        };
        let accept = line("确认真实操作并开麦");
        for phrase in [
            "选择显示器",
            "录制显示器 2",
            "仅限 Mac 直连 GLM-5.3-Flash",
            "无需同时打开预取",
            "向下滚动一屏",
            "无法撤销",
            "不会提前点击或输入",
            "Esc",
        ] {
            let message = line(phrase);
            assert!(message.page.y.0 < accept.page.y.0, "{phrase}");
            assert!(
                message.page.x.0 >= 0. && message.page.x.0 + message.frame.size.width.0 <= 320.
            );
        }
        assert!(!batch.items.iter().any(
            |item| matches!(item, MountItem::Text {text,..} if text.text.contains("已开启预取"))
        ));
        let scroll = batch
            .items
            .iter()
            .find_map(|item| match item {
                MountItem::Create {
                    id,
                    kind: ViewKind::Scroll,
                } => Some(core.measure(*id).unwrap()),
                _ => None,
            })
            .unwrap();
        assert!(scroll.frame.size.height.0 > 100.);
        assert!(scroll.page.y.0 + scroll.frame.size.height.0 <= 410. - 37.);
    }
}
