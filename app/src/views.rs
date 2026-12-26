use kotodama_app_core::{Command, Mode};
use nsh_base::{ButtonElement, button, input, switch};
use nsh_core::prelude::*;

use crate::session::{Editor, Start, Ui};
use crate::words::{self, Page, UNSAFE};

const BACK: AdaptiveColor = AdaptiveColor::rgb(0xf6f6f7, 0x232325);
const PAPER: AdaptiveColor = AdaptiveColor::rgb(0xffffff, 0x19191b);
const INK: AdaptiveColor = AdaptiveColor::rgb(0x202124, 0xf0f0f3);
const MUTED: AdaptiveColor = AdaptiveColor::rgb(0x60636c, 0xb1b3bc);
const RULE: AdaptiveColor = AdaptiveColor::rgb(0xdcdde1, 0x434348);
const BLUE: AdaptiveColor = AdaptiveColor::rgb(0x1763c7, 0x79b4ff);
const WARN: AdaptiveColor = AdaptiveColor::rgb(0xa13418, 0xffab8b);

fn label(content: impl IntoReactive<SharedString>) -> Text {
    text(content).text_color(INK).text_size(px(13.0))
}

fn row() -> View {
    view().flex_row().items_center().gap_2()
}

fn control(title: impl IntoReactive<SharedString>, press: impl Fn() + 'static) -> ButtonElement {
    button()
        .on_press(press)
        .items_center()
        .justify_center()
        .min_h(px(28.0))
        .px(px(10.0))
        .rounded_md()
        .bg(PAPER)
        .border_1()
        .border_color(RULE)
        .hover(|s| s.border_color(BLUE))
        .active(|s| s.opacity(0.7))
        .focus_visible(|s| s.outline(px(2.0)).outline_color(BLUE))
        .disabled_style(|s| s.opacity(0.48))
        .child(label(title).text_center())
}

fn status(ui: Ui) -> impl IntoElement {
    view()
        .gap_1()
        .child(
            row()
                .child(view().w_2().h_2().rounded_full().bg(move || {
                    if ui.controls.get().connected {
                        BLUE
                    } else {
                        MUTED
                    }
                }))
                .child(
                    label(move || {
                        if ui.ending.get() {
                            "结束中"
                        } else {
                            ui.controls.get().status
                        }
                    })
                    .font_weight(FontWeight::SEMIBOLD),
                )
                .child(label(move || ui.mode_label()).text_color(move || {
                    if ui.controls.get().running && ui.mode() == Mode::Live {
                        WARN
                    } else {
                        MUTED
                    }
                })),
        )
        .child(when(
            move || ui.safety.get().allow_all,
            || label(UNSAFE).text_color(WARN),
        ))
}

fn start_prompt(ui: Ui, editor: Editor) -> impl IntoElement {
    dynamic(move || {
        let request = ui.confirm.get()?;
        let here = match request {
            Start::Session => Editor::Main,
            Start::Send(from) => from,
        };
        if here != editor {
            return None;
        }
        let safety = ui.safety.get();
        Some(
            view()
                .gap_2()
                .child(
                    safety
                        .remote
                        .map(|host| label(format!("画面和声音会发送到 {host}")).text_color(WARN)),
                )
                .child(
                    safety
                        .screen
                        .then(|| label("开始后会录制屏幕。").text_color(WARN)),
                )
                .child(safety.live.then(|| {
                    label("配置要求真实操作。模型能通过鼠标、键盘和终端控制电脑。").text_color(WARN)
                }))
                .child(
                    row()
                        .child(control("取消", move || ui.confirm.set(None)))
                        .child(control(
                            if safety.live {
                                "确认真实操作"
                            } else {
                                "同意并开始"
                            },
                            move || ui.start(request, true),
                        )),
                ),
        )
    })
}

fn composer(ui: Ui, editor: Editor) -> impl IntoElement {
    let quick = editor == Editor::Quick;
    let draft = ui.draft(editor);
    let composing = signal(false);
    let submit = move || ui.submit(editor, composing.get());
    view()
        .gap_2()
        .child(start_prompt(ui, editor))
        .child(
            input()
                .label(if quick { "快捷输入" } else { "消息" })
                .placeholder("说点什么…")
                .placeholder_color(|| color(MUTED))
                .multiline(true)
                .auto_capitalize(AutoCapitalize::None)
                .auto_correct(false)
                .auto_focus(true)
                .value(draft)
                .on_change(move |v: &str| {
                    draft.set(v.to_owned());
                    if ui.confirm.get() == Some(Start::Send(editor)) {
                        ui.confirm.set(None);
                    }
                })
                .on_composition_change(move |e: &Composition| composing.set(e.composing))
                // Native submit leaves Shift+Return and composition to the editor.
                .submit_behavior(SubmitBehavior::Submit)
                .on_submit(move |_: &str| submit())
                .h(px(if quick { 58.0 } else { 70.0 }))
                .px_3()
                .py_2()
                .rounded_lg()
                .border_1()
                .border_color(RULE)
                .focus(|s| s.border_color(BLUE))
                .bg(PAPER)
                .text_size(px(14.0))
                .text_color(INK),
        )
        .child(
            row()
                .child(
                    label(if quick {
                        "Esc 收起 · Shift + 回车换行"
                    } else {
                        "回车发送 · Shift + 回车换行"
                    })
                    .text_size(px(12.0))
                    .text_color(MUTED)
                    .flex_1(),
                )
                .child(
                    control(move || ui.controls.get().send, submit)
                        .bg(BLUE.opacity(0.12))
                        .border_color(BLUE.opacity(0.36))
                        .disabled(move || !ui.can_send(editor, composing.get())),
                ),
        )
}

fn error(ui: Ui) -> Option<String> {
    let state = ui.state.get();
    match (state.error.as_deref(), ui.error.get()) {
        (Some(message), Some(note)) => Some(format!("{}。{note}", words::error(message))),
        (Some(message), None) => Some(words::error(message).to_owned()),
        (None, note) => note,
    }
}

pub fn quick(ui: Ui) -> impl IntoElement {
    view()
        .bg(BACK)
        .p_3()
        .gap_2()
        .child(status(ui))
        .child(dynamic(move || {
            error(ui).map(|e| label(e).text_color(WARN).number_of_lines(2))
        }))
        .child(composer(ui, Editor::Quick))
}

fn toolbar(ui: Ui) -> impl IntoElement {
    row()
        .child(
            control(move || ui.controls.get().session, move || ui.toggle())
                .disabled(move || ui.ending.get() || ui.confirm.get().is_some()),
        )
        .child(
            control("停手", move || ui.stop())
                .disabled(move || !ui.controls.get().connected || ui.ending.get()),
        )
        .child(control("输入文字…", move || crate::quick(ui)))
        .child(view().flex_1())
        .child(
            switch()
                .checked(move || ui.state.get().mic_on)
                .disabled(move || !ui.state.get().mic_available || ui.ending.get())
                .on_change(move |_: &bool| ui.mic())
                .track_class("w-8 h-5 p-0.5 rounded-full bg-neutral-400 checked:bg-blue-600")
                .thumb_class("w-4 h-4 rounded-full bg-white checked:translate-x-3")
                .flex_row()
                .gap_1()
                .items_center()
                .rounded_md()
                .disabled_style(|s| s.opacity(0.48))
                .focus_visible(|s| s.outline(px(2.0)).outline_color(BLUE))
                .child(label("麦克风")),
        )
}

fn history(ui: Ui, page: Signal<Page>) -> impl IntoElement {
    let mut tabs = row().gap_1();
    for (tab, name) in [
        (Page::Talk, "对话"),
        (Page::Actions, "动作记录"),
        (Page::Logs, "日志"),
    ] {
        let selected = move || page.get() == tab;
        tabs = tabs.child(
            control(name, move || page.set(tab))
                .selected(selected)
                .bg(move || if selected() { PAPER } else { BACK })
                .border_color(move || if selected() { RULE } else { BACK }),
        );
    }
    let lines = computed(move || page.get().rows(&ui.state.get(), ui.error.get()));
    let area = element_ref();
    let follow = stored(true);
    let last = stored(px(0.0));
    let layout = move |_: &Bounds<Points>| {
        if follow.get() {
            area.scroll_to_end(false);
        }
    };
    effect(move || {
        page.get();
        follow.replace(true);
        area.scroll_to_end(false);
    });
    view().flex_1().min_h_0().gap_2().child(tabs).child(
        scroll()
            .element_ref(&area)
            .flex_1()
            .focusable(true)
            .bg(PAPER)
            .border_1()
            .border_color(RULE)
            .rounded_lg()
            .on_layout(layout)
            .on_scroll(move |e: &ScrollEvent| {
                if last.replace(e.offset.y) != e.offset.y {
                    follow.replace(e.offset.y + e.size.height + px(24.0) >= e.content_size.height);
                }
            })
            .child(
                view()
                    .p_3()
                    .gap_3()
                    .selectable(true)
                    .on_layout(layout)
                    .child(when(
                        move || lines.with(Vec::is_empty),
                        move || {
                            label(move || match page.get() {
                                Page::Talk => "输入文字，或打开麦克风说话。",
                                Page::Actions => "还没有动作",
                                Page::Logs => "还没有日志",
                            })
                            .text_color(MUTED)
                        },
                    ))
                    .child(each(
                        lines,
                        |line| line.index,
                        move |line, _| {
                            view()
                                .gap_1()
                                .child(when(
                                    move || line.with(|line| !line.caption.is_empty()),
                                    move || {
                                        label(move || line.get().caption)
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(BLUE)
                                            .text_size(px(12.0))
                                    },
                                ))
                                .child(label(move || line.get().text).line_height(px(20.0)))
                        },
                    )),
            ),
    )
}

fn permissions(ui: Ui) -> impl IntoElement {
    let denied = computed(move || ui.state.get().permissions.clone());
    dynamic(move || {
        let p = denied.get();
        [
            (p.screen, "屏幕录制", "ScreenCapture"),
            (p.accessibility, "辅助功能", "Accessibility"),
            (p.microphone, "麦克风", "Microphone"),
        ]
        .into_iter()
        .filter(|(granted, _, _)| *granted == Some(false))
        .map(|(_, name, pane)| {
            row()
                .child(label(format!("未允许{name}")).flex_1())
                .child(
                    control("打开系统设置", move || {
                        let url = format!(
                            "x-apple.systempreferences:com.apple.preference.security?Privacy_{pane}"
                        );
                        spawn(async move {
                            if !open_url(url).await {
                                ui.error.set(Some(format!(
                                    "请在系统设置的「隐私与安全性」中允许{name}"
                                )));
                            }
                        });
                    })
                    .accessibility_label(format!("打开{name}设置")),
                )
                .into_element()
        })
        .collect::<Vec<_>>()
    })
}

fn questions(ui: Ui) -> impl IntoElement {
    // Keep the buttons and the command's scroll position while the model speaks.
    let pending = computed(move || {
        let s = ui.state.get();
        (s.confirmations.clone(), s.tools.clone())
    });
    dynamic(move || {
        let (questions, tools) = pending.get();
        let mut cards = Vec::new();
        for q in &questions {
            let id = q.action_id.clone();
            let answer = move |approved| {
                let id = id.clone();
                move || {
                    ui.session.get().send(Command::Confirm {
                        action_id: id.clone(),
                        approved,
                    })
                }
            };
            cards.push(
                view()
                    .key(q.action_id.clone())
                    .gap_2()
                    .p_3()
                    .rounded_lg()
                    .bg(PAPER)
                    .child(label(q.question.clone()).font_weight(FontWeight::SEMIBOLD))
                    .child(label(words::action(&q.action)).text_color(MUTED))
                    .child(
                        row()
                            .flex_wrap()
                            .child(control(q.no.clone(), answer(false)).max_w_full())
                            .child(control(q.yes.clone(), answer(true)).max_w_full()),
                    )
                    .into_element(),
            );
        }
        for tool in &tools {
            let number = tool.number;
            cards.push(
                view()
                    .key(format!("tool-{number}"))
                    .gap_2()
                    .p_3()
                    .rounded_lg()
                    .bg(PAPER)
                    .child(
                        label(format!(
                            "允许工作区使用 {}？ · 限时 {} 秒",
                            tool.name, tool.timeout_s
                        ))
                        .font_weight(FontWeight::SEMIBOLD),
                    )
                    .child(
                        scroll()
                            .label("目录、命令和完整参数")
                            .max_h(px(116.0))
                            .bg(BACK)
                            .rounded_md()
                            .focusable(true)
                            .child(label(words::details(tool)).selectable(true).p_2()),
                    )
                    .child(
                        row()
                            .child(control("拒绝", move || {
                                ui.session.get().tool_reply(number, false)
                            }))
                            .child(control("允许", move || {
                                ui.session.get().tool_reply(number, true)
                            })),
                    )
                    .into_element(),
            );
        }
        cards
    })
}

pub fn main(ui: Ui) -> impl IntoElement {
    let page = signal(Page::Talk);
    view()
        .flex_1()
        .bg(BACK)
        .p_4()
        .gap_3()
        .child(
            row()
                .justify_between()
                .child(status(ui))
                .child(control("退出", move || ui.quit())),
        )
        .child(toolbar(ui))
        .child(when(
            move || ui.shortcut_failed.get(),
            || label("快捷键不可用，请点「输入文字…」").text_color(MUTED),
        ))
        .child(dynamic(move || {
            error(ui).map(|message| {
                row()
                    .child(label(message).text_color(WARN).number_of_lines(2).flex_1())
                    .child(control("查看日志", move || page.set(Page::Logs)))
            })
        }))
        .child(history(ui, page))
        .child(when(
            move || {
                let s = ui.state.get();
                let p = &s.permissions;
                !s.tools.is_empty()
                    || !s.confirmations.is_empty()
                    || [p.screen, p.accessibility, p.microphone].contains(&Some(false))
            },
            move || {
                scroll()
                    .max_h(px(220.0))
                    .focusable(true)
                    .child(view().gap_2().child(questions(ui)).child(permissions(ui)))
            },
        ))
        .child(composer(ui, Editor::Main))
}
