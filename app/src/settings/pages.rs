use std::path::PathBuf;

use nsh_base::{input, switch};

use super::*;
use crate::permissions;
use crate::session::destination;
use crate::views::{
    BACK, BAR, FILL, INK, MUTED, PAPER, RULE, WARM, WARN, choice, control, glyph, icon, label,
    press, primary, row, trough,
};
use crate::words::{DRY, UNSAFE};

mod collaboration;
mod model;
mod picture;
#[cfg(test)]
mod tests;

fn hint(s: impl IntoReactive<SharedString>) -> Text {
    label(s)
        .text_size(px(12.))
        .line_height(px(18.))
        .text_color(MUTED)
}

fn group() -> View {
    view()
        .rounded(px(14.))
        .bg(PAPER)
        .border_1()
        .border_color(RULE)
        .px(px(16.))
        .py(px(13.))
        .gap(px(13.))
}

fn heading(s: &'static str) -> Text {
    label(s).font_weight(FontWeight::SEMIBOLD)
}

fn line(title: &'static str, help: &'static str, right: impl IntoElement) -> View {
    row()
        .child(
            view()
                .flex_1()
                .min_w_0()
                .gap_1()
                .child(label(title))
                .child((!help.is_empty()).then(|| hint(help))),
        )
        .child(right)
}

fn setting_switch(
    title: &'static str,
    checked: impl Fn() -> bool + 'static,
    set: impl Fn(bool) + 'static,
) -> nsh_base::SwitchElement {
    switch()
        .accessibility_label(title)
        .checked(checked)
        .on_change(move |yes: &bool| set(*yes))
        .track_class(
            "w-9 h-5 p-0.5 rounded-full bg-neutral-300 dark:bg-neutral-600 checked:bg-[#df8038]",
        )
        .thumb_class("w-4 h-4 rounded-full bg-white shadow-sm checked:translate-x-4")
        .rounded_full()
        .focus_visible(|s| s.outline(px(2.)).outline_color(WARM))
}

fn toggle(
    title: &'static str,
    help: &'static str,
    checked: impl Fn() -> bool + 'static,
    set: impl Fn(bool) + 'static,
) -> View {
    line(title, help, setting_switch(title, checked, set))
}

fn rule() -> View {
    view().h(px(1.)).bg(RULE)
}

/// Mount inside the same start prompt in both editors, before its action row.
/// A normal confirmation never stores permission for a later shortcut.
pub(crate) fn start_options(ui: Ui, request: Start) -> impl IntoElement {
    dynamic(move || {
        let safety = ui.safety.get();
        let remember = ui.can_remember(request);
        let navigation =
            safety.live && safety.early_navigation && (safety.mic || safety.audio_file);
        let recall = safety.screen && safety.visual_recall;
        (remember || navigation || recall).then(|| {
            view().gap_1()
                .child(navigation.then(|| label(format!("已开启提前导航。{}", crate::session::EARLY_NAVIGATION_NOTICE))))
                .child(recall.then(|| label(format!("已开启画面回顾。{}", crate::session::VISUAL_RECALL_NOTICE))))
                .child(remember.then(|| {
                    let (help, action) = if safety.mic {
                        ("同意后，本次退出 App 前，点「开始说话」或按全局语音键会直接开麦并录制这块屏幕。键盘呼出不会开麦。", "同意开麦并记住到退出")
                    } else {
                        ("同意后，本次退出 App 前，按快捷输入键或开始键盘会话会直接录制这块屏幕，不开麦。", if matches!(request, Start::Send(_)) { "同意并发送，记住到退出" } else { "同意并记住到退出" })
                    };
                    view().gap_1()
                        .child(label(help).text_size(px(12.)))
                        .child(label("仅限本机 Magpie 演练。画面和文字可能转发到云端，可从菜单栏取消授权。").text_size(px(12.)))
                        .child(control(action, move || ui.remember_start(request)).accessibility_label(action))
                }))
        })
    })
}

fn preset_review(ui: Ui, request: Start) -> View {
    // Only Launch::can_remember presets reach this page. A changed file or
    // screen on confirmation returns to the full editor disclosure.
    let safety = ui.safety.get();
    group()
        .child(heading(if safety.mic {
            "开始语音演练"
        } else {
            "开始键盘演练"
        }))
        .child(label(DRY))
        .child(
            safety
                .target
                .as_ref()
                .map(|target| label(format!("开始后会录制{}。", target.label)).text_color(WARN)),
        )
        .child(
            safety
                .audio_notice()
                .map(|note| label(note).text_color(WARN)),
        )
        .child(crate::settings::start_options(ui, request))
        .child(rule())
        .child(
            row()
                .flex_wrap()
                .justify_end()
                .child(
                    control("取消", move || ui.settings.cancel_review(ui))
                        .accessibility_label("取消启动"),
                )
                .child(
                    primary("仅同意这一次", move || ui.start(request, true))
                        .accessibility_label("仅同意这一次"),
                ),
        )
}

#[derive(Clone, Copy)]
struct SettingsComposition(Signal<bool>);

fn field(
    title: &'static str,
    value: impl Fn() -> String + 'static,
    change: impl Fn(String) + 'static,
) -> nsh_base::Input {
    let guard = use_context::<SettingsComposition>();
    input()
        .label(title)
        .value(value)
        .on_change(move |v: &str| change(v.to_owned()))
        .on_composition_change(move |event: &Composition| {
            if let Some(SettingsComposition(active)) = guard {
                active.set(event.composing);
            }
        })
        .on_blur(move || {
            if let Some(SettingsComposition(active)) = guard {
                active.set(false);
            }
        })
        .auto_capitalize(AutoCapitalize::None)
        .auto_correct(false)
        .h(px(34.))
        .px(px(10.))
        .bg(BACK)
        .rounded(px(9.))
        .border_1()
        .border_color(RULE)
        .focus(|s| s.border_color(WARM))
        .text_size(px(13.))
        .text_color(INK)
}

fn checked_field(
    target: FieldTarget,
    input: nsh_base::Input,
    invalid: impl Fn() -> bool + 'static,
    message: &'static str,
) -> View {
    let invalid = computed(invalid);
    view()
        .element_ref(&target.block)
        .gap_1()
        .child(
            input
                .element_ref(&target.control)
                .border_color(move || if invalid.get() { WARN } else { RULE })
                .optional_accessibility_description(move || invalid.get().then(|| message.into())),
        )
        .child(when(
            move || invalid.get(),
            move || {
                hint(message)
                    .text_color(WARN)
                    .accessibility_live_region(|| nsh_core::LiveRegion::Polite)
            },
        ))
}

fn voice_binding(ui: Ui) -> View {
    let f = ui.settings;
    let d = f.draft;
    let issue = move || d.with(|s| s.bindings().voice_issue(ui.prefs.mic_key.get()));
    let change = move |key| {
        f.voice_error.set(None);
        d.update(|s| s.voice_hotkey = key);
    };
    view().gap_2().element_ref(&f.voice_key.block)
        .child(rule())
        .child(row()
            .child(label("全局语音"))
            .child(view().min_w_0().flex_1().child(field(
                "全局语音快捷键", move || d.with(|s| s.voice_hotkey.clone()), change,
            ).element_ref(&f.voice_key.control)
                .placeholder("未启用").border_color(move || if issue().is_some() { WARN } else { RULE })
                .optional_accessibility_description(move || issue().map(Into::into))))
            .child(control("关闭", move || change(String::new()))
                .accessibility_label("关闭全局语音快捷键")))
        .child(voice_choices(f))
        .child(dynamic(move || {
            issue().map(String::from).or_else(|| f.voice_error.get())
                .map(|reason| hint(reason).text_color(WARN)
                    .accessibility_live_region(|| nsh_core::LiveRegion::Polite))
        }))
        .child(hint("按一次唤起语音，首次开麦需确认。会话中按键切麦，等待批准或额度暂停时只显示快捷框。已授权的一键待命可从菜单栏取消。"))
        .child(when(move || ui.standby_enabled(), move || {
            control("取消一键待命授权", move || ui.forget_standby())
        }))
        .child(hint(move || {
            let local = ui.prefs.active_mic_key().label();
            match f.voice_label() {
                Some(key) => format!("当前全局语音 {key} · 窗口内切麦 {local}"),
                None => format!("全局语音已关闭 · 窗口内切麦 {local}"),
            }
        }))
}

fn voice_choices(f: Form) -> View {
    let mut keys = row().flex_wrap().child(hint("常用键"));
    for (label, binding) in [
        ("⌃⌥M", "Ctrl+Option+M"),
        ("⌃⌥V", "Ctrl+Option+V"),
        ("⌃⇧M", "Ctrl+Shift+M"),
    ] {
        keys = keys.child(
            choice(
                label,
                move || f.draft.with(|s| same_key(&s.voice_hotkey, binding)),
                move || {
                    f.voice_error.set(None);
                    f.draft.update(|s| s.voice_hotkey = binding.into());
                },
            )
            .accessibility_label(format!("使用 {binding}"))
            .disabled(move || f.busy.get()),
        );
    }
    keys
}

fn general(ui: Ui) -> View {
    let f = ui.settings;
    let d = f.draft;
    let issue = move || d.with(|s| s.bindings().typing_issue());
    f.read_login();
    let overlay = |name, mode| {
        choice(
            name,
            move || d.get().overlay == mode,
            move || d.update(|s| s.overlay = mode),
        )
    };
    view()
        .gap_3()
        .child(
            group()
                .child(
                    row()
                        .element_ref(&f.typing_key.block)
                        .child(label("快捷输入"))
                        .child(
                            view().flex_1().child(
                                field(
                                    "快捷键",
                                    move || d.get().hotkey,
                                    move |key| {
                                        f.key_error.set(None);
                                        f.voice_error.set(None);
                                        d.update(|s| s.hotkey = key);
                                    },
                                )
                                .element_ref(&f.typing_key.control)
                                .border_color(move || if issue().is_some() { WARN } else { RULE })
                                .optional_accessibility_description(move || {
                                    issue().map(Into::into)
                                }),
                            ),
                        ),
                )
                .child(dynamic(move || {
                    match issue().map(String::from).or_else(|| f.key_error.get()) {
                        Some(e) => {
                            let state = f.typing_label().map_or_else(
                                || "快捷输入未启用。".to_owned(),
                                |key| format!("当前快捷输入 {key}。"),
                            );
                            hint(format!("{e}{state}"))
                                .text_color(WARN)
                                .accessibility_live_region(|| nsh_core::LiveRegion::Polite)
                        }
                        None => hint("例如 Ctrl+Alt+K。留空可关闭快捷键，保存后立即生效。"),
                    }
                }))
                .child(cfg!(target_os = "macos").then(|| voice_binding(ui)))
                .child(rule())
                .child(toggle(
                    "启动时显示输入框",
                    "",
                    move || d.get().show_input,
                    move |v| d.update(|s| s.show_input = v),
                ))
                .child(rule())
                .child(dynamic(move || match f.login.get() {
                    Some(on) => toggle(
                        "登录时启动",
                        "由系统管理，切换后立即生效。",
                        move || on,
                        move |v| {
                            if !f.busy.get() {
                                f.login(v)
                            }
                        },
                    ),
                    None => row().child(hint("正在读取系统登录项…")),
                })),
        )
        .child(heading("灵动岛"))
        .child(
            group()
                .child(
                    view()
                        .element_ref(&f.overlay_choice.block)
                        .gap_1()
                        .child(line(
                            "显示灵动岛",
                            "自动模式仅在支持的真实屏幕上显示。",
                            trough()
                                .child(overlay("自动", Overlay::Auto))
                                .child(
                                    overlay("开", Overlay::On)
                                        .element_ref(&f.overlay_choice.control),
                                )
                                .child(overlay("关", Overlay::Off)),
                        ))
                        .child(when(
                            move || {
                                d.with(|s| {
                                    s.overlay == Overlay::On && s.screen == Screen::Synthetic
                                })
                            },
                            || {
                                hint("测试画面无法打开灵动岛，请选「自动」或「关」。")
                                    .text_color(WARN)
                            },
                        )),
                )
                .child(rule())
                .child(toggle(
                    "屏幕边缘发光",
                    "",
                    move || d.get().border > 0.,
                    move |v| {
                        let saved = f.saved.get().border;
                        d.update(|s| {
                            s.border = if !v {
                                0.
                            } else if saved > 0. {
                                saved
                            } else {
                                1.
                            }
                        });
                    },
                ))
                .child(rule())
                .child(toggle(
                    "指针平滑移动",
                    "",
                    move || d.get().glide,
                    move |v| d.update(|s| s.glide = v),
                ))
                .child(rule())
                .child(toggle(
                    "减少动态效果",
                    "",
                    move || d.get().reduce_motion,
                    move |v| d.update(|s| s.reduce_motion = v),
                )),
        )
}

fn display_picker(ui: Ui) -> View {
    let f = ui.settings;
    let d = f.draft;
    let option = move |name: String, choice: Option<(usize, nsh_core::desktop::DisplayId)>| {
        let selected = move || {
            d.with(|s| s.monitor) == choice.map(|(i, _)| i)
                && (choice.is_none()
                    || ui
                        .screens
                        .with(|screens| f.monitor_issue(screens))
                        .is_none())
        };
        press(move || {
            f.monitor_choice.set(choice);
            d.update(|s| s.monitor = choice.map(|(i, _)| i));
        })
        .accessibility_label(name.clone())
        .selected(selected)
        .min_h(px(34.))
        .px(px(10.))
        .gap_2()
        .rounded(px(8.))
        .bg(move || if selected() { FILL } else { BACK })
        .hover(|s| s.bg(RULE))
        .child(glyph(
            icon::SCREEN,
            move || if selected() { WARM } else { MUTED },
        ))
        .child(label(name).flex_1().min_w_0().text_size(px(12.)))
        .child(hint(move || if selected() { "已选" } else { "选择" }))
    };
    view().gap_2()
        .child(heading("录制的显示器"))
        .child(option("跟随主屏幕".into(), None))
        .child(dynamic(move || {
            ui.screens.with(|screens| screens.options()
                .map(|(index, target)| option(target.label, Some((index, target.id))))
                .collect::<Vec<_>>())
        }))
        .child(dynamic(move || ui.screens.with(|screens| f.monitor_issue(screens))
            .map(|reason| hint(reason).text_color(WARN))))
        .child(hint("每次会话只录制一块屏幕，快捷框跟随它。插拔后编号可能改变，开始前请核对。切换需重启会话。断开目标屏幕或改变真实操作坐标会结束会话。"))
}

fn devices(ui: Ui) -> View {
    let f = ui.settings;
    let d = f.draft;
    let source = |name, screen| {
        choice(
            name,
            move || d.get().screen == screen,
            move || d.update(|s| s.screen = screen),
        )
        .accessibility_label(name)
    };
    view()
        .gap_3()
        .child(
            group()
                .child(
                    view()
                        .element_ref(&f.screen_choice.block)
                        .gap_1()
                        .child(
                            row()
                                .child(
                                    view()
                                        .gap_1()
                                        .flex_1()
                                        .min_w_0()
                                        .child(label("画面来源"))
                                        .child(hint(move || {
                                            d.with(|s| match s.screen {
                                                Screen::Synthetic => "测试画面不会录制你的桌面。",
                                                Screen::Native => "会话开始后将录制所选屏幕。",
                                            })
                                        })),
                                )
                                .child(
                                    trough().child(source("测试画面", Screen::Synthetic)).child(
                                        source("真实屏幕", Screen::Native)
                                            .element_ref(&f.screen_choice.control),
                                    ),
                                ),
                        )
                        .child(when(
                            move || d.with(Draft::needs_real_screen),
                            move || {
                                row()
                                    .child(
                                        hint("真实操作需要真实屏幕。请切换画面来源或改为演练。")
                                            .flex_1()
                                            .min_w_0()
                                            .text_color(WARN)
                                            .accessibility_live_region(|| {
                                                nsh_core::LiveRegion::Polite
                                            }),
                                    )
                                    .child(
                                        control("改为演练", move || {
                                            d.update(|s| s.live = false)
                                        })
                                        .accessibility_label("改为演练"),
                                    )
                            },
                        )),
                )
                .child(when(
                    move || d.get().screen == Screen::Native,
                    move || {
                        if cfg!(target_os = "macos") {
                            display_picker(ui)
                        } else {
                            view().child(hint("默认使用主屏幕，可在配置文件中指定显示器。"))
                        }
                    },
                )),
        )
        .child(heading("声音"))
        .child(
            group()
                .child(toggle(
                    "麦克风",
                    "用语音下达指令。可在「模型」中选择听写方式。",
                    move || d.get().mic,
                    move |v| d.update(|s| s.mic = v),
                ))
                .child(when(
                    move || f.audio_file.get(),
                    || {
                        hint("配置文件已指定音频文件，优先使用文件，麦克风不会开启。")
                            .text_color(WARN)
                    },
                ))
                .child(rule())
                .child(toggle(
                    "扬声器",
                    if cfg!(target_os = "macos") {
                        "播放模型语音。直连时，Mac 会朗读语音提问的回答，键入时保持安静。"
                    } else {
                        "播放模型的语音。"
                    },
                    move || d.get().speaker,
                    move |v| d.update(|s| s.speaker = v),
                ))
                .child(rule())
                .child(toggle(
                    "说话打断模型",
                    "检测到你开口时，打断当前操作或回答，听取新指令。",
                    move || d.get().barge_in,
                    move |v| d.update(|s| s.barge_in = v),
                )),
        )
}

fn warning(f: Form, ask: Warning, message: &'static str, yes: &'static str) -> impl IntoElement {
    when(
        move || f.warning.get() == Some(ask),
        move || {
            view().gap_2().child(label(message).text_color(WARN)).child(
                row()
                    .child(control("取消", move || f.warning.set(None)))
                    .child(primary(yes, move || {
                        if f.warning.get() != Some(ask) {
                            return;
                        }
                        f.draft.update(|s| match ask {
                            Warning::Live => s.live = s.screen == Screen::Native,
                            Warning::KillSwitch => s.kill_switch = false,
                        });
                        f.warning.set(None);
                    })),
            )
        },
    )
}

fn control_page(f: Form) -> View {
    let d = f.draft;
    let select_screen = move || {
        f.warning.set(None);
        f.page.set(Page::Devices);
        f.focus(f.screen_choice);
    };
    view().gap_3()
        .child(permissions::wayland().then(|| label(permissions::WAYLAND).text_color(WARN)))
        .child(group()
            .child(line("操作模式", "", trough()
                .child(choice("演练", move || !d.get().live, move || {
                    f.warning.set(None);
                    d.update(|s| s.live = false);
                }))
                .child(choice("真实操作", move || d.get().live, move || {
                    if d.with(|s| s.screen != Screen::Native) {
                        select_screen();
                    } else if !d.with(|s| s.live) {
                        f.warning.set(Some(Warning::Live));
                    }
                }).accessibility_label("真实操作").disabled(permissions::wayland()))))
            .child(when(move || d.with(|s| s.screen != Screen::Native), move || {
                row().child(hint("真实操作需要真实屏幕。").flex_1().text_color(WARN))
                    .child(control("选择真实屏幕", select_screen).accessibility_label("选择真实屏幕"))
            }))
            .child(dynamic(move || if d.get().live {
                label("模型可以控制电脑，每次开始会话仍需确认。").text_color(WARN)
            } else { hint(DRY) }))
            .child(when(move || (d.with(|s| s.live) || f.warning.get() == Some(Warning::Live))
                && d.with(|s| s.early_scroll && s.offers_early_scroll() && !s.has_instructions()),
                || hint(format!("已开启提前滚动。{}", crate::session::EARLY_SCROLL_NOTICE)).text_color(WARN)))
            .child(when(move || (d.with(|s| s.live) || f.warning.get() == Some(Warning::Live))
                && d.with(|s| s.early_navigation && s.offers_early_scroll() && !s.has_instructions()),
                || hint(format!("已开启提前导航。{}", crate::session::EARLY_NAVIGATION_NOTICE)).text_color(WARN)))
            .child(warning(f, Warning::Live, "模型能点击、打字、用终端修改文件或关闭程序。窗口保护只能拦截直接操作本 App 的动作。确定开启吗？", "确认开启真实操作")))
        .child(group()
            .child(line("模型使用的鼠标", "独立指针不可用时会改用你的鼠标。", trough()
                .child(choice("独立指针", move || d.get().mouse == Mouse::Virtual, move || d.update(|s| s.mouse = Mouse::Virtual)))
                .child(choice("我的鼠标", move || d.get().mouse == Mouse::Real, move || d.update(|s| s.mouse = Mouse::Real)))))
            .child(rule())
            .child(toggle("紧急停手", "在真实屏幕上按 Esc 停手，刚打过字时连按两次。", move || d.get().kill_switch,
                move |v| if v { d.update(|s| s.kill_switch = true); } else { f.warning.set(Some(Warning::KillSwitch)); }))
            .child(warning(f, Warning::KillSwitch, "关闭后不能再按 Esc 紧急停手，模型使用你的鼠标时也不能靠移动鼠标叫停。", "确认关闭紧急停手"))
            .child(when(move || !d.get().kill_switch, || hint("紧急停手已关闭，请用 App 中的「停手」。").text_color(WARN))))
}

#[cfg(target_os = "macos")]
fn permission_guidance(blocked: bool, retry: bool) -> Option<&'static str> {
    blocked.then_some(if retry {
        "授权后回到任务，点『重新检查并继续』。若客户端仍缺少权限，请保留进度并重新开始。"
    } else {
        "请先允许本次会话需要的项目，再重新开始会话。"
    })
}

#[cfg(target_os = "macos")]
fn relaunch_control(ui: Ui, message: impl Fn() -> &'static str + Copy + 'static) -> View {
    use crate::session::Editor;
    let f = ui.settings;
    let confirm = signal(false);
    let blocked = move || {
        f.has_draft_edits()
            || f.busy.get()
            || ui.composing()
            || ui.ending.get()
            || ui.confirm.get().is_some()
    };
    let has_drafts = move || {
        [Editor::Main, Editor::Quick]
            .iter()
            .any(|&editor| ui.draft(editor).with(|s| !s.is_empty()))
    };
    view().child(dynamic(move || {
        if confirm.get() {
            row()
                .gap(px(6.))
                .child(
                    hint("重启将关闭会话，清空记录和未发送的草稿。")
                        .text_color(WARN)
                        .min_w_0()
                        .flex_1(),
                )
                .child(
                    control("确认重启 App", move || {
                        if !blocked() {
                            ui.relaunch();
                        }
                    })
                    .accessibility_label("确认重启 App")
                    .disabled(blocked),
                )
                .child(control("取消", move || confirm.set(false)).accessibility_label("取消重启"))
        } else {
            row().child(hint(message).min_w_0().flex_1()).child(
                control("重启 App", move || {
                    if blocked() {
                        return;
                    }
                    if ui.controls.get().running
                        || has_drafts()
                        || ui
                            .state
                            .with(|s| !s.actions.is_empty() || !s.conversation.is_empty())
                    {
                        confirm.set(true);
                    } else {
                        ui.relaunch();
                    }
                })
                .accessibility_label("重启 App")
                .disabled(blocked),
            )
        }
    }))
}

#[cfg(target_os = "macos")]
fn permission_page(ui: Ui) -> View {
    use kotodama_app_core::Permission;
    use permissions::mac;
    use std::time::Duration;

    let f = ui.settings;
    let access = signal(mac::status());
    let screen_before = access.get_untracked().screen;
    set_interval(Duration::from_secs(1), move || access.set(mac::status()));
    let mut items = view()
        .gap_3()
        .child(
            row()
                .child(
                    hint("请为 Kotodama 授权，客户端会继承这些权限。")
                        .min_w_0()
                        .flex_1(),
                )
                .child(when(
                    move || ui.blocked.get() && ui.controls.get().running,
                    move || {
                        control("返回任务", move || crate::show_main(ui))
                            .accessibility_label("返回任务")
                    },
                )),
        )
        .child(dynamic(move || {
            permission_guidance(ui.blocked.get(), ui.offers_retry())
                .map(|message| hint(message).text_color(WARN))
        }));
    for (kind, name, pane, help) in [
        (
            Permission::Screen,
            "屏幕录制",
            "ScreenCapture",
            "把真实屏幕画面发送给模型。",
        ),
        (
            Permission::Accessibility,
            "辅助功能",
            "Accessibility",
            "允许模型操作鼠标和键盘。",
        ),
        (
            Permission::Microphone,
            "麦克风",
            "Microphone",
            "用于本机听写或将音频发给配置的语音服务。",
        ),
    ] {
        let granted = move || {
            access.with(|p| match kind {
                Permission::Screen => p.screen,
                Permission::Accessibility => p.accessibility,
                Permission::Microphone => p.microphone,
            }) == Some(true)
        };
        let needed = move || {
            if ui.blocked.get() && ui.controls.get().running {
                let active = ui.running_safety.get();
                return match kind {
                    Permission::Screen => active.screen,
                    Permission::Accessibility => ui.mode() == kotodama_app_core::Mode::Live,
                    Permission::Microphone => active.mic,
                };
            }
            f.draft.with(|s| match kind {
                Permission::Screen => s.screen == Screen::Native,
                Permission::Accessibility => s.live,
                Permission::Microphone => s.mic && !f.audio_file.get(),
            })
        };
        items = items.child(group()
            .child(row().child(heading(name)).child(label(move || if granted() { "已允许" } else { "未允许" })
                .text_color(move || if granted() { WARM } else if needed() { WARN } else { MUTED }))
                .child(when(move || !needed(), || hint("暂不需要")))
                .child(view().flex_1())
                .child(control("申请", move || {
                    spawn(async move {
                        let result = run_on_main_thread(move || mac::request(kind)).await;
                        match result {
                            Ok(Ok(())) => access.set(mac::status()),
                            Ok(Err(e)) => f.message.set(Some(e.into())),
                            Err(_) => f.message.set(Some(format!("无法申请{name}权限"))),
                        }
                    });
                }).accessibility_label(format!("申请{name}")).disabled(granted))
                .child(control("系统设置", move || {
                    spawn(async move {
                        if !open_url(format!("x-apple.systempreferences:com.apple.preference.security?Privacy_{pane}")).await {
                            f.message.set(Some(format!("请在系统设置的「隐私与安全性」中允许{name}")));
                        }
                    });
                }).accessibility_label(format!("打开{name}设置"))))
            .child(hint(help)));
    }
    items.child(relaunch_control(ui, move || {
        if screen_before == Some(false) && access.get().screen == Some(true) {
            "屏幕录制已允许，请重启 App 使权限生效。"
        } else {
            "更改屏幕录制权限后，可能需要重启 App。"
        }
    }))
}

#[cfg(not(target_os = "macos"))]
fn permission_page(_: Ui) -> View {
    group()
        .child(label("本系统无需在 App 中申请权限。"))
        .child(permissions::wayland().then(|| label(permissions::WAYLAND).text_color(WARN)))
}

fn open(f: Form, path: PathBuf, reveal: bool) {
    if !path.exists() && f.broken.get().is_none() {
        let result = f
            .files
            .with(|files| files.as_mut().unwrap().shared.save(&[]));
        if let Err(e) = result {
            f.message.set(Some(describe(&e)));
            return;
        }
    }
    spawn(async move {
        let result = if reveal {
            reveal_path(path).await
        } else {
            open_path(path).await
        };
        if let Err(e) = result {
            f.message.set(Some(format!("无法打开文件 · {e}")));
        }
    });
}

fn workspace_controls(ui: Ui) -> View {
    let f = ui.settings;
    group()
        .child(row().child(heading("工作区工具").flex_1())
            .child(control("选择文件夹", move || {
                spawn(async move {
                    match file_dialog().title("选择本次会话的工作区").button_label("选择工作区").open_folder().await {
                        Ok(Some(path)) => match kotodama_app_core::WorkspaceFolder::select(&path) {
                            Ok(folder) => {
                                ui.workspace.set(Some(folder));
                                f.message.set(None);
                            }
                            Err(e) => f.message.set(Some(e.into())),
                        },
                        Ok(None) => (),
                        Err(_) => f.message.set(Some("无法选择工作区文件夹。".into())),
                    }
                });
            })))
        .child(hint("仅下次直连会话可搜索和读取所选目录，文件内容可能发送给当前模型。需开启真实操作并关闭教学模式。"))
        .child(dynamic(move || ui.workspace.get().map(|folder| {
            view().gap_2()
                .child(row().child(label(folder.root().display().to_string()).flex_1().selectable(true))
                    .child(control("移除工作区", move || ui.workspace.set(None))))
                .child(toggle("允许申请写入", "每次写入和编辑都需你确认。", move || ui.workspace.get().is_some_and(|w| w.write),
                    move |write| ui.workspace.update(|w| { if let Some(w) = w { w.write = write; } })))
        })))
}

fn advanced(ui: Ui) -> View {
    let f = ui.settings;
    let path = ui.config.get();
    view()
        .gap_3()
        .child(workspace_controls(ui))
        .child(picture::controls(f.draft))
        .child(
            group()
                .child(heading("配置文件"))
                .child(label(path.display().to_string()).selectable(true))
                .child(
                    row()
                        .child(control("打开配置文件", move || {
                            open(f, ui.config.get(), false)
                        }))
                        .child(control("在文件夹中显示", move || {
                            open(f, ui.config.get(), true)
                        }))
                        .child(control("重新加载", move || f.load(ui, true))
                            .accessibility_label("重新加载配置文件")),
                )
                .child(hint(
                    "自定义帧率、画质和局部截图参数可在配置文件中调整。快捷键和启动选项保存在同目录的 app.toml。",
                )),
        )
        .child(
            group()
                .child(
                    row()
                        .child(heading(concat!("Kotodama ", env!("CARGO_PKG_VERSION"))).flex_1())
                        .child(control("退出 Kotodama", move || ui.quit())),
                )
                .child(hint(move || {
                    let s = ui.state.get();
                    format!(
                        "客户端 {}　网关 {}　通信协议 v{}",
                        s.client_version.as_deref().unwrap_or("未启动"),
                        s.gateway_version.as_deref().unwrap_or("未启动"),
                        kotodama_proto::app::VERSION
                    )
                })),
        )
        .child(
            group().child(row()
                .child(heading("会话日志").flex_1())
                .child(control("查看日志", move || crate::show_record(ui, crate::words::Page::Logs))))
            .child(
                label(move || {
                    let s = ui.state.get();
                    if s.logs.is_empty() {
                        "还没有日志".into()
                    } else {
                        s.logs.iter().cloned().collect::<Vec<_>>().join("\n")
                    }
                })
                .text_size(px(12.))
                .selectable(true),
            ),
        )
}

fn preset_conflict(f: Form, voice: bool) -> View {
    let apply = if voice {
        "填入语音演练"
    } else {
        "填入键盘演练"
    };
    group()
        .child(heading("有未保存的设置"))
        .child(label(if voice {
            "语音演练会改用本机 Magpie、真实屏幕和自动灵动岛，开启麦克风、扬声器、中文听写和说话打断。"
        } else {
            "键盘演练会改用本机 Magpie、真实屏幕和自动灵动岛，关闭麦克风、扬声器和听写，开启说话打断。"
        }))
        .child(hint("将替换草稿中对应的设置，并关闭真实操作、预取、提前滚动、提前导航和画面回顾。其他修改保留。填入后不会自动保存或启动。"))
        .child(row().flex_wrap().justify_end()
            .child(control("保留当前草稿", move || f.pending_preset.set(None))
                .accessibility_label("保留当前草稿"))
            .child(primary(apply, move || f.accept_preset(voice))
                .accessibility_label(apply).disabled(move || f.busy.get())))
}

// Keep this above the footer, visible even when the dictation control is
// scrolled to the bottom of the model page. Never affect a running session.
fn text_only_mic(f: Form) -> impl IntoElement {
    let warn = move || !f.audio_file.get() && f.draft.with(|s| s.mic && s.text_only());
    when(
        move || {
            warn()
                && f.pending_preset.get().is_none()
                && !f.review_here.get()
                && f.broken.get().is_none()
        },
        move || {
            row()
                .child(
                    hint("当前仅支持文字，下次会话仍会开麦。")
                        .flex_1()
                        .min_w_0()
                        .text_color(WARN)
                        .accessibility_live_region(|| nsh_core::LiveRegion::Polite),
                )
                .child(
                    control("关闭麦克风", move || {
                        if warn() && !f.busy.get() {
                            f.draft.update(|s| s.mic = false);
                        }
                    })
                    .accessibility_label("关闭麦克风")
                    .disabled(move || f.busy.get()),
                )
        },
    )
}

pub fn window(ui: Ui) -> View {
    let f = ui.settings;
    provide_context(SettingsComposition(f.composing));
    effect(move || {
        f.page.get();
        f.composing.set(false);
    });
    on_key("mod+s", move |_| f.save(ui));
    on_key("escape", move |_| {
        f.warning.set(None);
        f.pending_preset.set(None);
        f.cancel_review(ui);
    });
    desktop::current_window().on_focus_change(move |focused| {
        if focused && f.page.get() == Page::General {
            f.read_login();
        }
    });
    let mut nav = view()
        .w(px(168.))
        .h_full()
        .px(px(10.))
        .pt(px(BAR))
        .gap(px(2.))
        .bg(FILL.opacity(0.55))
        .border_r_1()
        .border_color(RULE)
        .window_drag(true);
    for (page, path, title) in [
        (Page::General, icon::GEAR, "通用"),
        (Page::Model, icon::SPARK, "模型"),
        (Page::Collaboration, collaboration::ICON, "协作偏好"),
        (Page::Devices, icon::SCREEN, "屏幕与声音"),
        (Page::Control, icon::POINTER, "控制与安全"),
        (Page::Permissions, icon::LOCK, "权限"),
        (Page::Advanced, icon::FILE, "高级"),
    ] {
        let selected = move || f.page.get() == page;
        nav = nav.child(
            press(move || {
                f.cancel_review(ui);
                f.warning.set(None);
                f.pending_preset.set(None);
                f.page.set(page);
            })
            .accessibility_label(title)
            .selected(selected)
            .justify_start()
            .gap(px(9.))
            .h(px(34.))
            .px(px(10.))
            .rounded(px(9.))
            .bg(move || if selected() { PAPER } else { PAPER.opacity(0.) })
            .child(glyph(path, move || if selected() { WARM } else { MUTED }))
            .child(
                label(title)
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(move || if selected() { INK } else { MUTED }),
            ),
        );
    }
    let title = move || match f.page.get() {
        Page::General => "通用",
        Page::Model => "模型",
        Page::Collaboration => "协作偏好",
        Page::Devices => "屏幕与声音",
        Page::Control => "控制与安全",
        Page::Permissions => "权限",
        Page::Advanced => "高级",
    };
    let body = view()
        .flex_1()
        .min_w_0()
        .px(px(20.))
        .pb(px(16.))
        .gap(px(12.))
        .child(
            row().h(px(BAR)).window_drag(true).child(
                label(title)
                    .text_size(px(17.))
                    .font_weight(FontWeight::SEMIBOLD),
            ),
        )
        .child(when(
            move || ui.unsafe_all(),
            || label(UNSAFE).text_color(WARN),
        ))
        .child(dynamic(move || {
            let page = f.page.get();
            let broken = f.broken.get();
            let content = if f.review_here.get()
                && let Some(request) = ui.confirm.get()
            {
                preset_review(ui, request)
            } else if let Some((app, reason)) = broken {
                let mut file = ui.config.get();
                if app {
                    file.set_file_name("app.toml");
                }
                group()
                    .child(label(file.display().to_string()).selectable(true))
                    .child(label(reason).text_color(WARN))
                    .child(
                        row()
                            .child(control("打开配置文件", move || {
                                open(f, file.clone(), false)
                            }))
                            .child(control("重新加载", move || f.load(ui, true))),
                    )
            } else if let Some(voice) = f.pending_preset.get() {
                preset_conflict(f, voice)
            } else {
                match page {
                    Page::General => general(ui),
                    Page::Model => model::page(f),
                    Page::Collaboration => collaboration::page(f),
                    Page::Devices => devices(ui),
                    Page::Control => control_page(f),
                    Page::Permissions => permission_page(ui),
                    Page::Advanced => advanced(ui),
                }
            };
            scroll().flex_1().min_h_0().focusable(true).child(content)
        }))
        .child(text_only_mic(f))
        .child(dynamic(move || {
            f.message.get().map(|m| {
                row()
                    .child(label(m).text_color(WARN).flex_1())
                    .child(control("重新加载", move || f.load(ui, true)))
            })
        }))
        .child(when(
            move || {
                f.pending_preset.get().is_none()
                    && (f.has_draft_edits()
                        || f.busy.get()
                        || ui.restart_needed.get()
                        || offers_start(ui))
            },
            move || footer(ui),
        ));
    view().flex_1().flex_row().bg(BACK).child(nav).child(body)
}

fn offers_start(ui: Ui) -> bool {
    cfg!(target_os = "macos")
        && !ui.settings.review_here.get()
        && matches!(
            ui.settings.page.get(),
            Page::Model | Page::Devices | Page::Permissions
        )
        && !ui.controls.get().running
        && ui.settings.broken.get().is_none()
}

fn footer(ui: Ui) -> View {
    let f = ui.settings;
    row()
        .flex_wrap()
        .child(when(
            move || ui.restart_needed.get(),
            move || {
                crate::views::restart_control(ui, move || f.dirty() || f.busy.get())
                    .min_w(px(213.))
                    .max_w(px(350.))
            },
        ))
        .child(view().flex_1())
        .child(when(
            move || f.has_draft_edits() && !f.review_here.get(),
            move || {
                control(
                    move || {
                        if f.dirty() {
                            "还原"
                        } else {
                            "还原未保存的模型草稿"
                        }
                    },
                    move || {
                        f.draft.set(f.saved.get());
                        f.monitor_choice.set(None);
                        f.key_error.set(None);
                        f.voice_error.set(None);
                        f.warning.set(None);
                        f.message.set(None);
                    },
                )
                .disabled(move || f.busy.get())
            },
        ))
        .child(when(
            move || f.dirty(),
            move || primary("保存", move || f.save(ui)).disabled(move || !f.can_save()),
        ))
        .child(when(
            move || offers_start(ui),
            move || {
                let title = computed(move || {
                    if f.dirty() {
                        "保存并开始"
                    } else if ui.confirm.get().is_some() {
                        "返回确认"
                    } else if ui.blocked.get() {
                        "重新检查并开始"
                    } else if ui.safety.get().voice_entry() == crate::session::VoiceEntry::Speak {
                        "开始说话"
                    } else if ui.safety.with(|s| s.audio_file || s.mic) {
                        "开始会话"
                    } else {
                        "开始键盘会话"
                    }
                });
                dynamic(move || {
                    let shown = title.get();
                    primary(shown, move || {
                        if shown != title.get() {
                            return;
                        }
                        if f.dirty() {
                            f.save_and_open(ui, true);
                        } else {
                            f.open_session(ui);
                        }
                    })
                    .accessibility_label(shown)
                    .disabled(move || {
                        ui.ending.get()
                            || f.busy.get()
                            || f.composing.get()
                            || f.warning.get().is_some()
                    })
                })
            },
        ))
}
