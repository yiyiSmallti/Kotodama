use kotodama_app_core::{Command, Mode};
use nsh_base::{ButtonElement, button, input};
use nsh_core::element::ImageSrc;
use nsh_core::prelude::*;

use crate::session::{Editor, Start, Ui};
use crate::settings;
use crate::words::{self, Page, UNSAFE};

// Paper and graphite, with the two lights of the island: warm for the model, cool for the user.
pub(crate) const BACK: AdaptiveColor = AdaptiveColor::rgb(0xfaf9f7, 0x18181b);
pub(crate) const PAPER: AdaptiveColor = AdaptiveColor::rgb(0xffffff, 0x222226);
pub(crate) const FILL: AdaptiveColor = AdaptiveColor::rgb(0xefede9, 0x2d2d32);
pub(crate) const INK: AdaptiveColor = AdaptiveColor::rgb(0x1d1c1a, 0xf4f2ee);
pub(crate) const MUTED: AdaptiveColor = AdaptiveColor::rgb(0x6f6b64, 0xa4a19b);
pub(crate) const RULE: AdaptiveColor = AdaptiveColor::rgb(0xe6e3dd, 0x36363c);
pub(crate) const WARM: AdaptiveColor = AdaptiveColor::rgb(0xd9782d, 0xf0a868);
pub(crate) const COOL: AdaptiveColor = AdaptiveColor::rgb(0xdfe9f7, 0x2b3a50);
pub(crate) const WARN: AdaptiveColor = AdaptiveColor::rgb(0xb0401d, 0xff9f7d);

pub(crate) const BAR: f32 = 52.0;

// The input box belongs to the island, which is black in light and dark alike.
const WHITE: AdaptiveColor = AdaptiveColor::rgb(0xffffff, 0xffffff);
const WARM_LIGHT: AdaptiveColor = AdaptiveColor::rgb(0xf0a868, 0xf0a868);
const BLACK: AdaptiveColor = AdaptiveColor::rgb(0x0b0c0f, 0x0b0c0f);

#[derive(Clone)]
struct Night;

/// The colour as it is where this is drawn: always the dark one in the input box.
fn tone(c: AdaptiveColor) -> AdaptiveColor {
    match use_context::<Night>() {
        Some(_) => AdaptiveColor {
            light: c.dark,
            dark: c.dark,
        },
        None => c,
    }
}

pub(crate) mod icon {
    pub const GEAR: &str = r#"<path d="M3 5h8M15 5h2M3 15h2M9 15h8"/><circle cx="13" cy="5" r="2"/><circle cx="7" cy="15" r="2"/>"#;
    pub const MIC: &str = r#"<rect x="7.5" y="2.5" width="5" height="9" rx="2.5"/><path d="M4.5 9.5a5.5 5.5 0 0 0 11 0M10 15v2.5"/>"#;
    pub const MUTE: &str = r#"<path d="M7.5 7.5V9a2.5 2.5 0 0 0 4 2M12.500 8.500V5a2.500 2.500 0 0 0-4.800-.9M4.500 9.500a5.500 5.500 0 0 0 9 4.200M15.300 11a5.500 5.500 0 0 0 .2-1.500M10 15v2.500M3.500 3l13 14"/>"#;
    pub const SEND: &str = r#"<path d="M10 16V4.500M5 9l5-5 5 5"/>"#;
    pub const HAND: &str =
        r#"<rect x="5.500" y="5.500" width="9" height="9" rx="1.500" fill="currentColor"/>"#;
    pub const SPARK: &str = r#"<path d="M10 2.500c.6 4.700 2.800 6.900 7.500 7.500-4.700.6-6.900 2.800-7.500 7.500-.6-4.700-2.800-6.900-7.500-7.500 4.700-.6 6.900-2.800 7.500-7.500z"/>"#;
    pub const SCREEN: &str = r#"<rect x="2.500" y="3.500" width="15" height="10" rx="2"/><path d="M7 17h6M10 13.500V17"/>"#;
    pub const POINTER: &str = r#"<path d="M4 3.500l12 5-5.200 1.900L8.900 15.800z"/>"#;
    pub const LOCK: &str = r#"<rect x="4" y="9" width="12" height="8" rx="2"/><path d="M6.800 9V6.500a3.200 3.200 0 0 1 6.400 0V9"/>"#;
    pub const FILE: &str = r#"<path d="M5.500 2.500h6l3.500 3.500v11.500H5.500zM11.500 2.500V6H15M8 10.500h4.500M8 13.500h4.500"/>"#;
}

/// A line drawing of 20 by 20 in the colour of the text.
pub(crate) fn glyph(path: &str, color: impl IntoReactive<AdaptiveColor>) -> Svg {
    svg(ImageSrc::svg_markup(&format!(
        r#"<svg xmlns="http://www.w3.org/2000/svg" width="18" height="18" viewBox="0 0 20 20" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linecap="round" stroke-linejoin="round">{path}</svg>"#
    )))
    .text_color(color)
}

pub(crate) fn label(content: impl IntoReactive<SharedString>) -> Text {
    text(content).text_color(tone(INK)).text_size(px(13.0))
}

pub(crate) fn row() -> View {
    view().flex_row().items_center().gap_2()
}

pub(crate) fn press(act: impl Fn() + 'static) -> ButtonElement {
    let warm = tone(WARM);
    button()
        .on_press(act)
        .flex_row()
        .items_center()
        .justify_center()
        .active(|s| s.opacity(0.7))
        .focus_visible(move |s| s.outline(px(2.0)).outline_color(warm))
        .disabled_style(|s| s.opacity(0.4))
}

pub(crate) fn control(
    title: impl IntoReactive<SharedString>,
    act: impl Fn() + 'static,
) -> ButtonElement {
    let rule = tone(RULE);
    press(act)
        .min_h(px(30.0))
        .px(px(13.0))
        .rounded(px(9.0))
        .bg(tone(FILL))
        .hover(move |s| s.bg(rule))
        .child(label(title).font_weight(FontWeight::MEDIUM).text_center())
}

/// The one thing to do next.
pub(crate) fn primary(
    title: impl IntoReactive<SharedString>,
    act: impl Fn() + 'static,
) -> ButtonElement {
    press(act)
        .min_h(px(30.0))
        .px(px(14.0))
        .rounded(px(9.0))
        .bg(tone(INK))
        .hover(|s| s.opacity(0.88))
        .child(
            label(title)
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(tone(BACK))
                .text_center(),
        )
}

pub(crate) fn icon_button(
    name: &'static str,
    path: &str,
    color: AdaptiveColor,
    act: impl Fn() + 'static,
) -> ButtonElement {
    let fill = tone(FILL);
    press(act)
        .accessibility_label(name)
        .w(px(32.0))
        .h(px(32.0))
        .rounded_full()
        .hover(move |s| s.bg(fill))
        .child(glyph(path, color))
}

/// Several choices in one trough.
pub(crate) fn trough() -> View {
    row().gap(px(2.0)).p(px(3.0)).rounded(px(10.0)).bg(FILL)
}

pub(crate) fn choice(
    title: &'static str,
    selected: impl Fn() -> bool + Copy + 'static,
    act: impl Fn() + 'static,
) -> ButtonElement {
    press(act)
        .selected(selected)
        .min_h(px(26.0))
        .px(px(12.0))
        .rounded(px(7.0))
        .bg(move || {
            if selected() {
                PAPER
            } else {
                PAPER.opacity(0.0)
            }
        })
        .child(
            label(title)
                .font_weight(FontWeight::MEDIUM)
                .text_color(move || if selected() { INK } else { MUTED })
                .text_center(),
        )
}

/// What the window says of itself, set apart from the talk.
pub(crate) fn notice() -> View {
    view()
        .gap(px(10.0))
        .p(px(14.0))
        .rounded(px(14.0))
        .bg(tone(PAPER))
        .border_1()
        .border_color(tone(RULE))
}

fn live(ui: Ui) -> bool {
    ui.controls.get().running && ui.mode() == Mode::Live
}

fn orb(size: f32) -> View {
    view()
        .w(px(size))
        .h(px(size))
        .rounded_full()
        .bg_linear_to_b()
        .gradient_from(rgb(0xffe3c4))
        .gradient_to(rgb(0xf0924a))
}

fn status(ui: Ui) -> View {
    row()
        .child(view().w(px(9.0)).h(px(9.0)).rounded_full().bg(move || {
            if ui.controls.get().connected {
                WARM
            } else {
                MUTED.opacity(0.45)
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
        .child(
            view()
                .px(px(8.0))
                .py(px(2.0))
                .rounded_full()
                .bg(move || if live(ui) { WARN.opacity(0.14) } else { FILL })
                .child(
                    label(move || {
                        if live(ui) {
                            "真实操作"
                        } else if ui.safety.get().live && !ui.controls.get().running {
                            "真实操作需确认"
                        } else {
                            "演练"
                        }
                    })
                    .text_size(px(11.0))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(move || if live(ui) { WARN } else { MUTED }),
                ),
        )
}

fn unsafe_note(ui: Ui) -> impl IntoElement {
    when(
        move || ui.unsafe_all(),
        || label(UNSAFE).text_color(tone(WARN)).text_size(px(12.0)),
    )
}

fn start_prompt(ui: Ui, editor: Editor) -> impl IntoElement {
    dynamic(move || {
        let request = ui.confirm.get()?;
        if request.editor() != editor {
            return None;
        }
        let safety = ui.safety.get();
        Some(
            notice()
                .child(label("开始之前").font_weight(FontWeight::SEMIBOLD))
                .child(
                    safety.remote.map(|host| {
                        label(format!("画面和声音会发送到 {host}")).text_color(tone(WARN))
                    }),
                )
                .child(
                    safety
                        .screen
                        .then(|| label("开始后会录制屏幕。").text_color(tone(WARN))),
                )
                .child(safety.live.then(|| {
                    label("配置要求真实操作。模型能通过鼠标、键盘和终端控制电脑。")
                        .text_color(tone(WARN))
                }))
                .child(
                    row()
                        .justify_end()
                        .child(control("取消", move || ui.confirm.set(None)))
                        .child(primary(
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

fn field(ui: Ui, editor: Editor, composing: Signal<bool>) -> nsh_base::Input {
    let draft = ui.draft(editor);
    let muted = tone(MUTED);
    input()
        .label("消息")
        .placeholder(move || {
            if ui.controls.get().running || editor == Editor::Main {
                "说点什么…"
            } else {
                "说点什么，回车开始会话"
            }
        })
        .placeholder_color(move || color(muted))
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
        .on_submit(move |_: &str| ui.submit(editor, composing.get()))
        .text_size(px(14.0))
        .text_color(tone(INK))
}

fn composer(ui: Ui) -> impl IntoElement {
    let editor = Editor::Main;
    let composing = signal(false);
    let submit = move || ui.submit(editor, composing.get());
    view().gap(px(10.0)).child(start_prompt(ui, editor)).child(
        view()
            .rounded(px(18.0))
            .bg(PAPER)
            .border_1()
            .border_color(RULE)
            .shadow_sm()
            .p(px(8.0))
            .child(
                field(ui, editor, composing)
                    .h(px(50.0))
                    .px(px(8.0))
                    .py(px(5.0)),
            )
            .child(
                row()
                    .gap_1()
                    .child(mic(ui))
                    .child(
                        label("Shift + 回车换行")
                            .text_size(px(11.0))
                            .text_color(MUTED)
                            .number_of_lines(1)
                            .flex_1(),
                    )
                    .child(when(
                        move || ui.controls.get().connected,
                        move || {
                            press(move || ui.stop())
                                .disabled(move || ui.ending.get())
                                .gap_1()
                                .h(px(32.0))
                                .px(px(11.0))
                                .rounded_full()
                                .hover(|s| s.bg(FILL))
                                .child(glyph(icon::HAND, WARN))
                                .child(
                                    label("停手")
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(WARN),
                                )
                        },
                    ))
                    .child(
                        press(submit)
                            .accessibility_label(move || SharedString::from(ui.controls.get().send))
                            .disabled(move || !ui.can_send(editor, composing.get()))
                            .gap_1()
                            .h(px(32.0))
                            .min_w(px(32.0))
                            .px(px(7.0))
                            .rounded_full()
                            .bg(INK)
                            .hover(|s| s.opacity(0.88))
                            .child(when(
                                move || !ui.controls.get().running,
                                move || {
                                    label(move || ui.controls.get().send)
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(BACK)
                                        .pl(px(6.0))
                                },
                            ))
                            .child(glyph(icon::SEND, BACK)),
                    ),
            ),
    )
}

fn mic(ui: Ui) -> impl IntoElement {
    dynamic(move || {
        let s = ui.state.get();
        let (name, path, color) = if s.mic_on {
            ("关闭麦克风", icon::MIC, tone(WARM))
        } else {
            ("打开麦克风", icon::MUTE, tone(MUTED))
        };
        icon_button(name, path, color, move || ui.mic())
            .selected(s.mic_on)
            .disabled(!s.mic_available || ui.ending.get())
            .bg(if s.mic_on {
                tone(WARM).opacity(0.16)
            } else {
                tone(PAPER)
            })
    })
}

pub fn error(ui: Ui) -> Option<String> {
    let state = ui.state.get();
    match (state.error.as_deref(), ui.error.get()) {
        (Some(message), Some(note)) => Some(format!("{}。{note}", words::error(message))),
        (Some(message), None) => Some(words::error(message).to_owned()),
        (None, note) => note,
    }
}

/// The small box below the island. What needs an answer hangs under the line to type in.
pub fn quick(ui: Ui) -> impl IntoElement {
    provide_context(Night);
    let editor = Editor::Quick;
    let composing = signal(false);
    let line = row()
        .items_end()
        .gap(px(6.0))
        .p(px(8.0))
        .child(
            view()
                .h(px(32.0))
                .pl(px(8.0))
                .pr(px(4.0))
                .justify_center()
                .accessible(true)
                .label(move || SharedString::from(ui.controls.get().status))
                .child(view().w(px(8.0)).h(px(8.0)).rounded_full().bg(move || {
                    match ui.controls.get() {
                        c if c.connected => WARM_LIGHT,
                        c if c.running => WARM_LIGHT.opacity(0.5),
                        _ => WHITE.opacity(0.3),
                    }
                })),
        )
        .child(
            field(ui, editor, composing)
                .flex_1()
                .min_h(px(32.0))
                .max_h(px(110.0))
                .py(px(7.0)),
        )
        .child(dynamic(move || {
            let c = ui.controls.get();
            let note = if ui.ending.get() {
                "结束中"
            } else if c.running && !c.connected {
                c.status
            } else if live(ui) {
                "真实操作"
            } else {
                return None;
            };
            Some(
                label(note)
                    .text_size(px(11.0))
                    .line_height(px(32.0))
                    .text_color(tone(if live(ui) { WARN } else { MUTED })),
            )
        }))
        .child(when(
            move || ui.controls.get().connected,
            move || {
                icon_button("停手", icon::HAND, tone(WARN), move || ui.stop())
                    .disabled(move || ui.ending.get())
            },
        ))
        .child(when(move || ui.state.get().mic_available, move || mic(ui)))
        .child(
            press(move || ui.submit(editor, composing.get()))
                .accessibility_label(move || SharedString::from(ui.controls.get().send))
                .disabled(move || !ui.can_send(editor, composing.get()))
                .w(px(32.0))
                .h(px(32.0))
                .rounded_full()
                .bg(tone(INK))
                .hover(|s| s.opacity(0.88))
                .child(glyph(icon::SEND, BLACK)),
        );
    view()
        .rounded(px(24.0))
        .bg(BLACK)
        .border_1()
        .border_color(WHITE.opacity(0.14))
        .overflow_hidden()
        .child(line)
        .child(when(
            move || {
                let s = ui.state.get();
                ui.unsafe_all()
                    || error(ui).is_some()
                    || !s.tools.is_empty()
                    || !s.confirmations.is_empty()
                    || ui.confirm.get().is_some_and(|c| c.editor() == editor)
            },
            move || {
                scroll().max_h(px(360.0)).child(
                    view()
                        .px(px(10.0))
                        .pb(px(10.0))
                        .gap(px(8.0))
                        .child(unsafe_note(ui))
                        .child(dynamic(move || {
                            error(ui).map(|e| {
                                row()
                                    .pl(px(8.0))
                                    .child(label(e).text_color(tone(WARN)).flex_1())
                                    .child(if ui.blocked.get() {
                                        control("查看权限", move || {
                                            settings::show(ui, settings::Page::Permissions)
                                        })
                                    } else {
                                        control("查看记录", move || crate::show_main(ui))
                                    })
                            })
                        }))
                        .child(start_prompt(ui, editor))
                        .child(questions(ui)),
                )
            },
        ))
}

/// Nothing has been said yet.
fn welcome(ui: Ui) -> impl IntoElement {
    view()
        .flex_1()
        .items_center()
        .justify_center()
        .gap(px(8.0))
        .p_6()
        .child(orb(64.0).mb(px(14.0)))
        .child(
            label(move || {
                if ui.controls.get().running {
                    "说吧，我在听"
                } else {
                    "想让我做点什么？"
                }
            })
            .text_size(px(20.0))
            .font_weight(FontWeight::SEMIBOLD),
        )
        .child(
            label(move || {
                if !ui.controls.get().running && ui.safety.get().live {
                    "开始前会请你确认真实操作"
                } else {
                    ui.mode_label()
                }
            })
            .text_color(MUTED)
            .text_center(),
        )
        .child(when(
            move || !ui.controls.get().running,
            move || {
                primary("开始会话", move || ui.toggle())
                    .disabled(move || ui.ending.get() || ui.confirm.get().is_some())
                    .min_h(px(38.0))
                    .px(px(24.0))
                    .rounded_full()
                    .mt(px(14.0))
            },
        ))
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

fn history(ui: Ui, page: Signal<Page>) -> impl IntoElement {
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
    let empty = move || page.get() == Page::Talk && lines.with(Vec::is_empty);
    view()
        .flex_1()
        .min_h_0()
        .gap(px(10.0))
        .child(tabs)
        .child(when(empty, move || welcome(ui)))
        .child(when(
            move || !empty(),
            move || {
                scroll()
                    .element_ref(&area)
                    .flex_1()
                    .focusable(true)
                    .on_layout(layout)
                    .on_scroll(move |e: &ScrollEvent| {
                        if last.replace(e.offset.y) != e.offset.y {
                            follow.replace(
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
                                    label(move || match page.get() {
                                        Page::Talk => "",
                                        Page::Actions => "还没有动作",
                                        Page::Logs => "还没有日志",
                                    })
                                    .text_color(MUTED)
                                    .text_center()
                                    .py(px(40.0))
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

fn needs_permission(ui: Ui) -> bool {
    let s = ui.state.get();
    let mut safety = ui.running_safety.get();
    safety.live = s.mode == Mode::Live;
    crate::permissions::missing(&safety, &s.permissions)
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
                    .gap(px(10.0))
                    .p(px(14.0))
                    .rounded(px(14.0))
                    .bg(tone(PAPER))
                    .border_1()
                    .border_color(tone(WARM).opacity(0.5))
                    .child(label(q.question.clone()).font_weight(FontWeight::SEMIBOLD))
                    .child(label(words::action(&q.action)).text_color(tone(MUTED)))
                    .child(
                        row()
                            .flex_wrap()
                            .justify_end()
                            .child(control(q.no.clone(), answer(false)).max_w_full())
                            .child(primary(q.yes.clone(), answer(true)).max_w_full()),
                    )
                    .into_element(),
            );
        }
        for tool in &tools {
            let number = tool.number;
            cards.push(
                view()
                    .key(format!("tool-{number}"))
                    .gap(px(10.0))
                    .p(px(14.0))
                    .rounded(px(14.0))
                    .bg(tone(PAPER))
                    .border_1()
                    .border_color(tone(WARM).opacity(0.5))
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
                            .bg(tone(BACK))
                            .rounded_md()
                            .focusable(true)
                            .child(label(words::details(tool)).selectable(true).p_2()),
                    )
                    .child(
                        row()
                            .justify_end()
                            .child(control("拒绝", move || {
                                ui.session.get().send(Command::ToolReply {
                                    number,
                                    approved: false,
                                })
                            }))
                            .child(primary("允许", move || {
                                ui.session.get().send(Command::ToolReply {
                                    number,
                                    approved: true,
                                })
                            })),
                    )
                    .into_element(),
            );
        }
        cards
    })
}

/// The top edge of a window, which on macOS is its title bar, too.
fn header(ui: Ui) -> impl IntoElement {
    row()
        .h(px(BAR))
        .pl(px(if cfg!(target_os = "macos") {
            86.0
        } else {
            18.0
        }))
        .pr(px(12.0))
        .window_drag(true)
        .child(status(ui))
        .child(view().flex_1())
        .child(when(
            move || ui.controls.get().running,
            move || {
                control(move || ui.controls.get().session, move || ui.toggle())
                    .disabled(move || ui.ending.get())
            },
        ))
        .child(icon_button("设置", icon::GEAR, MUTED, move || {
            settings::show(ui, settings::Page::General)
        }))
}

pub fn main(ui: Ui) -> impl IntoElement {
    let page = signal(Page::Talk);
    view().flex_1().bg(BACK).child(header(ui)).child(
        view()
            .flex_1()
            .min_h_0()
            .px_4()
            .pb_4()
            .gap(px(10.0))
            .child(unsafe_note(ui))
            .child(when(
                move || ui.shortcut_failed.get(),
                || label("快捷键不可用，可以在设置里换一个").text_color(MUTED),
            ))
            .child(dynamic(move || {
                error(ui).map(|message| {
                    row()
                        .p(px(10.0))
                        .rounded(px(12.0))
                        .bg(WARN.opacity(0.1))
                        .child(label(message).text_color(WARN).number_of_lines(2).flex_1())
                        .child(if ui.blocked.get() {
                            control("查看权限", move || {
                                settings::show(ui, settings::Page::Permissions)
                            })
                        } else {
                            control("查看日志", move || page.set(Page::Logs))
                        })
                })
            }))
            .child(history(ui, page))
            .child(when(
                move || {
                    let s = ui.state.get();
                    !s.tools.is_empty() || !s.confirmations.is_empty() || needs_permission(ui)
                },
                move || {
                    scroll().max_h(px(220.0)).focusable(true).child(
                        view().gap_2().child(questions(ui)).child(when(
                            move || needs_permission(ui),
                            move || {
                                row()
                                    .child(label("会话缺少权限").text_color(WARN).flex_1())
                                    .child(control("查看权限", move || {
                                        settings::show(ui, settings::Page::Permissions)
                                    }))
                            },
                        )),
                    )
                },
            ))
            .child(composer(ui)),
    )
}
