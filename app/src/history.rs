//! Search and copy stay local to the open record window.
use super::*;

fn searchable(text: &str) -> String {
    // ASR and the UI often insert spaces between a number and Chinese text.
    text.chars()
        .filter(|ch| !ch.is_whitespace())
        .flat_map(char::to_lowercase)
        .collect()
}

fn matches(line: &words::Row, needle: &str) -> bool {
    needle.is_empty()
        || searchable(&line.text).contains(needle)
        || searchable(&line.caption).contains(needle)
}

fn copy_reply(line: impl Fn() -> words::Row + Copy + 'static) -> impl IntoElement {
    when(
        move || line().copyable,
        move || {
            let feedback = signal("复制");
            let send = move || {
                let row = line();
                if !row.copyable || feedback.get() != "复制" {
                    return;
                }
                feedback.set("复制中");
                spawn(async move {
                    let result = match set_clipboard_text(row.text).await {
                        ClipboardWrite::Written => "已复制",
                        ClipboardWrite::Failed => "复制失败",
                        ClipboardWrite::Requested => "已请求",
                    };
                    feedback.try_set(result);
                    set_timeout(std::time::Duration::from_millis(1400), move || {
                        feedback.try_set("复制");
                    });
                });
            };
            press(send)
                .accessibility_label("复制这条回复")
                .px(px(6.))
                .min_h(px(24.))
                .rounded(px(6.))
                .hover(|s| s.bg(FILL))
                .child(
                    label(move || feedback.get())
                        .text_size(px(11.))
                        .text_color(MUTED),
                )
        },
    )
}

fn bubble(line: impl Fn() -> words::Row + Copy + 'static, page: Page) -> View {
    let mine = move || page == Page::Talk && line().mine;
    match page {
        Page::Talk => view()
            .max_w_full()
            .px(move || px(if mine() { 13.0 } else { 0.0 }))
            .py(move || px(if mine() { 8.0 } else { 2.0 }))
            .rounded(px(16.0))
            .bg(move || if mine() { COOL } else { COOL.opacity(0.0) })
            .child(
                row()
                    .child(
                        label(move || line().caption)
                            .text_color(MUTED)
                            .text_size(px(11.)),
                    )
                    .child(copy_reply(line)),
            )
            .child(
                label(move || line().text)
                    .text_size(px(14.0))
                    .line_height(px(21.0)),
            ),
        Page::Actions => notice()
            .gap(px(3.0))
            .child(label(move || line().text))
            .child(
                label(move || line().caption)
                    .text_size(px(11.0))
                    .text_color(MUTED),
            ),
        Page::Logs => view().child(
            label(move || line().text)
                .font_family("Menlo, Consolas, monospace")
                .text_size(px(11.0))
                .line_height(px(17.0))
                .text_color(MUTED),
        ),
    }
}

pub(super) fn history(
    ui: Ui,
    page: Signal<Page>,
    reviewing: impl Fn() -> bool + Copy + 'static,
) -> View {
    let mut tabs = trough().self_center();
    for (tab, name) in [
        (Page::Talk, "对话"),
        (Page::Actions, "动作"),
        (Page::Logs, "日志"),
    ] {
        tabs = tabs.child(choice(
            name,
            move || page.get() == tab,
            move || page.set(tab),
        ));
    }
    let search = signal(false);
    let query = signal(String::new());
    let input_ref = element_ref();
    let end_search = move || {
        search.set(false);
        query.set(String::new());
        ui.find_composing.set(false);
    };
    let find = move || {
        if ui.composing() {
            return;
        }
        if search.get() {
            input_ref.focus();
            input_ref.select_all();
        } else {
            search.set(true);
        }
    };
    on_key_with(
        "mod+f",
        KeyOptions {
            when: When::Always,
            ..Default::default()
        },
        move |_| find(),
    );
    cleanup(move || {
        ui.find_composing.try_set(false);
    });
    let needle = computed(move || query.with(|t| searchable(t)));
    let lines = computed(move || {
        let mut result = page.get().rows(&ui.state.get(), ui.error.get());
        let needle = needle.get();
        if !needle.is_empty() {
            result.retain(|row| matches(row, &needle));
        }
        result
    });
    let area = element_ref();
    let follow = signal(true);
    let last = stored(px(0.0));
    let latest = move || {
        follow.set(true);
        area.scroll_to_end(false);
    };
    let layout = move |_: &Bounds<Points>| {
        if follow.get_untracked() {
            area.scroll_to_end(false);
        }
    };
    effect(move || {
        page.get();
        needle.get();
        latest();
    });
    effect(move || {
        ui.record_visit.get();
        if !ui.find_composing.get_untracked() {
            end_search();
            latest();
        }
    });
    let empty = move || {
        !search.get() && page.get() == Page::Talk && !reviewing() && lines.with(Vec::is_empty)
    };
    let navigation = row()
        .child(tabs)
        .child(view().flex_1())
        .child(when(
            move || !follow.get() && !empty(),
            move || {
                control("到最新", latest)
                    .accessibility_label("回到最新记录")
                    .px(px(9.))
            },
        ))
        .child(
            control(
                move || {
                    if search.get() {
                        "关闭查找"
                    } else {
                        "查找"
                    }
                },
                move || {
                    if search.get() {
                        end_search();
                    } else {
                        find();
                    }
                },
            )
            .accessibility_label(move || {
                SharedString::from(if search.get() {
                    "关闭查找"
                } else {
                    "查找"
                })
            })
            .px(px(10.))
            .disabled(move || ui.composing()),
        );
    view()
        .gap(px(8.0))
        .child(navigation)
        .child(when(
            move || search.get(),
            move || {
                row()
                    .rounded(px(9.))
                    .bg(PAPER)
                    .border_1()
                    .border_color(RULE)
                    .px(px(10.))
                    .child(
                        input()
                            .element_ref(&input_ref)
                            .auto_focus(true)
                            .label("查找当前记录")
                            .value(query)
                            .placeholder(move || match page.get() {
                                Page::Talk => "查找对话",
                                Page::Actions => "查找动作或结果",
                                Page::Logs => "查找日志",
                            })
                            .placeholder_color(|| color(MUTED))
                            .auto_capitalize(AutoCapitalize::None)
                            .auto_correct(false)
                            .on_change(move |text: &str| query.set(text.into()))
                            .on_composition_change(move |e: &Composition| {
                                ui.find_composing.set(e.composing)
                            })
                            .on_blur(move || ui.find_composing.set(false))
                            .submit_behavior(SubmitBehavior::Submit)
                            .on_submit(move |_: &str| {
                                if !ui.find_composing.get() {
                                    latest();
                                }
                            })
                            .flex_1()
                            .min_w_0()
                            .h(px(32.))
                            .text_size(px(13.))
                            .text_color(INK),
                    )
                    .child(
                        label(move || format!("{} 条", lines.with(Vec::len)))
                            .text_size(px(12.))
                            .text_color(MUTED),
                    )
            },
        ))
        .child(when(empty, move || {
            scroll().flex_1().min_h_0().child(welcome(ui))
        }))
        .child(when(
            move || !empty(),
            move || {
                scroll()
                    .element_ref(&area)
                    .label("记录列表")
                    .flex_1()
                    .min_h_0()
                    .focusable(true)
                    .on_layout(layout)
                    .on_scroll(move |e: &ScrollEvent| {
                        if last.replace(e.offset.y) != e.offset.y {
                            follow.set(
                                e.offset.y + e.size.height + px(24.0) >= e.content_size.height,
                            );
                        }
                    })
                    .child(
                        view()
                            .px(px(4.0))
                            .py(px(8.0))
                            .gap(px(12.0))
                            .selectable(true)
                            .on_layout(layout)
                            .child(when(
                                move || lines.with(Vec::is_empty),
                                move || {
                                    label(move || {
                                        if !needle.with(String::is_empty) {
                                            "没有匹配的记录"
                                        } else {
                                            match page.get() {
                                                Page::Talk => "还没有对话",
                                                Page::Actions => "还没有动作",
                                                Page::Logs => "还没有日志",
                                            }
                                        }
                                    })
                                    .text_color(MUTED)
                                    .text_center()
                                    .py(move || px(if reviewing() { 6. } else { 40. }))
                                },
                            ))
                            .child(each(
                                lines,
                                |line| line.index,
                                move |line, _| {
                                    dynamic(move || {
                                        let page = page.get();
                                        let mine = line.with(|l| l.mine);
                                        let b = bubble(move || line.get(), page);
                                        Some(match page {
                                            Page::Talk if mine => b.self_end().ml(px(48.0)),
                                            Page::Talk => b.self_start().mr(px(24.0)),
                                            _ => b,
                                        })
                                    })
                                },
                            )),
                    )
            },
        ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use kotodama_app_core::{ActionEntry, Line, Speaker};
    use kotodama_proto::{Action, ActionStatus};
    use nsh_core::element::Root;
    use nsh_core::{
        ApproxTextEngine, Core, EventKind, EventPayload, MountBatch, MountItem, NodeId,
        PayloadValue, ROOT_ID,
    };

    #[component]
    fn Review() -> impl IntoElement {
        let ui = Ui::fixture();
        ui.draft(Editor::Main).set("不发送".into());
        ui.draft(Editor::Quick).set("也不发送".into());
        let mut state = State::default();
        for (speaker, text, is_final) in [
            (Speaker::User, "帮我查看相册", true),
            (Speaker::Model, "第 8 页 · Photo", true),
            (Speaker::Model, "第 9 页", false),
        ] {
            state.conversation.push_back(Line {
                speaker,
                text: text.into(),
                is_final,
            });
        }
        state.logs.push_back("仅在日志".into());
        state.turn_actions = 1;
        state.actions.push_back(ActionEntry {
            action_id: "step".into(),
            action: Action::Key {
                combo: "cmd+space".into(),
                repeat: 1,
            },
            mode: Mode::Live,
            status: Some(ActionStatus::Stale),
            error: Some("仅在动作".into()),
        });
        state.conversation.back_mut().unwrap().text = "第 9 页\n".repeat(24);
        ui.state.set(state.into());
        view().flex_1().child(main(ui)).child(label(move || {
            format!(
                "{}/{}:{}",
                ui.draft(Editor::Main).get(),
                ui.draft(Editor::Quick).get(),
                ui.controls.get().running
            )
        }))
    }

    fn mounted() -> (Core<ApproxTextEngine>, MountBatch) {
        let mut core = Core::new(ApproxTextEngine, size(px(420.), px(560.)));
        core.mount_root(&Root::of::<Review>());
        let initial = core.commit().unwrap();
        assert!(has(&initial, "不发送/也不发送:false"));
        (core, initial)
    }

    fn ids<'a>(batch: &'a MountBatch, label: &'a str) -> impl Iterator<Item = NodeId> + 'a {
        batch.items.iter().filter_map(move |item| match item {
            MountItem::ViewProps { id, props }
                if props.accessibility.label.as_deref() == Some(label) =>
            {
                Some(*id)
            }
            _ => None,
        })
    }

    fn id(batch: &MountBatch, label: &str) -> NodeId {
        ids(batch, label)
            .next()
            .unwrap_or_else(|| panic!("missing {label}"))
    }

    fn has(batch: &MountBatch, line: &str) -> bool {
        batch
            .items
            .iter()
            .any(|item| matches!(item, MountItem::Text {text,..} if text.text == line))
    }

    fn change(
        core: &mut Core<ApproxTextEngine>,
        key: NodeId,
        count: u32,
        value: &str,
    ) -> MountBatch {
        core.input_changed(key, value, count);
        assert!(core.component_event(
            key,
            EventKind::ChangeText,
            &EventPayload::Text {
                text: value.into(),
                count
            }
        ));
        core.commit().unwrap()
    }

    #[test]
    fn find_tolerates_spacing_and_case_and_does_not_submit_a_correction() {
        let (mut core, initial) = mounted();
        let draft = id(&initial, "消息");
        let key = initial
            .items
            .iter()
            .find_map(|item| match item {
                MountItem::Keymap(keys) => keys.bindings().iter().find(|key| {
                    key.in_text && matches!(key.keystroke.to_string().as_str(), "cmd+f" | "ctrl+f")
                }),
                _ => None,
            })
            .unwrap();
        assert!(core.component_event(
            ROOT_ID,
            EventKind::KeyCommand,
            &EventPayload::Value(PayloadValue::Number(key.id.into()))
        ));
        let prompt = core.commit().unwrap();
        let input = id(&prompt, "查找当前记录");
        assert!(has(&prompt, "4 条"));
        assert!(has(&change(&mut core, input, 1, "第8页 · PHOTO"), "1 条"));
        let none = change(&mut core, input, 2, "仅在日志");
        assert!(has(&none, "0 条") && has(&none, "没有匹配的记录"));
        assert!(core.component_event(
            input,
            EventKind::SubmitEditing,
            &EventPayload::Text {
                text: "仅在日志".into(),
                count: 2,
            }
        ));
        let update = core.commit().unwrap_or_default();
        assert!(!update.items.iter().any(|item| matches!(item,
            MountItem::InputValue {id,..} if *id == draft)));
        assert!(has(&prompt, "关闭查找"));
        assert!(core.component_event(id(&initial, "查找"), EventKind::Press, &EventPayload::None));
        let closed = core.commit().unwrap();
        assert!(core.measure(input).is_none() && core.measure(draft).is_some());
        assert!(has(&closed, "第 8 页 · Photo"));
    }

    #[test]
    fn conversation_mounts_the_step_receipt_without_the_raw_record() {
        let (_, initial) = mounted();
        assert!(has(&initial, "本轮操作"));
        assert!(has(&initial, "1.  ⌘ 空格 · 已跳过"));
        assert!(!initial.items.iter().any(
            |item| matches!(item, MountItem::Text {text,..} if text.text.contains("仅在动作"))
        ));
    }

    #[test]
    fn only_complete_model_rows_can_request_a_copy() {
        let (mut core, initial) = mounted();
        assert_eq!(ids(&initial, "复制这条回复").count(), 1);
        let copy = id(&initial, "复制这条回复");
        assert!(core.component_event(copy, EventKind::Press, &EventPayload::None));
        let mut writes = Vec::new();
        for _ in 0..3 {
            core.run_component_tasks();
            for event in core.commit().unwrap_or_default().items {
                if let MountItem::Command {
                    command: nsh_core::Command::SetClipboard(text),
                    ..
                } = event
                {
                    writes.push(text);
                }
            }
        }
        assert_eq!(writes, ["第 8 页 · Photo"]);
    }

    #[test]
    fn scrolling_back_can_be_reversed_without_remounting_the_draft() {
        let (mut core, initial) = mounted();
        let area = id(&initial, "记录列表");
        let draft = id(&initial, "消息");
        assert!(core.component_event(
            area,
            EventKind::Scroll,
            &EventPayload::Map(vec![
                ("offset", PayloadValue::Point(point(px(0.), px(100.)))),
                ("size", PayloadValue::Size(size(px(400.), px(220.)))),
                ("contentSize", PayloadValue::Size(size(px(400.), px(800.)))),
            ])
        ));
        let up = core.commit().unwrap();
        assert!(core.component_event(
            id(&up, "回到最新记录"),
            EventKind::Press,
            &EventPayload::None
        ));
        let down = core.commit().unwrap();
        assert!(core.measure(draft).is_some());
        assert!(
            down.items
                .iter()
                .any(|item| matches!(item, MountItem::Command {
            id, command: nsh_core::Command::ScrollTo {y,..}
        } if *id == area && y.0 > 100.))
        );
    }
}
