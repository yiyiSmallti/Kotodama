use kotodama_app_core::{Command, Dock, Mode, State, ToolConfirmation};
use kotodama_proto::ModelSpeed;
use nsh_base::{ButtonElement, button, input};
use nsh_core::element::ImageSrc;
use nsh_core::keymap::When;
use nsh_core::prelude::*;

use crate::session::{Editor, MicKey, QuickCommand, Start, Ui, VoiceEntry, VoiceRoute};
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
    pub const SPEAKER: &str =
        r#"<path d="M2 7h3l5-4v14l-5-4H2zM13 7a4.5 4.5 0 0 1 0 6M15.5 4.5a8 8 0 0 1 0 11"/>"#;
    pub const SPEAKER_OFF: &str = r#"<path d="M2 7h3l5-4v14l-5-4H2zM13.5 8l4 4m0-4-4 4"/>"#;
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
                } else if ui.controls.get().connected {
                    ui.activity()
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

fn handoff_note(ui: Ui) -> impl IntoElement {
    let message = computed(move || {
        if !ui.controls.get().connected || ui.ending.get() {
            return None;
        }
        words::guidance(
            &ui.state.get(),
            ui.pausing(),
            ui.offers_pause(),
            ui.offers_retry(),
            ui.handoff.get(),
        )
    });
    dynamic(move || {
        message.get().map(|text| {
            label(text)
                .text_size(px(12.))
                .line_height(px(18.))
                .text_color(tone(MUTED))
                .accessibility_live_region(|| nsh_core::LiveRegion::Polite)
        })
    })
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
                .gap(px(7.))
                .child(
                    row()
                        .child(label("开始之前").font_weight(FontWeight::SEMIBOLD).flex_1())
                        .child((cfg!(target_os = "macos") && safety.screen).then(|| {
                            control("选择显示器", move || {
                                ui.confirm.set(None);
                                settings::show(ui, settings::Page::Devices)
                            })
                            .px(px(9.))
                        })),
                )
                .child(safety.remote.as_ref().map(|host| {
                    label(format!("文字和会话画面会发送到 {host}。")).text_color(tone(WARN))
                }))
                .child(
                    safety
                        .audio_notice()
                        .map(|note| label(note).text_color(tone(WARN))),
                )
                .child(safety.screen.then(|| {
                    let screen = safety.target.as_ref().map_or_else(
                        || "开始后会录制屏幕。".into(),
                        |target| format!("开始后会录制{}。", target.label),
                    );
                    label(screen).text_color(tone(WARN))
                }))
                .child(
                    (safety.speech_prefetch && (safety.mic || safety.audio_file)).then(|| {
                        label("已开启预取，说完前可能发送画面和部分转写，额外消耗 Token。")
                            .text_color(tone(WARN))
                    }),
                )
                .child(
                    safety
                        .live
                        .then(|| label(safety.control_notice()).text_color(tone(WARN))),
                )
                .child(
                    safety.early_scroll_notice().map(|note| {
                        label(format!("已开启提前滚动。{note}")).text_color(tone(WARN))
                    }),
                )
                .child(settings::start_options(ui, request))
                .child(
                    row()
                        .justify_end()
                        .flex_wrap()
                        .child(control("取消", move || ui.confirm.set(None)))
                        .child(primary(
                            if safety.mic && matches!(request, Start::Send(_)) && safety.live {
                                "确认真实操作、开麦并发送"
                            } else if safety.live && safety.mic {
                                "确认真实操作并开麦"
                            } else if safety.live {
                                "确认真实操作"
                            } else if safety.mic && matches!(request, Start::Send(_)) {
                                "同意开麦并发送"
                            } else if safety.mic {
                                "同意并开麦"
                            } else {
                                "同意并开始"
                            },
                            move || ui.start(request, true),
                        )),
                ),
        )
    })
}

pub(crate) fn can_resume(ui: Ui) -> bool {
    ui.controls.get().paused
        && !ui.ending.get()
        && ui.confirm.get().is_none()
        && ready_to_resume(&ui.state.get())
}

fn ready_to_resume(s: &State) -> bool {
    s.budget_paused() && !s.continuing && s.tools.is_empty() && s.confirmations.is_empty()
}

fn resume_action(s: &State) -> &'static str {
    words::resume_label(s, false)
}

// Keep what Return does and what the editor advertises in sync.
#[derive(Clone, Copy, PartialEq)]
enum PauseKey {
    Disabled,
    Editing,
    Unfocused(&'static str),
    Ready(&'static str),
}

impl PauseKey {
    fn for_editor(action: &'static str, focused: bool, composing: bool, draft: &str) -> Self {
        if composing || !draft.is_empty() {
            Self::Editing
        } else if !focused {
            Self::Unfocused(action)
        } else {
            Self::Ready(action)
        }
    }

    fn hint(self) -> String {
        match self {
            Self::Disabled => "回车继续已停用".to_owned(),
            Self::Editing => "草稿不会发送，回车不会继续".to_owned(),
            Self::Unfocused(action) => format!("点按输入框，留空按回车{action}"),
            Self::Ready(action) => format!("按回车{action}"),
        }
    }

    fn accepts(self, text: &str) -> bool {
        // The native text and the last change event must both be empty.
        matches!(self, Self::Ready(_)) && text.is_empty()
    }
}

// A checkpoint becomes a visible, editable draft. It cannot click, type,
// continue a budget or start the next connection by itself.
fn keep_task(ui: Ui, editor: Editor) -> impl IntoElement {
    let draft = ui.draft(editor);
    when(
        move || ui.offers_retry() && kotodama_app_core::handoff::capture(&ui.state.get()).is_some(),
        move || {
            row()
                .gap(px(8.))
                .px(px(6.))
                .child(
                    label(move || {
                        if draft.with(String::is_empty) {
                            "下次用新画面继续，需核对并发送草稿"
                        } else {
                            "先处理未发送的草稿"
                        }
                    })
                    .flex_1()
                    .min_w_0()
                    .number_of_lines(2)
                    .text_size(px(12.))
                    .text_color(tone(MUTED)),
                )
                .child(
                    control("保留进度并结束", move || {
                        if !ui.can_command() || ui.composing() || !draft.with(String::is_empty) {
                            return;
                        }
                        let shown = ui.state.get();
                        let now = ui.session.get().snapshot();
                        let Some(note) = kotodama_app_core::handoff::capture(&now) else {
                            return;
                        };
                        if shown.session_id != now.session_id
                            || shown.sent != now.sent
                            || kotodama_app_core::handoff::capture(&shown).as_ref() != Some(&note)
                        {
                            return;
                        }
                        draft.set(note.into_request());
                        ui.end();
                    })
                    .disabled(move || {
                        !ui.can_command() || !draft.with(String::is_empty) || ui.composing()
                    }),
                )
        },
    )
}

fn field(ui: Ui, editor: Editor, composing: Signal<bool>) -> (nsh_base::Input, Memo<PauseKey>) {
    let draft = ui.draft(editor);
    let muted = tone(MUTED);
    let field = element_ref();
    let focused = signal(false);
    cleanup(move || {
        composing.try_set(false);
    });
    let enter = computed(move || {
        if !can_resume(ui) {
            return PauseKey::Disabled;
        }
        let action = resume_action(&ui.state.get());
        draft.with(|text| PauseKey::for_editor(action, focused.get(), composing.get(), text))
    });
    // Window scope only. Release the binding when disabled, while composing
    // with an IME or when the microphone cannot be used in this session.
    let binding = computed(move || {
        let c = ui.controls.get();
        ui.prefs.active_mic_key().binding().filter(|_| {
            c.connected
                && (!c.paused || can_resume(ui))
                && !ui.ending.get()
                && !composing.get()
                && ui.has_mic()
        })
    });
    effect(move || {
        if let Some(key) = binding.get() {
            on_key_with(
                key,
                KeyOptions {
                    when: When::Always,
                    ..Default::default()
                },
                move |_| {
                    let on = ui.state.get().mic_on;
                    if on {
                        field.focus();
                    }
                    if ui.controls.get().paused {
                        ui.resume_listening();
                    } else {
                        ui.set_mic(!on);
                    }
                },
            );
        }
    });
    let input = input()
        .element_ref(&field)
        .label("消息")
        .on_focus(move || focused.set(true))
        .on_blur(move || {
            focused.set(false);
            composing.set(false);
        })
        .placeholder(move || ui.placeholder(editor))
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
        .on_composition_change(move |e: &Composition| {
            composing.set(e.composing);
            if e.composing && ui.confirm.get() == Some(Start::Send(editor)) {
                ui.confirm.set(None);
            }
        })
        // Only the focused editor submits. Don't bind Return on the window:
        // Shift+Return, composition and the focused approval button own it.
        .submit_behavior(SubmitBehavior::Submit)
        .on_submit(move |text: &str| {
            if !ui.controls.get().paused {
                ui.submit(editor, composing.get());
            } else if !composing.get() && kotodama_proto::stop_request(text) {
                ui.stop();
                draft.set(String::new());
            } else if enter.get().accepts(text) {
                ui.continue_budget();
            }
        })
        .text_size(px(14.0))
        .text_color(tone(INK));
    (input, enter)
}

fn composer(ui: Ui, composing: Signal<bool>) -> impl IntoElement {
    let editor = Editor::Main;
    let (input, enter) = field(ui, editor, composing);
    let submit = move || ui.submit(editor, composing.get());
    view().flex_none().child(
        view()
            .rounded(px(18.0))
            .bg(PAPER)
            .border_1()
            .border_color(RULE)
            .shadow_sm()
            .p(px(8.0))
            .child(input.h(px(50.0)).px(px(8.0)).py(px(5.0)))
            .child(
                row()
                    .gap_1()
                    .child(when(move || ui.has_mic(), move || mic(ui)))
                    .child(speaker(ui))
                    .child(when(
                        move || !ui.controls.get().running && ui.confirm.get().is_none(),
                        move || voice_entry(ui, editor),
                    ))
                    .child(
                        label(move || {
                            if ui.controls.get().paused {
                                enter.get().hint()
                            } else {
                                "Shift + 回车换行".to_owned()
                            }
                        })
                        .text_size(px(11.0))
                        .text_color(MUTED)
                        .number_of_lines(1)
                        .flex_1(),
                    )
                    .child(when(
                        move || ui.offers_pause(),
                        move || {
                            control("暂停", move || ui.command(QuickCommand::PauseTask))
                                .accessibility_label("暂停任务")
                                .disabled(move || !ui.can_command())
                        },
                    ))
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

fn voice_entry(ui: Ui, editor: Editor) -> impl IntoElement {
    let entry = computed(move || ui.safety.get().voice_entry());
    dynamic(move || {
        let action = entry.get();
        let title = if cfg!(target_os = "macos")
            && action == VoiceEntry::Model
            && ui.safety.get().voice == VoiceRoute::Mock
        {
            "配置语音"
        } else {
            action.label()
        };
        press(move || ui.voice_entry(editor, action))
            .accessibility_label(title)
            .disabled(move || ui.ending.get() || ui.confirm.get().is_some())
            .h(px(32.))
            .px(px(9.))
            .gap_1()
            .rounded_full()
            .bg(tone(FILL))
            .hover(|s| s.opacity(0.8))
            .child(glyph(
                if action == VoiceEntry::Speak {
                    icon::MIC
                } else {
                    icon::GEAR
                },
                tone(WARM),
            ))
            .child(label(title).font_weight(FontWeight::MEDIUM))
    })
}

fn setup_running(ui: Ui) -> View {
    row()
        .child(
            label(move || {
                if ui.restart_needed.get() {
                    "设置已更新，重启会话后生效"
                } else {
                    match ui.running_safety.get().voice_entry() {
                        VoiceEntry::Model
                            if ui.running_safety.get().voice == VoiceRoute::DictationOff =>
                        {
                            "语音转写未开启"
                        }
                        VoiceEntry::Model => "当前模型仅支持文字",
                        VoiceEntry::AudioFile => "正在使用音频文件",
                        _ => "本次会话未启用麦克风",
                    }
                }
            })
            .flex_1()
            .min_w_0()
            .text_size(px(12.))
            .text_color(tone(MUTED)),
        )
        .child(dynamic(move || {
            if ui.restart_needed.get() {
                control("重启会话", move || ui.restart()).disabled(move || ui.ending.get())
            } else if ui.running_safety.get().voice_entry() == VoiceEntry::Model {
                control("设置模型", move || {
                    settings::show(ui, settings::Page::Model)
                })
            } else {
                control("声音设置", move || {
                    settings::show(ui, settings::Page::Devices)
                })
            }
        }))
}

fn mic(ui: Ui) -> impl IntoElement {
    let state = computed(move || {
        let s = ui.state.get();
        (
            s.mic_on,
            ui.controls.get().paused,
            words::resume_label(&s, true),
            can_resume(ui),
            ui.ending.get(),
        )
    });
    dynamic(move || {
        let (on, paused, resume_voice, can_resume, ending) = state.get();
        let (name, path, color) = if paused {
            (resume_voice, icon::MIC, tone(WARM))
        } else if on {
            ("关闭麦克风", icon::MIC, tone(WARM))
        } else {
            ("打开麦克风", icon::MUTE, tone(MUTED))
        };
        icon_button(name, path, color, move || {
            if paused {
                ui.resume_listening();
            } else if !ui.controls.get().paused {
                ui.set_mic(!on);
            }
        })
        .selected(on)
        .disabled(!ui.has_mic() || !ui.controls.get().connected || paused && !can_resume || ending)
        .bg(if on {
            tone(WARM).opacity(0.16)
        } else {
            tone(PAPER)
        })
    })
}

fn speaker(ui: Ui) -> impl IntoElement {
    let playback = computed(move || {
        let s = ui.state.get();
        (ui.controls.get().connected && s.speaker_available).then_some(s.speaker_on)
    });
    dynamic(move || {
        let on = playback.get()?;
        let (name, path, color) = if on {
            ("关闭扬声器", icon::SPEAKER, tone(WARM))
        } else {
            ("打开扬声器", icon::SPEAKER_OFF, tone(MUTED))
        };
        // Send the displayed choice and let the client's receipt update both windows.
        Some(
            icon_button(name, path, color, move || ui.speaker(!on))
                .selected(on)
                .disabled(move || ui.ending.get())
                .bg(if on {
                    tone(WARM).opacity(0.16)
                } else {
                    tone(PAPER)
                }),
        )
    })
}

fn meter(used: u64, limit: u64) -> Option<View> {
    if limit == 0 || used == 0 {
        return None;
    }
    let ratio = used.min(limit) as f32 / limit as f32;
    Some(
        view().h(px(3.)).rounded_full().bg(tone(RULE)).child(
            view()
                .w(relative(ratio))
                .h(px(3.))
                .rounded_full()
                .bg(tone(if used >= limit { WARN } else { WARM })),
        ),
    )
}

/// Both windows read the gateway's counters, including after a budget extension.
fn usage(ui: Ui) -> impl IntoElement {
    let reading = computed(move || {
        let s = ui.state.get();
        (s.usage, s.token_usage)
    });
    dynamic(move || {
        let (time, tokens) = reading.get();
        view()
            .gap(px(5.))
            .child(
                row()
                    .flex_wrap()
                    .child(time.map(|u| {
                        label(words::usage(u))
                            .text_size(px(12.))
                            .text_color(tone(MUTED))
                    }))
                    .child(view().flex_1())
                    .child(when(
                        move || ui.controls.get().connected && ui.state.get().speaker_available,
                        move || {
                            label(move || {
                                if ui.state.get().speaker_on {
                                    "扬声器已开"
                                } else {
                                    "扬声器已关"
                                }
                            })
                            .text_size(px(11.))
                            .text_color(tone(MUTED))
                        },
                    ))
                    .child(when(
                        move || {
                            ui.controls.get().connected && !ui.controls.get().paused && ui.has_mic()
                        },
                        move || {
                            label(move || {
                                let state = words::audio(&ui.state.get(), false);
                                let key = ui.prefs.active_mic_key();
                                if ui.prefs.mic_key.get() != key {
                                    return format!("{state} · 快捷键冲突");
                                }
                                if key == MicKey::Off {
                                    state.to_owned()
                                } else {
                                    format!("{state} · {}", key.label())
                                }
                            })
                            .text_size(px(11.))
                            .text_color(tone(MUTED))
                        },
                    )),
            )
            .child(time.and_then(|u| meter(u.elapsed_s, u.budget_s)))
            .child(
                tokens
                    .and_then(words::tokens)
                    .map(|line| label(line).text_size(px(12.)).text_color(tone(MUTED))),
            )
            .child(tokens.and_then(|u| meter(u.tokens, u.budget_tokens)))
    })
}

fn option_button(
    title: &'static str,
    selected: impl Fn() -> bool + Copy + 'static,
    act: impl Fn() + 'static,
) -> ButtonElement {
    let (fill, ink, muted) = (tone(COOL), tone(INK), tone(MUTED));
    press(act)
        .selected(selected)
        .min_h(px(28.))
        .px(px(9.))
        .rounded(px(7.))
        .bg(move || if selected() { fill } else { fill.opacity(0.) })
        .hover(move |s| s.bg(fill))
        .child(
            label(title)
                .text_size(px(12.))
                .text_color(move || if selected() { ink } else { muted }),
        )
}

fn options(ui: Ui) -> View {
    let mut speeds = row().flex_wrap().gap_1().child(label("模型速度"));
    for (name, speed) in [
        ("快速", ModelSpeed::Fast),
        ("均衡", ModelSpeed::Balanced),
        ("深入", ModelSpeed::Thorough),
    ] {
        speeds = speeds.child(
            option_button(
                name,
                move || ui.state.get().model_speed == speed,
                move || {
                    // Resending the same speed could interrupt the current turn.
                    if ui.state.get().model_speed != speed {
                        ui.command(QuickCommand::Speed(speed));
                    }
                },
            )
            .disabled(move || !ui.can_command()),
        );
    }
    let mut keys = row().flex_wrap().gap_1().child(label("麦克风快捷键"));
    for key in [MicKey::Standard, MicKey::Shift, MicKey::Off] {
        keys = keys.child(
            option_button(
                key.label(),
                move || ui.prefs.mic_key.get() == key,
                move || ui.prefs.select_mic_key(key),
            )
            .disabled(move || ui.prefs.mic_conflict(key)),
        );
    }
    view()
        .gap_1()
        .child(speeds)
        .child(keys)
        .child(dynamic(move || {
            if let Some(message) = ui.prefs.mic_error.get() {
                return Some(label(message).text_size(px(12.)).text_color(tone(WARN)));
            }
            [MicKey::Standard, MicKey::Shift]
                .into_iter()
                .find(|&key| ui.prefs.mic_conflict(key))
                .map(|key| {
                    label(format!("{} 已用于全局快捷键，请选其他组合。", key.label()))
                        .text_size(px(12.))
                        .text_color(tone(WARN))
                })
        }))
        .child(when(
            move || !ui.has_mic(),
            || {
                label("本次会话未启用麦克风，可继续键入。")
                    .text_size(px(12.))
                    .text_color(tone(MUTED))
            },
        ))
}

fn session_bar(ui: Ui, editor: Editor, composing: Signal<bool>) -> impl IntoElement {
    let expanded = signal(false);
    let modes = move || {
        let mode = |title, teaching| {
            option_button(
                title,
                move || ui.state.get().teaching == teaching,
                move || ui.command(QuickCommand::Teaching(teaching)),
            )
            .disabled(move || !ui.can_command() || ui.state.get().teaching == teaching)
            .disabled_style(|s| s.opacity(1.0))
        };
        view()
            .gap_1()
            .child(
                row()
                    .flex_wrap()
                    .gap_1()
                    .child(mode("仅教学", true))
                    .child(mode(if live(ui) { "操作" } else { "演练" }, false))
                    .child(view().flex_1())
                    .child(
                        control("清除标注", move || ui.command(QuickCommand::Clear))
                            .px(px(9.))
                            .disabled(move || !ui.can_command()),
                    )
                    .child(
                        control(
                            move || {
                                if expanded.get() {
                                    "收起"
                                } else {
                                    "速度与快捷键"
                                }
                            },
                            move || expanded.update(|open| *open = !*open),
                        )
                        .px(px(9.)),
                    ),
            )
            .child(when(move || expanded.get(), move || options(ui)))
    };
    view()
        .gap(px(7.))
        // While reviewing a tool in the record window, the optional settings
        // can take the meters' place. Keep the budget visible during a pause.
        .child(when(
            move || {
                editor == Editor::Quick
                    || !expanded.get()
                    || ui.controls.get().paused
                    || ui.state.get().tools.is_empty()
            },
            move || usage(ui),
        ))
        .child(when(
            move || ui.controls.get().connected && !ui.controls.get().paused,
            modes,
        ))
        .child(when(
            move || ui.controls.get().paused,
            move || {
                view()
                    .gap(px(7.))
                    .rounded(px(12.))
                    .p(px(10.))
                    .bg(tone(WARN).opacity(0.11))
                    .child(
                        label(move || {
                            if words::checkpoint(&ui.state.get()) {
                                "预算已用过半"
                            } else {
                                "已达到会话用量上限"
                            }
                        })
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(tone(WARN)),
                    )
                    .child(
                        label(move || words::extension(&ui.state.get()))
                            .text_size(px(12.))
                            .text_color(tone(INK)),
                    )
                    .child(when(
                        move || can_resume(ui) && ui.has_mic(),
                        move || {
                            label(move || {
                                let key = ui.prefs.active_mic_key();
                                let shortcut = if key == MicKey::Off || composing.get() {
                                    String::new()
                                } else {
                                    format!("或按 {} ", key.label())
                                };
                                format!(
                                    "点麦克风{shortcut}可{}并开启语音。",
                                    resume_action(&ui.state.get())
                                )
                            })
                            .text_size(px(12.))
                            .text_color(tone(MUTED))
                        },
                    ))
                    .child(
                        row()
                            .flex_wrap()
                            .justify_end()
                            .child(
                                control("结束会话", move || ui.end())
                                    .disabled(move || ui.ending.get()),
                            )
                            .child(
                                primary(
                                    move || {
                                        if ui.state.get().continuing {
                                            "正在继续…"
                                        } else {
                                            resume_action(&ui.state.get())
                                        }
                                    },
                                    move || ui.continue_budget(),
                                )
                                .disabled(move || !can_resume(ui)),
                            ),
                    )
            },
        ))
}

pub fn error(ui: Ui) -> Option<String> {
    let state = ui.state.get();
    match (state.error.as_deref(), ui.error.get()) {
        (Some(message), Some(note)) => Some(format!("{}。{note}", words::error(message))),
        (Some(message), None) => Some(words::error(message).to_owned()),
        (None, note) => note,
    }
}

// A size-to-content popup grows downwards from its anchor. Use the work
// area's bottom, including on displays whose origin isn't (0, 0).
fn quick_height(dock: Dock, screen: Option<nsh_core::desktop::Display>) -> Length {
    let Some(screen) = screen else {
        return auto();
    };
    let visible = screen.visible_bounds;
    let space = visible.origin.y + visible.size.height - crate::below_island(&screen, dock).y;
    px(space.0.floor().max(0.)).into()
}

fn quick_panel(
    anchor: impl Fn() -> (Dock, Option<nsh_core::desktop::Display>) + 'static,
    line: View,
    details: impl IntoElement,
    review: impl Fn() + 'static,
) -> View {
    let area = element_ref();
    effect(move || {
        review();
        area.scroll_to(point(px(0.), px(0.)), false);
    });
    view()
        .rounded(px(24.0))
        .bg(BLACK)
        .border_1()
        .border_color(WHITE.opacity(0.14))
        .overflow_hidden()
        .max_h(move || {
            let (dock, screen) = anchor();
            quick_height(dock, screen)
        })
        .child(line.flex_none())
        .child(
            scroll()
                .element_ref(&area)
                .flex_shrink_1()
                .min_h_0()
                .focusable(true)
                .child(details),
        )
}

#[path = "quick.rs"]
mod quick_view;
pub(crate) use quick_view::quick;

/// Nothing has been said yet.
fn welcome(ui: Ui) -> impl IntoElement {
    view()
        .min_h(relative(1.0))
        .items_center()
        .justify_center()
        .gap(px(8.0))
        .p_6()
        .child(orb(64.0).mb(px(14.0)))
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
                primary("开始会话", move || {
                    ui.start(Start::Session(Editor::Main), false)
                })
                .disabled(move || ui.ending.get() || ui.confirm.get().is_some())
                .min_h(px(38.0))
                .px(px(24.0))
                .rounded_full()
                .mt(px(14.0))
            },
        ))
        .child(when(
            move || {
                cfg!(target_os = "macos")
                    && !ui.controls.get().running
                    && ui.safety.get().voice == VoiceRoute::Mock
                    && ui.confirm.get().is_none()
            },
            move || {
                control("用 Magpie 5.3 Flash 试试语音", move || {
                    settings::show(ui, settings::Page::Model)
                })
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
                label(move || line().caption)
                    .text_color(MUTED)
                    .text_size(px(11.)),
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

fn history(ui: Ui, page: Signal<Page>, reviewing: impl Fn() -> bool + Copy + 'static) -> View {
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
    let empty = move || page.get() == Page::Talk && !reviewing() && lines.with(Vec::is_empty);
    view()
        .gap(px(10.0))
        .child(tabs)
        .child(when(empty, move || {
            scroll().flex_1().min_h_0().child(welcome(ui))
        }))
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
                                        Page::Talk => "还没有对话",
                                        Page::Actions => "还没有动作",
                                        Page::Logs => "还没有日志",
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
        (
            s.session_id.clone(),
            s.retry,
            s.confirmations.clone(),
            s.tools.clone(),
        )
    });
    dynamic(move || {
        let (session_id, retry, questions, tools) = pending.get();
        let owner = stored(session_id);
        let mut cards = Vec::new();
        for q in &questions {
            let id = q.action_id.clone();
            let answer = move |approved| {
                let id = id.clone();
                move || {
                    ui.reply(
                        &owner.get(),
                        retry,
                        Command::Confirm {
                            action_id: id.clone(),
                            approved,
                        },
                    )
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
                tool_card(tool, move |approved| {
                    ui.reply(&owner.get(), retry, Command::ToolReply { number, approved })
                })
                .into_element(),
            );
        }
        cards
    })
}

fn tool_card(tool: &ToolConfirmation, reply: impl Fn(bool) + Copy + 'static) -> View {
    view()
        .key(format!("tool-{}", tool.number))
        .flex_shrink_1()
        .gap(px(6.0))
        .p(px(8.0))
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
                .flex_shrink_1()
                .min_h(px(48.0))
                .max_h(px(116.0))
                .bg(tone(BACK))
                .rounded_md()
                .focusable(true)
                .child(label(words::details(tool)).selectable(true).p_2()),
        )
        .child(
            row()
                .justify_end()
                .child(control("拒绝", move || reply(false)))
                .child(primary("允许", move || reply(true))),
        )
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
            move || control("结束会话", move || ui.end()).disabled(move || ui.ending.get()),
        ))
        .child(icon_button("设置", icon::GEAR, MUTED, move || {
            settings::show(ui, settings::Page::General)
        }))
}

// Leave space for the tabs and at least one message before allocating space
// to the variable-height controls and approvals. The composer stays in view.
fn record_body(
    controls: View,
    history: View,
    reviewing: impl Fn() -> bool + Copy + 'static,
    review: impl Fn() -> View + 'static,
    composer: impl IntoElement,
) -> View {
    const HISTORY: f32 = 90.;
    const GAP: f32 = 10.;
    const REVIEW: f32 = 125.;
    view()
        .flex_1()
        .min_h_0()
        .px_4()
        .pb_4()
        .gap(px(GAP))
        .child(
            scroll()
                .flex_shrink_1()
                .min_h_0()
                .focusable(true)
                .child(controls),
        )
        .child(
            view()
                .flex_1()
                .min_h(move || {
                    px(if reviewing() {
                        HISTORY + GAP + REVIEW
                    } else {
                        HISTORY
                    })
                })
                .gap(px(GAP))
                .child(history.flex_1().min_h(px(HISTORY)))
                .child(when(reviewing, move || {
                    scroll()
                        .max_h(px(220.0))
                        .min_h_0()
                        .flex_shrink_1()
                        .focusable(true)
                        .child(review())
                })),
        )
        .child(composer)
}

pub fn main(ui: Ui) -> impl IntoElement {
    let page = signal(Page::Talk);
    let composing = ui.main_composing;
    let controls = view()
        .gap(px(10.0))
        .child(unsafe_note(ui))
        .child(handoff_note(ui))
        .child(when(
            move || ui.needs_voice_setup(),
            move || setup_running(ui),
        ))
        .child(when(
            move || {
                ui.controls.get().connected
                    || ui.state.get().usage.is_some()
                    || ui
                        .state
                        .get()
                        .token_usage
                        .is_some_and(|u| u.tokens > 0 || u.budget_tokens > 0)
            },
            move || session_bar(ui, Editor::Main, composing),
        ))
        .child(when(
            move || ui.shortcut_failed.get(),
            move || {
                row()
                    .child(label("有快捷键不可用").text_color(MUTED))
                    .child(control("检查快捷键", move || {
                        settings::show(ui, settings::Page::General)
                    }))
            },
        ))
        .child(dynamic(move || {
            error(ui).map(|message| {
                row()
                    .px(px(10.0))
                    .py(px(5.0))
                    .rounded(px(12.0))
                    .bg(WARN.opacity(0.1))
                    .child(label(message).text_color(WARN).number_of_lines(2).flex_1())
                    .child(if ui.blocked.get() {
                        control("查看权限", move || {
                            settings::show(ui, settings::Page::Permissions)
                        })
                    } else if ui.offers_retry() {
                        control("继续执行", move || ui.command(QuickCommand::RetryTask))
                            .disabled(move || !ui.can_command())
                    } else {
                        control("查看日志", move || page.set(Page::Logs))
                    })
            })
        }))
        .child(keep_task(ui, Editor::Main));
    let reviewing = move || {
        let s = ui.state.get();
        !s.tools.is_empty()
            || !s.confirmations.is_empty()
            || needs_permission(ui)
            || ui.confirm.get().is_some_and(|c| c.editor() == Editor::Main)
    };
    let review = move || {
        view()
            .gap_2()
            .max_h(move || {
                let s = ui.state.get();
                if s.tools.len() == 1 && s.confirmations.is_empty() && !needs_permission(ui) {
                    relative(1.).into()
                } else {
                    auto()
                }
            })
            .child(start_prompt(ui, Editor::Main))
            .child(questions(ui))
            .child(when(
                move || needs_permission(ui),
                move || {
                    row()
                        .child(label("会话缺少权限").text_color(WARN).flex_1())
                        .child(control("查看权限", move || {
                            settings::show(ui, settings::Page::Permissions)
                        }))
                },
            ))
    };
    view()
        .flex_1()
        .bg(BACK)
        .child(header(ui))
        .child(record_body(
            controls,
            history(ui, page, reviewing),
            reviewing,
            review,
            composer(ui, composing),
        ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use kotodama_app_core::{TokenUsage, Usage};
    use nsh_core::desktop::{Display, DisplayId};
    use nsh_core::element::{Root, desktop};
    use nsh_core::{ApproxTextEngine, Core, MountBatch, MountItem};

    fn tool() -> ToolConfirmation {
        ToolConfirmation {
            number: 1,
            name: "read".into(),
            args: "long/path/".repeat(100).into(),
            root: "workspace".into(),
            timeout_s: 30,
        }
    }

    #[component]
    fn ReviewingComposer() -> impl IntoElement {
        let ui = Ui::fixture();
        ui.running_safety.replace(crate::session::Safety {
            mic: true,
            voice: VoiceRoute::DirectLocal,
            ..Default::default()
        });
        let mut s = State::default();
        s.session_id = Some("review".into());
        s.turn = kotodama_app_core::Turn::Replying;
        s.mic_available = true;
        s.mic_on = true;
        s.speaker_available = true;
        s.tools.push(tool());
        ui.state.set(s.into());
        composer(ui, ui.main_composing)
    }

    #[test]
    fn local_mic_key_stays_bound_while_reviewing_with_playback_off() {
        use nsh_core::{EventKind, EventPayload, PayloadValue, ROOT_ID};
        let mut core = Core::new(ApproxTextEngine, size(px(420.), px(120.)));
        core.mount_root(&Root::of::<ReviewingComposer>());
        let initial = core.commit().unwrap();
        let key = initial
            .items
            .iter()
            .find_map(|item| match item {
                MountItem::Keymap(keys) => keys.bindings().iter().find(|key| {
                    key.in_text && matches!(key.keystroke.to_string().as_str(), "cmd+d" | "ctrl+d")
                }),
                _ => None,
            })
            .expect("the local mic shortcut should work while typing a correction");
        assert!(!key.repeat);
        assert!(core.component_event(
            ROOT_ID,
            EventKind::KeyCommand,
            &EventPayload::Value(PayloadValue::Number(key.id.into())),
        ));
        // The mute shortcut returns focus to the editor. The test session
        // has no client process and cannot open a real device.
        assert!(core.commit().unwrap().items.iter().any(|item| matches!(
            item,
            MountItem::Command {
                command: nsh_core::Command::Focus,
                ..
            }
        )));
    }

    fn vertical(core: &Core<ApproxTextEngine>, batch: &MountBatch, name: &str) -> (f32, f32) {
        let id = batch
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
            .unwrap_or_else(|| panic!("missing {name}"));
        let m = core.measure(id).unwrap();
        (m.page.y.0, m.page.y.0 + m.frame.size.height.0)
    }

    // Real scroll containers and tool card, with fixed-size siblings to
    // avoid depending on platform fonts or starting an app session.
    #[component]
    fn Record() -> impl IntoElement {
        view().flex_1().child(view().h(px(BAR))).child(record_body(
            view().h(px(214.)),
            view()
                .gap(px(10.))
                .child(view().h(px(32.)).label("tabs"))
                .child(scroll().flex_1().label("messages")),
            || true,
            || {
                view()
                    .max_h_full()
                    .child(tool_card(&tool(), |_| unreachable!()))
            },
            view().h(px(100.)).label("composer"),
        ))
    }

    #[test]
    fn long_approval_keeps_tabs_message_decisions_and_composer_visible() {
        let mut core = Core::new(
            ApproxTextEngine,
            size(px(crate::LEAST.0), px(crate::LEAST.1)),
        );
        core.mount_root(&Root::of::<Record>());
        let batch = core.commit().unwrap();
        let (mut end, height) = (BAR, crate::LEAST.1);
        for name in [
            "tabs",
            "messages",
            "目录、命令和完整参数",
            "允许",
            "composer",
        ] {
            let (top, bottom) = vertical(&core, &batch, name);
            assert!(
                top >= end && bottom <= height && bottom > top,
                "{name}: {top}..{bottom}"
            );
            if name == "messages" {
                assert!(bottom - top >= 40.);
            }
            end = bottom;
        }
    }

    #[component]
    fn Quick() -> impl IntoElement {
        quick_panel(
            || {
                (
                    Dock::Right,
                    desktop::displays().into_iter().find(|s| s.primary),
                )
            },
            view().h(px(126.)).label("line"),
            view().h(px(680.)).label("details"),
            || {},
        )
    }

    #[test]
    fn quick_scroll_respects_work_area_notch_and_display_changes() {
        let mut core = Core::new(ApproxTextEngine, size(px(320.), px(900.)));
        let mut screen = Display::new(
            DisplayId(1),
            bounds(point(px(-320.), px(80.)), size(px(320.), px(600.))),
            bounds(point(px(-320.), px(104.)), size(px(320.), px(560.))),
            true,
        );
        screen
            .cutouts
            .push(bounds(point(px(-180.), px(80.)), size(px(40.), px(32.))));
        core.set_displays([screen.clone()].into());
        core.mount_root(&Root::of::<Quick>());
        let batch = core.commit().unwrap();
        let scroll = batch
            .items
            .iter()
            .find_map(|i| match i {
                MountItem::Create {
                    id,
                    kind: nsh_core::ViewKind::Scroll,
                } => Some(*id),
                _ => None,
            })
            .unwrap();
        for height in [560., 400., 760.] {
            screen.visible_bounds.size.height = px(height);
            core.set_displays([screen.clone()].into());
            let _ = core.commit();
            let (top, bottom) = vertical(&core, &batch, "line");
            let viewport = core.measure(scroll).unwrap();
            assert_eq!(bottom - top, 126.);
            assert_eq!(viewport.page.y, px(bottom));
            // The notch extends 8pt below the menu, followed by the island's
            // 38pt offset. The frame includes a 1pt border on both edges.
            assert_eq!(
                viewport.page.y.0 + viewport.frame.size.height.0 + 1.,
                height - 46.
            );
            assert!(vertical(&core, &batch, "details").1 > height - 46.);
        }
    }

    #[test]
    fn return_requires_focus_and_both_text_sources_to_be_empty() {
        assert!(!PauseKey::Disabled.accepts(""));
        for action in ["继续任务", "追加额度并继续"] {
            let ready = PauseKey::for_editor(action, true, false, "");
            assert!(ready.accepts(""));
            assert_eq!(ready.hint(), format!("按回车{action}"));
            assert!(!PauseKey::for_editor(action, false, false, "").accepts(""));
            assert!(!PauseKey::for_editor(action, true, true, "").accepts(""));
            for text in ["保留草稿", " ", "\n"] {
                assert!(!ready.accepts(text));
                assert!(!PauseKey::for_editor(action, true, false, text).accepts(""));
            }
        }
    }

    #[test]
    fn resume_requires_a_live_pause_without_an_open_review_or_pending_request() {
        let mut state = State::default();
        state.session_id = Some("session".into());
        assert!(!ready_to_resume(&state));
        state.usage = Some(Usage {
            elapsed_s: 30,
            budget_s: 60,
            paused: true,
            ..Default::default()
        });
        assert!(ready_to_resume(&state));
        assert_eq!(resume_action(&state), "继续任务");
        state.token_usage = Some(TokenUsage {
            tokens: 100,
            budget_tokens: 100,
        });
        assert_eq!(resume_action(&state), "追加额度并继续");
        state.turn = kotodama_app_core::Turn::Stopped;
        assert_eq!(resume_action(&state), "追加额度并恢复会话");
        assert!(words::extension(&state).contains("等待新指令"));
        assert!(ready_to_resume(&state));
        state.tools.push(tool());
        assert!(!ready_to_resume(&state));
        state.tools.clear();
        state.confirmations.push(kotodama_app_core::Confirmation {
            action_id: "wait".into(),
            action: kotodama_proto::Action::Wait { duration_ms: 1 },
            reason: String::new(),
            question: String::new(),
            yes: String::new(),
            no: String::new(),
        });
        assert!(!ready_to_resume(&state));
        state.confirmations.clear();
        state.continuing = true;
        assert!(!ready_to_resume(&state));
    }
}
