//! Kotodama's desktop windows.

#[cfg(target_os = "macos")]
mod macos;
mod permissions;
mod screens;
mod session;
mod settings;
mod views;
#[cfg(windows)]
mod windows;
mod words;

use std::time::Duration;

use kotodama_app_core::{Dock, State, Status, Turn};
use nsh_core::desktop::{
    Display, QuitMode, QuitRequestOptions, SizeToContent, TitleBarOptions, TitleBarStyle,
    WindowAttributes, WindowFrame, WindowKind, WindowPosition,
};
use nsh_core::element::ImageSrc;
use nsh_core::element::desktop::{self, MenuItem, open_window, tray, window as app_window};
use nsh_core::prelude::*;

use session::{Editor, Ui};

/// Of the input box and of the main window at least.
const WIDTH: f32 = 380.0;
const LEAST: (f32, f32) = (420.0, 560.0);

/// The model should not see our windows. But then nobody does who sits at a remote desktop.
fn capture(visible: bool) -> WindowAttributes {
    let mut a = WindowAttributes::default();
    a.capture = Some(visible);
    a
}

/// The windows draw their own title bar on macOS. Elsewhere the system's has the buttons.
fn frame(least: (f32, f32)) -> WindowAttributes {
    let mut a = WindowAttributes::default();
    a.min_size = Some(Some(size(px(least.0), px(least.1))));
    if cfg!(target_os = "macos") {
        let mut bar = TitleBarOptions::default();
        bar.style = TitleBarStyle::Hidden;
        bar.height = Some(px(views::BAR));
        a.title_bar = Some(bar);
    }
    a
}

fn show_record(ui: Ui, page: words::Page) {
    ui.visit(page);
    show_main(ui);
}

fn show_main(ui: Ui) {
    let [w, h] = ui.prefs.get().window_size.unwrap_or([480, 680]);
    // open_window focuses an existing window with this id, even if minimized.
    open_window(
        app_window()
            .id("record")
            .title("对话记录")
            .default_size(size(px((w as f32).max(LEAST.0)), px(h.max(560) as f32)))
            .attributes(frame(LEAST))
            .attributes(move || capture(ui.visible.get()))
            .on_open_change(move |_| {
                if ui.confirm.get().is_some_and(|c| c.editor() == Editor::Main) {
                    ui.confirm.set(None);
                }
            })
            .content(move || views::main(ui)),
    );
}

fn quick_width(screen: &Display) -> Points {
    screen.visible_bounds.size.width.min(px(WIDTH))
}

fn below_island(screen: &Display, dock: Dock, height: Option<u32>) -> Point<Points> {
    // Match the overlay's 12-point edge inset, but leave the system Dock
    // or taskbar visible. The center anchor is relative to the full screen.
    let width = quick_width(screen);
    let visible = screen.visible_bounds;
    let room = visible.size.width - width;
    let inset = px(12.).min(room / 2.);
    let left = visible.origin.x + inset;
    let right = visible.origin.x + room - inset;
    let x = match dock {
        Dock::Left => left,
        Dock::Center => (screen.bounds.origin.x + (screen.bounds.size.width - width) / 2.)
            .max(left)
            .min(right),
        Dock::Right => right,
    };
    let top = screen
        .cutouts
        .iter()
        .fold(screen.visible_bounds.origin.y, |y, notch| {
            y.max(notch.origin.y + notch.size.height)
        });
    // The client measures captions and questions with the overlay's fonts.
    // Legacy clients report the dock only. Keep the editor reachable even
    // when a very tall approval is shown on a small display.
    let margin = if top > screen.bounds.origin.y {
        6.0
    } else {
        5.0
    };
    let clearance = height.unwrap_or(24).max(24) as f32;
    let limit = (visible.origin.y + visible.size.height - px(162.)).max(top);
    point(x, (top + px(margin + clearance + 8.)).min(limit))
}

/// Move the existing popup in place, keeping focus, draft, and automatic height.
fn follow_island(ui: Ui) {
    let window = desktop::current_window();
    let dock = computed(move || ui.state.with(|s| (s.dock, s.island_height)));
    let display = computed(move || ui.quick_display());
    effect(move || {
        let (position, height) = dock.get();
        if let Some(screen) = display.get() {
            let at = below_island(&screen, position, height);
            window.set_bounds(WindowFrame {
                x: Some(at.x),
                y: Some(at.y),
                width: Some(quick_width(&screen)),
                ..Default::default()
            });
        }
    });
}

/// The input box, ready to type in.
fn quick(ui: Ui) {
    if ui.settings.review_here.get() && ui.confirm.get().is_some() {
        settings::show(ui, settings::Page::Model);
        return;
    }
    if ui.confirm.get().is_some_and(|c| c.editor() == Editor::Main) {
        show_main(ui);
        return;
    }
    ui.uninvited.set(false);
    match ui.popup.get() {
        Some(window) => window.focus(),
        None => open_quick(ui, true),
    }
}

// NSH 0.11 on macOS subscribes to Carbon's kEventHotKeyPressed only.
// Raw key repeats have a separate event. Keep two quick presses distinct.
fn quick_shortcut(ui: Ui) {
    if cfg!(target_os = "macos") && ui.composing() {
        return;
    }
    if ui.confirm.get().is_some() {
        quick(ui);
    } else if cfg!(target_os = "macos") && !ui.uninvited.get() && ui.popup.with(|w| w.is_some()) {
        ui.close_quick();
    } else {
        let invite = !ui.uninvited.get();
        quick(ui);
        // Never start on login, reopen, an automatic reminder or dismissal.
        if cfg!(target_os = "macos") && invite && ui.popup.get().is_some() {
            ui.keyboard_standby();
        }
    }
}

#[derive(Clone, PartialEq, Debug)]
enum Attention {
    Immediate,
    // A configured island may have failed to open. Give it the first
    // chance, without relying on a platform-specific window probe.
    Review(Option<String>, usize, String),
}

fn attention(s: &State, island: bool, blocked: bool) -> Option<Attention> {
    if s.budget_paused()
        || !s.tools.is_empty()
        || (!blocked
            && (s.status() == Status::Failed
                || s.session_id.is_some() && matches!(s.turn, Turn::NeedsUser | Turn::Failed)))
    {
        return Some(Attention::Immediate);
    }
    let q = s.confirmations.first()?;
    Some(if island {
        Attention::Review(s.session_id.clone(), s.retry, q.action_id.clone())
    } else {
        Attention::Immediate
    })
}

/// A passive prompt never mounts an editor or shows the conversation.
fn ask(ui: Ui) {
    let needed = computed(move || {
        let c = ui.controls.get();
        if ui.ending.get() || (c.running && !c.connected) {
            return None;
        }
        attention(
            &ui.state.get(),
            ui.running_safety.get().island,
            ui.blocked.get(),
        )
    });
    effect(move || {
        let needed = needed.get();
        untracked(|| {
            let Some(request) = needed else {
                if ui.uninvited.get() {
                    ui.close_quick();
                }
                return;
            };
            let delayed = matches!(request, Attention::Review(..));
            let show = move || {
                if ui.popup.get().is_none()
                    && !ui.ending.get()
                    && ui.confirm.get().is_none()
                    && attention(
                        &ui.session.get().snapshot(),
                        ui.running_safety.get().island,
                        ui.blocked.get(),
                    ) == Some(request)
                {
                    ui.uninvited.set(true);
                    open_quick(ui, false);
                }
            };
            if delayed {
                set_timeout(Duration::from_millis(1200), show);
            } else {
                show();
            }
        });
    });
}

fn open_quick(ui: Ui, activate: bool) {
    #[cfg(windows)]
    let restore = windows::return_focus();
    let mut a = WindowAttributes::default();
    a.activate = Some(activate);
    a.transparent = Some(true);
    a.size_to_content = Some(SizeToContent::Height);
    // On macOS a popup is a nonactivating panel. Closing it hands the
    // keyboard back without activating Kotodama or switching Spaces.
    let mut popup = app_window()
        .id("quick")
        .kind(WindowKind::Popup)
        .title("快捷对话")
        .default_size(size(px(WIDTH), px(50.0)))
        .attributes(a)
        .attributes(move || capture(ui.visible.get()))
        .on_open_change(move |_change| {
            #[cfg(windows)]
            restore(_change.reason);
            ui.popup.replace(None);
            if ui
                .confirm
                .get()
                .is_some_and(|c| c.editor() == Editor::Quick)
            {
                ui.confirm.set(None);
            }
        })
        .content(move || {
            follow_island(ui);
            views::quick(ui)
        });
    if let Some(screen) = ui.quick_display() {
        popup = popup
            .display(screen.id)
            .default_size(size(quick_width(&screen), px(50.)))
            .default_position(WindowPosition::At(below_island(
                &screen,
                ui.state.get().dock,
                ui.state.get().island_height,
            )));
    }
    ui.popup.replace(open_window(popup));
}

#[derive(Clone, PartialEq)]
struct TrayState {
    controls: words::Controls,
    mode: &'static str,
    capture: Option<&'static str>,
    setup: String,
    activity: &'static str,
    review: bool,
    mic: bool,
    on: bool,
    playback: Option<bool>,
    switch_voice: bool,
    blocked: bool,
    speaking: bool,
    ending: bool,
    unsafe_all: bool,
    visible: bool,
    entry: session::VoiceEntry,
    confirming: bool,
    resume: bool,
    resume_silent: &'static str,
    resume_voice: &'static str,
    pause: bool,
    retry_task: bool,
    can_command: bool,
    retry_start: bool,
    standby: bool,
    typing_key: Option<String>,
    voice_key: Option<String>,
}

fn menu(ui: Ui) {
    let items = computed(move || {
        let s = ui.state.get();
        let setup = ui.active_setup();
        let capture = if !ui.controls.get().connected {
            None
        } else if s.budget_paused() {
            Some("已暂停")
        } else {
            match (setup.screen, ui.has_mic() && s.mic_on) {
                (true, true) => Some("录屏 · 收音"),
                (true, false) => Some("录屏"),
                (false, true) => Some("收音"),
                _ => None,
            }
        };
        TrayState {
            controls: ui.controls.get(),
            mode: ui.mode_label(),
            capture,
            setup: if setup.model.is_empty() {
                "请检查配置".into()
            } else {
                format!("{} · {}", setup.model, setup.source())
            },
            activity: ui.activity(),
            review: s.status() == Status::WaitingForConfirmation,
            mic: ui.has_mic(),
            on: s.mic_on,
            playback: (ui.controls.get().connected && s.speaker_available).then_some(s.speaker_on),
            switch_voice: ui.can_switch_to_voice(),
            blocked: ui.blocked.get(),
            speaking: s.speaking,
            ending: ui.ending.get(),
            unsafe_all: ui.unsafe_all(),
            visible: ui.visible.get(),
            entry: ui.safety.get().voice_entry(),
            confirming: ui.confirm.get().is_some(),
            resume: views::can_resume(ui),
            resume_silent: words::resume_label(&s, false),
            resume_voice: words::resume_label(&s, true),
            pause: ui.offers_pause(),
            retry_task: ui.offers_retry(),
            can_command: ui.can_command(),
            retry_start: ui.can_retry_start(),
            standby: ui.standby_enabled(),
            typing_key: ui.settings.typing_label(),
            voice_key: ui.settings.voice_label(),
        }
    });
    let icon = ImageSrc::svg_markup(
        r##"<svg xmlns="http://www.w3.org/2000/svg" width="22" height="22" viewBox="0 0 22 22"><path stroke="#3481d8" stroke-width="2.4" stroke-linecap="round" d="M3 10v2m4-6v10m4-13v16m4-12v8m4-6v4"/></svg>"##,
    );
    effect(move || {
        let TrayState {
            controls: c,
            mode,
            capture,
            setup,
            mic,
            on,
            playback,
            switch_voice,
            blocked,
            ending,
            unsafe_all,
            visible,
            entry,
            confirming,
            resume,
            activity,
            review,
            resume_silent,
            resume_voice,
            speaking,
            pause,
            retry_task,
            can_command,
            retry_start,
            standby,
            typing_key,
            voice_key,
        } = items.get();
        let status = if ending {
            "结束中"
        } else if c.connected {
            activity
        } else {
            c.status
        };
        let mut entries = vec![MenuItem::new(format!("{status} · {mode}")).disabled(true)];
        entries.push(MenuItem::new(setup).disabled(true));
        if unsafe_all {
            entries.push(MenuItem::new(words::UNSAFE).disabled(true));
        }
        let voice = if switch_voice {
            MenuItem::new("切换到语音…").on_select(move || ui.switch_to_voice())
        } else if !c.running {
            MenuItem::new(entry.label())
                .disabled(ending || confirming)
                .on_select(move || ui.voice_entry(Editor::Quick, entry))
        } else if !mic {
            MenuItem::new("声音设置…")
                .on_select(move || settings::show(ui, settings::Page::Devices))
        } else if c.paused {
            MenuItem::new(resume_voice)
                .disabled(!resume || !mic)
                .on_select(move || {
                    if views::can_resume(ui)
                        && words::resume_label(&ui.state.get(), true) == resume_voice
                    {
                        ui.resume_listening();
                    }
                })
        } else {
            MenuItem::new(if speaking && mic {
                "麦克风 · 正在收音"
            } else {
                "麦克风"
            })
            .checked(on && mic)
            .disabled(!c.connected || !mic || ending)
            .on_select(move || ui.set_mic(!on))
        };
        let keyboard = match (review, typing_key) {
            (true, _) => "查看待确认操作…".to_owned(),
            (false, Some(key)) => format!("快捷对话…  {key}"),
            (false, None) => "快捷对话…".to_owned(),
        };
        entries.extend([
            MenuItem::separator(),
            MenuItem::new(if retry_start {
                "重新开始，保留草稿"
            } else {
                c.session
            })
            .disabled(ending || confirming)
            .on_select(move || {
                if retry_start {
                    ui.retry_start()
                } else if c.running {
                    ui.end()
                } else {
                    ui.start(session::Start::Session(Editor::Quick), false)
                }
            }),
            MenuItem::new(keyboard).on_select(move || quick(ui)),
        ]);
        if let Some(key) = voice_key {
            entries.push(MenuItem::new(format!("全局语音  {key}")).disabled(true));
        }
        if standby {
            entries.push(MenuItem::new("取消一键待命授权").on_select(move || ui.forget_standby()));
        }
        if c.paused {
            entries.push(
                MenuItem::new(resume_silent)
                    .disabled(!resume)
                    .on_select(move || {
                        if views::can_resume(ui)
                            && words::resume_label(&ui.state.get(), false) == resume_silent
                        {
                            ui.continue_budget();
                        }
                    }),
            );
        }
        if pause || retry_task {
            let (label, task) = if pause {
                ("暂停任务，暂时接管", session::QuickCommand::PauseTask)
            } else {
                (
                    if blocked {
                        "重新检查并继续"
                    } else {
                        "继续执行已暂停的任务"
                    },
                    session::QuickCommand::RetryTask,
                )
            };
            entries.push(
                MenuItem::new(label)
                    .disabled(!can_command)
                    .on_select(move || ui.command(task)),
            );
        }
        entries.extend([
            MenuItem::new("停手 · 取消本轮")
                .disabled(!c.connected || ending)
                .on_select(move || ui.stop()),
            voice,
        ]);
        if let Some(playing) = playback {
            entries.push(
                MenuItem::new("扬声器")
                    .checked(playing)
                    .disabled(ending)
                    .on_select(move || ui.speaker(!playing)),
            );
        }
        if c.connected {
            entries.push(
                MenuItem::new("清除标注")
                    .disabled(!can_command)
                    .on_select(move || ui.command(session::QuickCommand::Clear)),
            );
        }
        entries.extend([
            MenuItem::separator(),
            MenuItem::new("对话记录…").on_select(move || show_record(ui, words::Page::Talk)),
            MenuItem::new("动作记录…").on_select(move || show_record(ui, words::Page::Actions)),
            MenuItem::new("设置…").on_select(move || settings::show(ui, settings::Page::General)),
            // In the menu, because whoever needs it cannot see the settings.
            MenuItem::new("在截图和远程桌面中显示窗口")
                .checked(visible)
                .on_select(move || ui.settings.show_in_capture(ui, !visible)),
            MenuItem::separator(),
            MenuItem::new("退出").on_select(move || ui.quit()),
        ]);
        // A closed popup should not hide active capture. Only device state
        // belongs in the menu bar, never a draft, transcript or target name.
        let tooltip = capture.map_or_else(
            || "Kotodama".to_owned(),
            |name| format!("Kotodama · {name}"),
        );
        let title = capture
            .filter(|_| cfg!(target_os = "macos"))
            .map(nsh_core::desktop::TrayTitleRun::new);
        desktop::set_tray(
            tray()
                .icon(icon.clone())
                .tooltip(tooltip)
                .title(title)
                .menu(entries),
        );
    });
}

#[native_module("kotodama/native")]
fn native(registry: &mut Registry) {
    registry.register::<App>();
}

// One launch only. Later reopen events and explicit shortcuts still work.
fn show_input_on_launch(configured: bool, args: impl Iterator<Item = std::ffi::OsString>) -> bool {
    configured && !args.skip(1).any(|arg| arg == "--background")
}

#[component]
pub fn App() -> impl IntoElement {
    let ui = match Ui::new() {
        Ok(ui) => ui,
        Err(e) => {
            let message = format!("无法启动 Kotodama · {e}");
            return app_window()
                .id("main")
                .title("Kotodama")
                .content(move || text(message.clone()).p_4());
        }
    };
    desktop::set_quit_mode(QuitMode::Explicit);
    desktop::on_reopen(move || {
        #[cfg(target_os = "macos")]
        macos::put_host_away();
        // The input box may be about to close, because the app has just been activated.
        set_timeout(Duration::from_millis(150), move || quick(ui));
    });
    // on_app_quit has a 200 ms budget. Intercept quit requests before
    // that countdown so the client can finish before the gateway exits.
    desktop::set_quit_request_options(QuitRequestOptions::default().system(true));
    desktop::on_quit_request(move || ui.quit());
    desktop::on_app_quit(move || {
        ui.session.get().stop();
        async {}
    });
    menu(ui);
    let prefs = ui.prefs.get();
    ui.settings.register(ui, prefs.hotkey, prefs.voice_hotkey);
    if cfg!(target_os = "macos") {
        effect(move || {
            ui.check_standby_display();
            let controls = ui.controls.get();
            if controls.running
                && !ui.ending.get()
                && !ui.screens.with(|screens| {
                    screens.session_matches(&ui.running_safety.get(), controls.connected)
                })
            {
                ui.end();
                ui.error.set(Some(
                    "录制的显示器已断开或操作坐标已变化。正在结束会话，请重新核对屏幕。".into(),
                ));
            }
        });
    }
    ask(ui);
    if show_input_on_launch(prefs.show_input, std::env::args_os()) {
        spawn(async move { quick(ui) });
    }
    #[cfg(target_os = "macos")]
    macos::hide_host();
    // Every window opens on its own, when it is wanted.
    app_window()
        .id("main")
        .title("Kotodama")
        .open(false)
        .content(view)
}

#[cfg(test)]
mod tests {
    use super::*;
    use kotodama_app_core::Confirmation;
    use kotodama_app_core::settings::Preferences;
    use nsh_core::desktop::DisplayId;

    #[test]
    fn background_launch_only_suppresses_the_initial_input_box() {
        let show = |enabled: bool, flags: &[&str]| {
            show_input_on_launch(enabled, flags.iter().map(std::ffi::OsString::from))
        };
        assert!(!show(true, &["app", "--background"]));
        assert!(!show(false, &["app"]));
        assert!(show(true, &["app"]));
        assert!(show(true, &["--background", "--background-other"]));
    }

    #[component]
    fn RecordingMenu() -> impl IntoElement {
        let ui = Ui::fixture();
        ui.running_safety.replace(session::Safety {
            screen: true,
            mic: true,
            ..Default::default()
        });
        let mut state = awaiting_review();
        state.mic_available = true;
        state.mic_on = true;
        ui.state.set(state.into());
        menu(ui);
        text("录屏")
    }

    #[component]
    fn PausedMenu() -> impl IntoElement {
        let ui = Ui::fixture();
        ui.running_safety.replace(session::Safety {
            screen: true,
            model: "Magpie 5.3 Flash".into(),
            ..Default::default()
        });
        let mut s = State::default();
        s.session_id = Some("local".into());
        s.usage = Some(kotodama_app_core::Usage {
            elapsed_s: 60,
            budget_s: 60,
            actions: 2,
            paused: true,
        });
        s.speaker_available = true;
        s.speaker_on = true;
        ui.state.set(s.into());
        ui.draft(Editor::Quick).set("私密文字".into());
        menu(ui);
        text("菜单")
    }

    #[test]
    fn keyboard_budget_has_a_silent_menu_action_and_playback_is_independent() {
        use nsh_core::desktop::{DesktopCommand, MenuItem as NativeItem};
        use nsh_core::{ApproxTextEngine, Core, MountItem, element::Root};
        let mut core = Core::new(ApproxTextEngine, size(px(400.), px(400.)));
        core.set_environment(nsh_core::element::Environment {
            os: nsh_core::platform::Os::MacOs,
            ..Default::default()
        });
        core.mount_root(&Root::of::<PausedMenu>());
        let initial = core.commit().unwrap();
        let tray = initial
            .items
            .iter()
            .find_map(|item| {
                if let MountItem::Command {
                    command: nsh_core::Command::Desktop(cmd),
                    ..
                } = item
                    && let DesktopCommand::SetTray(Some(tray)) = cmd.as_ref()
                {
                    return Some(tray);
                }
                None
            })
            .expect("the application should provide a menu");
        let items: Vec<_> = tray
            .menu
            .iter()
            .filter_map(|item| match item {
                NativeItem::Action(a) => Some(a),
                _ => None,
            })
            .collect();
        let get = |label: &str| {
            *items
                .iter()
                .find(|item| item.label == label)
                .unwrap_or_else(|| panic!("missing {label}"))
        };
        assert!(get("追加额度并继续").enabled);
        assert!(get("扬声器").enabled);
        assert_eq!(get("扬声器").checked, Some(true));
        assert!(!get("清除标注").enabled);
        assert!(get("动作记录…").enabled);
        assert!(
            items
                .iter()
                .all(|item| !item.label.contains("打开麦克风") && !item.label.contains("私密"))
        );
        assert!(!tray.tooltip.contains("录屏") && !tray.tooltip.contains("收音"));
        if cfg!(target_os = "macos") {
            assert_eq!(tray.title.first().unwrap().text, "已暂停");
        }
        core.mount_root(&Root::of::<RecordingMenu>());
        let recording = core.commit().unwrap();
        assert!(recording.items.iter().any(|item| {
            matches!(item, MountItem::Command {command: nsh_core::Command::Desktop(cmd),..}
                if matches!(cmd.as_ref(), DesktopCommand::SetTray(Some(t))
                    if t.tooltip.contains("录屏 · 收音") && (!cfg!(target_os="macos")
                    || t.title.first().is_some_and(|run| run.text == "录屏 · 收音"))))
        }));
    }

    #[cfg(target_os = "macos")]
    #[component]
    fn QuickShortcutProbe() -> impl IntoElement {
        let ui = Ui::fixture();
        let draft = ui.draft(Editor::Quick);
        draft.set("未发送".into());

        quick_shortcut(ui);
        assert!(ui.popup.get().is_some());
        quick(ui); // Tray and reopen still focus an open editor.
        assert!(ui.popup.get().is_some());
        quick_shortcut(ui);
        assert!(ui.popup.get().is_none());

        ui.state.set(awaiting_review().into());
        ui.uninvited.set(true);
        open_quick(ui, false);
        let reminder = ui.popup.get().unwrap();
        quick_shortcut(ui);
        assert_eq!(ui.popup.get(), Some(reminder));
        assert!(!ui.uninvited.get());
        quick_shortcut(ui);
        assert!(ui.popup.get().is_none());
        assert_eq!(ui.state.get().status(), Status::WaitingForConfirmation);
        text(draft.get())
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn shortcut_toggles_the_editor_but_visits_a_reminder_first() {
        use nsh_core::element::{Environment, Root};
        use nsh_core::{ApproxTextEngine, Core, MountItem, platform::Os};

        let mut core = Core::new(ApproxTextEngine, size(px(380.), px(400.)));
        core.set_environment(Environment {
            os: Os::MacOs,
            ..Default::default()
        });
        core.mount_root(&Root::of::<QuickShortcutProbe>());
        let batch = core.commit().unwrap();
        assert!(batch.items.iter().any(|item| {
            matches!(item, MountItem::Text { text, .. } if text.text == "未发送")
        }));
    }

    #[test]
    fn a_private_popup_under_the_island_not_the_center_of_the_work_area() {
        assert_eq!(
            capture(Preferences::default().show_in_capture).capture,
            Some(false)
        );
        assert_eq!(capture(true).capture, Some(true));
        let mut screen = Display::new(
            DisplayId(1),
            bounds(point(px(0.), px(0.)), size(px(1440.), px(900.))),
            bounds(point(px(60.), px(24.)), size(px(1380.), px(876.))),
            true,
        );
        assert_eq!(
            below_island(&screen, Dock::Center, None),
            point(px(530.), px(62.))
        );
        screen
            .cutouts
            .push(bounds(point(px(670.), px(0.)), size(px(100.), px(32.))));
        assert_eq!(
            below_island(&screen, Dock::Center, None),
            point(px(530.), px(70.))
        );
        assert_eq!(
            below_island(&screen, Dock::Left, None),
            point(px(72.), px(70.))
        );
        for dock in [Dock::Left, Dock::Center, Dock::Right] {
            let original = below_island(&screen, dock, None);
            for (height, y) in [(24, 70.), (46, 92.), (48, 94.), (88, 134.), (2000, 738.)] {
                let at = below_island(&screen, dock, Some(height));
                assert_eq!(at.x, original.x);
                assert_eq!(at.y, px(y));
            }
        }

        assert_eq!(
            below_island(&screen, Dock::Right, None),
            point(px(1048.), px(70.))
        );
    }

    #[test]
    fn dock_tracks_the_outer_edge_without_overflowing_narrow_displays() {
        let mut screen = Display::new(
            DisplayId(2),
            bounds(point(px(-1000.), px(80.)), size(px(1000.), px(800.))),
            bounds(point(px(-1000.), px(80.)), size(px(1000.), px(800.))),
            true,
        );
        assert_eq!(
            below_island(&screen, Dock::Left, None),
            point(px(-988.), px(117.))
        );
        assert_eq!(
            below_island(&screen, Dock::Right, None),
            point(px(-392.), px(117.))
        );
        for (width, expected) in [(390., -995.), (320., -1000.)] {
            screen.visible_bounds.size.width = px(width);
            for dock in [Dock::Left, Dock::Right, Dock::Center] {
                assert_eq!(below_island(&screen, dock, None).x, px(expected));
                assert!(quick_width(&screen) <= px(width));
            }
        }
    }

    fn awaiting_review() -> State {
        let mut s = State::default();
        s.session_id = Some("A".into());
        s.confirmations.push(Confirmation {
            action_id: "a".into(),
            action: kotodama_proto::Action::Wait { duration_ms: 1 },
            reason: String::new(),
            question: "继续？".into(),
            yes: "是".into(),
            no: "否".into(),
        });
        s
    }

    #[test]
    fn island_fallback_is_bound_to_the_unanswered_question_and_connection() {
        let mut s = awaiting_review();
        assert_eq!(attention(&s, false, false), Some(Attention::Immediate));
        let timer = attention(&s, true, false);
        assert!(matches!(timer, Some(Attention::Review(..))));
        s.retry += 1;
        assert_ne!(timer, attention(&s, true, false));
        s.retry = 0;
        s.confirmations[0].action_id = "b".into();
        assert_ne!(timer, attention(&s, true, false));
        s.confirmations.clear();
        assert_eq!(attention(&s, true, false), None);
    }
}
