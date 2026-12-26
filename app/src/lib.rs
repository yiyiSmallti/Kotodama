//! Kotodama's desktop windows.

#[cfg(target_os = "macos")]
mod macos;
mod permissions;
mod session;
mod settings;
mod views;
#[cfg(windows)]
mod windows;
mod words;

use std::time::Duration;

use kotodama_app_core::Dock;
use nsh_core::desktop::{
    Display, QuitMode, QuitRequestOptions, SizeToContent, TitleBarOptions, TitleBarStyle,
    WindowAttributes, WindowFrame, WindowKind, WindowPosition,
};
use nsh_core::element::ImageSrc;
use nsh_core::element::desktop::{self, MenuItem, open_window, tray, window as app_window};
use nsh_core::prelude::*;

use session::{Editor, Start, Ui};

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
                if ui.confirm.get() == Some(Start::Send(Editor::Main)) {
                    ui.confirm.set(None);
                }
            })
            .content(move || views::main(ui)),
    );
}

fn quick_width(screen: &Display) -> Points {
    screen.visible_bounds.size.width.min(px(WIDTH))
}

fn below_island(screen: &Display, dock: Dock) -> Point<Points> {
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
    // As in overlay: 6 points below the menu, a 24-point bead and an 8-point gap.
    let margin = if top > screen.bounds.origin.y {
        6.0
    } else {
        5.0
    };
    point(x, top + px(margin + 24.0 + 8.0))
}

/// Move the existing popup in place, keeping focus, draft, and automatic height.
fn follow_island(ui: Ui) {
    let window = desktop::current_window();
    let dock = computed(move || ui.state.get().dock);
    effect(move || {
        let position = dock.get();
        if let Some(screen) = desktop::displays().iter().find(|s| s.primary) {
            let at = below_island(screen, position);
            window.set_bounds(WindowFrame {
                x: Some(at.x),
                y: Some(at.y),
                width: Some(quick_width(screen)),
                ..Default::default()
            });
        }
    });
}

/// The input box, ready to type in.
fn quick(ui: Ui) {
    ui.uninvited.replace(false);
    if ui.confirm.get() == Some(Start::Send(Editor::Main)) {
        ui.confirm.set(None);
    }
    match ui.popup.get() {
        Some(window) => window.focus(),
        None => open_quick(ui, true),
    }
}

/// Brings the input box up when something needs the user, but leaves the keyboard where it is.
/// Once that is settled the box goes away.
fn ask(ui: Ui) {
    let needed = computed(move || {
        let s = ui.state.get();
        let c = ui.controls.get();
        c.paused
            || !s.tools.is_empty()
            || !s.confirmations.is_empty() && !ui.running_safety.get().island
            || !c.running && s.error.is_some() && !ui.blocked.get()
    });
    effect(move || {
        let needed = needed.get();
        untracked(|| {
            if needed && ui.popup.get().is_none() {
                ui.uninvited.replace(true);
                open_quick(ui, false);
            } else if !needed
                && ui.uninvited.get()
                && ui.confirm.get().is_none()
                && ui.draft(Editor::Quick).with(String::is_empty)
            {
                ui.close_quick();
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
        .title("输入文字")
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
    if let Some(screen) = desktop::displays().iter().find(|s| s.primary) {
        popup = popup
            .display(screen.id)
            .default_size(size(quick_width(screen), px(50.)))
            .default_position(WindowPosition::At(below_island(
                screen,
                ui.state.get().dock,
            )));
    }
    ui.popup.replace(open_window(popup));
}

fn menu(ui: Ui) {
    let items = computed(move || {
        let s = ui.state.get();
        (
            ui.controls.get(),
            ui.mode_label(),
            s.mic_available,
            s.mic_on,
            ui.ending.get(),
            ui.unsafe_all(),
            ui.visible.get(),
        )
    });
    let icon = ImageSrc::svg_markup(
        r##"<svg xmlns="http://www.w3.org/2000/svg" width="22" height="22" viewBox="0 0 22 22"><path stroke="#3481d8" stroke-width="2.4" stroke-linecap="round" d="M3 10v2m4-6v10m4-13v16m4-12v8m4-6v4"/></svg>"##,
    );
    effect(move || {
        let (c, mode, mic, on, ending, unsafe_all, visible) = items.get();
        let mut entries = vec![MenuItem::new(format!("{} · {mode}", c.status)).disabled(true)];
        if unsafe_all {
            entries.push(MenuItem::new(words::UNSAFE).disabled(true));
        }
        entries.extend([
            MenuItem::separator(),
            MenuItem::new(c.session)
                .disabled(ending)
                .on_select(move || ui.toggle()),
            MenuItem::new("输入文字…").on_select(move || quick(ui)),
            MenuItem::new("停手")
                .disabled(!c.connected || ending)
                .on_select(move || ui.stop()),
            MenuItem::new("麦克风")
                .checked(on)
                .disabled(!c.connected || c.paused || !mic || ending)
                .on_select(move || ui.mic()),
            MenuItem::separator(),
            MenuItem::new("对话记录…").on_select(move || show_main(ui)),
            MenuItem::new("设置…").on_select(move || settings::show(ui, settings::Page::General)),
            // In the menu, because whoever needs it cannot see the settings.
            MenuItem::new("在截图和远程桌面中显示窗口")
                .checked(visible)
                .on_select(move || ui.settings.show_in_capture(ui, !visible)),
            MenuItem::separator(),
            MenuItem::new("退出").on_select(move || ui.quit()),
        ]);
        desktop::set_tray(tray().icon(icon.clone()).tooltip("Kotodama").menu(entries));
    });
}

#[native_module("kotodama/native")]
fn native(registry: &mut Registry) {
    registry.register::<App>();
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
    ui.settings.register(ui, prefs.hotkey);
    ask(ui);
    if prefs.show_input {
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
    use kotodama_app_core::settings::Preferences;
    use nsh_core::desktop::DisplayId;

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
            below_island(&screen, Dock::Center),
            point(px(530.), px(62.))
        );
        screen
            .cutouts
            .push(bounds(point(px(670.), px(0.)), size(px(100.), px(32.))));
        assert_eq!(
            below_island(&screen, Dock::Center),
            point(px(530.), px(70.))
        );
        assert_eq!(below_island(&screen, Dock::Left), point(px(72.), px(70.)));
        assert_eq!(
            below_island(&screen, Dock::Right),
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
            below_island(&screen, Dock::Left),
            point(px(-988.), px(117.))
        );
        assert_eq!(
            below_island(&screen, Dock::Right),
            point(px(-392.), px(117.))
        );
        for (width, expected) in [(390., -995.), (320., -1000.)] {
            screen.visible_bounds.size.width = px(width);
            for dock in [Dock::Left, Dock::Right, Dock::Center] {
                assert_eq!(below_island(&screen, dock).x, px(expected));
                assert!(quick_width(&screen) <= px(width));
            }
        }
    }
}
