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

fn toggle(
    title: &'static str,
    help: &'static str,
    checked: impl Fn() -> bool + 'static,
    set: impl Fn(bool) + 'static,
) -> View {
    line(
        title,
        help,
        switch()
            .accessibility_label(title)
            .checked(checked)
            .on_change(move |yes: &bool| set(*yes))
            .track_class("w-9 h-5 p-0.5 rounded-full bg-neutral-300 dark:bg-neutral-600 checked:bg-[#df8038]")
            .thumb_class("w-4 h-4 rounded-full bg-white shadow-sm checked:translate-x-4")
            .rounded_full()
            .focus_visible(|s| s.outline(px(2.)).outline_color(WARM)),
    )
}

fn rule() -> View {
    view().h(px(1.)).bg(RULE)
}

fn field(
    title: &'static str,
    value: impl Fn() -> String + 'static,
    change: impl Fn(String) + 'static,
) -> nsh_base::Input {
    input()
        .label(title)
        .value(value)
        .on_change(move |v: &str| change(v.to_owned()))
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

fn general(f: Form) -> View {
    let d = f.draft;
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
                        .child(label("快捷输入"))
                        .child(view().flex_1().child(field(
                            "快捷键",
                            move || d.get().hotkey,
                            move |key| {
                                f.key_error.set(None);
                                d.update(|s| s.hotkey = key);
                            },
                        ))),
                )
                .child(dynamic(move || match f.key_error.get() {
                    Some(e) => hint(e).text_color(WARN),
                    None => hint("例如 Ctrl+Alt+K。留空可关闭快捷键，保存后立即生效。"),
                }))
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

fn devices(f: Form) -> View {
    let d = f.draft;
    let source = |name, screen| {
        choice(
            name,
            move || d.get().screen == screen,
            move || d.update(|s| s.screen = screen),
        )
    };
    let audio_file = f.audio_file();
    view()
        .gap_3()
        .child(
            group()
                .child(line(
                    "画面来源",
                    "测试画面不会录制你的桌面。",
                    trough()
                        .child(source("测试画面", Screen::Synthetic))
                        .child(source("真实屏幕", Screen::Native)),
                ))
                .child(when(
                    move || d.get().screen == Screen::Native,
                    || hint("默认使用主屏幕，可在配置文件中指定显示器。"),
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
                .child(audio_file.then(|| {
                    hint("配置文件已指定音频文件，优先使用文件，麦克风不会开启。").text_color(WARN)
                }))
                .child(rule())
                .child(toggle(
                    "扬声器",
                    "播放模型的语音。",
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
                        f.draft.update(|s| match ask {
                            Warning::Live => s.live = true,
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
    view().gap_3()
        .child(permissions::wayland().then(|| label(permissions::WAYLAND).text_color(WARN)))
        .child(group()
            .child(line("操作模式", "", trough()
                .child(choice("演练", move || !d.get().live, move || {
                    f.warning.set(None);
                    d.update(|s| s.live = false);
                }))
                .child(choice("真实操作", move || d.get().live, move || {
                    if !d.get().live { f.warning.set(Some(Warning::Live)); }
                }).disabled(permissions::wayland()))))
            .child(dynamic(move || if d.get().live {
                label("模型可以控制电脑，每次开始会话仍需确认。").text_color(WARN)
            } else { hint(DRY) }))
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
fn permission_page(ui: Ui) -> View {
    use kotodama_app_core::Permission;
    use permissions::mac;
    use std::time::Duration;

    let f = ui.settings;
    let access = signal(mac::status());
    let screen_before = access.get_untracked().screen;
    set_interval(Duration::from_secs(1), move || access.set(mac::status()));
    let audio_file = f.audio_file();
    let mut items = view()
        .gap_3()
        .child(hint("请为 Kotodama 授权，客户端会继承这些权限。"))
        .child(when(
            move || ui.blocked.get(),
            || hint("请先允许本次会话需要的项目，再重新开始会话。").text_color(WARN),
        ));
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
            "让模型听到你的声音。",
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
            f.draft.with(|s| match kind {
                Permission::Screen => s.screen == Screen::Native,
                Permission::Accessibility => s.live,
                Permission::Microphone => s.mic && !audio_file,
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
    items.child(
        row()
            .child(
                label(move || {
                    if screen_before == Some(false) && access.get().screen == Some(true) {
                        "屏幕录制已允许，请重启 App 使权限生效。"
                    } else {
                        "更改屏幕录制权限后，可能需要重启 App。"
                    }
                })
                .text_color(MUTED)
                .flex_1(),
            )
            .child(
                control("重启 App", move || ui.relaunch())
                    .disabled(move || f.dirty() || f.busy.get()),
            ),
    )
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

fn advanced(ui: Ui) -> View {
    let f = ui.settings;
    let path = ui.config.get();
    view()
        .gap_3()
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
                        .child(control("重新加载", move || f.load(ui, true))),
                )
                .child(hint(
                    "帧率、回声抑制等参数可在文件中调整。快捷键和启动选项保存在同目录的 app.toml。",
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
            group().child(heading("会话日志")).child(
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

pub fn window(ui: Ui) -> View {
    let f = ui.settings;
    on_key("mod+s", move |_| f.save(ui));
    on_key("escape", move |_| f.warning.set(None));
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
                f.warning.set(None);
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
            let content = if let Some((app, reason)) = broken {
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
            } else {
                match page {
                    Page::General => general(f),
                    Page::Model => model::page(f),
                    Page::Collaboration => collaboration::page(f),
                    Page::Devices => devices(f),
                    Page::Control => control_page(f),
                    Page::Permissions => permission_page(ui),
                    Page::Advanced => advanced(ui),
                }
            };
            scroll().flex_1().min_h_0().focusable(true).child(content)
        }))
        .child(dynamic(move || {
            f.message.get().map(|m| {
                row()
                    .child(label(m).text_color(WARN).flex_1())
                    .child(control("重新加载", move || f.load(ui, true)))
            })
        }))
        .child(when(
            move || f.dirty() || f.busy.get() || ui.restart_needed.get(),
            move || footer(ui),
        ));
    view().flex_1().flex_row().bg(BACK).child(nav).child(body)
}

fn footer(ui: Ui) -> View {
    let f = ui.settings;
    row()
        .flex_wrap()
        .child(when(
            move || ui.restart_needed.get(),
            move || {
                row().child(hint("重启会话后生效")).child(
                    control("重启会话", move || ui.restart())
                        .disabled(move || ui.ending.get() || f.dirty() || f.busy.get()),
                )
            },
        ))
        .child(view().flex_1())
        .child(when(
            move || f.dirty(),
            move || {
                control("还原", move || {
                    f.draft.set(f.saved.get());
                    f.key_error.set(None);
                    f.warning.set(None);
                    f.message.set(None);
                })
                .disabled(move || f.busy.get())
            },
        ))
        .child(primary("保存", move || f.save(ui)).disabled(move || !f.can_save()))
}
