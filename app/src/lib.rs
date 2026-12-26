//! Kotodama's desktop windows.

mod session;
mod views;
#[cfg(windows)]
mod windows;
mod words;

use nsh_core::desktop::{
    Display, QuitMode, QuitRequestOptions, SizeToContent, WindowAttributes, WindowKind,
    WindowPosition,
};
use nsh_core::element::ImageSrc;
use nsh_core::element::desktop::{self, MenuItem, open_window, tray, window as app_window};
use nsh_core::prelude::*;

use session::{Editor, Start, Ui};

const WIDTH: f32 = 420.0;

fn private() -> WindowAttributes {
    let mut a = WindowAttributes::default();
    a.capture = Some(false);
    a
}

fn main_window(ui: Ui) -> desktop::Window {
    let [w, h] = ui.prefs.get().window_size.unwrap_or([480, 680]);
    let mut a = private();
    a.min_size = Some(Some(size(px(WIDTH), px(560.0))));
    app_window()
        .id("main")
        .title("Kotodama")
        .default_size(size(px((w as f32).max(WIDTH)), px(h.max(560) as f32)))
        .attributes(a)
        .on_open_change(move |_| {
            if ui.confirm.get() != Some(Start::Send(Editor::Quick)) {
                ui.confirm.set(None);
            }
        })
        .content(move || views::main(ui))
}

fn show_main(ui: Ui) {
    // open_window focuses an existing window with this id, even if minimized.
    open_window(main_window(ui));
}

fn below_island(screen: &Display) -> WindowPosition {
    let x = screen.bounds.origin.x + (screen.bounds.size.width - px(WIDTH)) / 2.0;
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
    WindowPosition::At(point(x, top + px(margin + 24.0 + 8.0)))
}

fn quick(ui: Ui) {
    if let Some(window) = ui.popup.get() {
        window.focus();
        return;
    }
    ui.confirm.set(None);
    #[cfg(windows)]
    let restore = windows::return_focus();
    let mut a = private();
    a.size_to_content = Some(SizeToContent::Height);
    // On macOS a popup is a nonactivating panel. Closing it hands the
    // keyboard back without activating Kotodama or switching Spaces.
    let mut popup = app_window()
        .id("quick")
        .kind(WindowKind::Popup)
        .title("输入文字")
        .default_size(size(px(WIDTH), px(154.0)))
        .attributes(a)
        .on_open_change(move |_change| {
            #[cfg(windows)]
            restore(_change.reason);
            ui.popup.replace(None);
            if ui.confirm.get() == Some(Start::Send(Editor::Quick)) {
                ui.confirm.set(None);
            }
        })
        .content(move || views::quick(ui));
    if let Some(screen) = desktop::displays().iter().find(|s| s.primary) {
        popup = popup
            .display(screen.id)
            .default_position(below_island(screen));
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
            ui.safety.get().allow_all,
        )
    });
    let icon = ImageSrc::svg_markup(
        r##"<svg xmlns="http://www.w3.org/2000/svg" width="22" height="22" viewBox="0 0 22 22"><path stroke="#3481d8" stroke-width="2.4" stroke-linecap="round" d="M3 10v2m4-6v10m4-13v16m4-12v8m4-6v4"/></svg>"##,
    );
    effect(move || {
        let (c, mode, mic, on, ending, unsafe_all) = items.get();
        let mut entries = vec![MenuItem::new(format!("{} · {mode}", c.status)).disabled(true)];
        if unsafe_all {
            entries.push(MenuItem::new(words::UNSAFE).disabled(true));
        }
        entries.extend([
            MenuItem::separator(),
            MenuItem::new(c.session)
                .disabled(ending)
                .on_select(move || {
                    ui.toggle();
                    if ui.confirm.get().is_some() || ui.error.get().is_some() {
                        show_main(ui);
                    }
                }),
            MenuItem::new("输入文字…").on_select(move || quick(ui)),
            MenuItem::new("停手")
                .disabled(!c.connected || ending)
                .on_select(move || ui.stop()),
            MenuItem::new("麦克风")
                .checked(on)
                .disabled(!mic || ending)
                .on_select(move || ui.mic()),
            MenuItem::separator(),
            MenuItem::new("打开主窗口").on_select(move || show_main(ui)),
            MenuItem::new("设置…").disabled(true),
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
                .attributes(private())
                .title("Kotodama")
                .content(move || text(message.clone()).p_4());
        }
    };
    desktop::set_quit_mode(QuitMode::Explicit);
    desktop::on_reopen(move || show_main(ui));
    // on_app_quit has a 200 ms budget. Intercept quit requests before
    // that countdown so the client can finish before the gateway exits.
    desktop::set_quit_request_options(QuitRequestOptions::default().system(true));
    desktop::on_quit_request(move || ui.quit());
    desktop::on_app_quit(move || {
        ui.session.get().stop();
        async {}
    });
    menu(ui);
    let key = ui.prefs.get().hotkey;
    if !key.is_empty() {
        let registered = desktop::register_global_shortcut(&key, move || quick(ui));
        spawn(async move { ui.shortcut_failed.set(!registered.await) });
    }
    main_window(ui)
}

#[cfg(test)]
mod tests {
    use super::*;
    use nsh_core::desktop::DisplayId;

    #[test]
    fn a_private_popup_under_the_island_not_the_center_of_the_work_area() {
        assert_eq!(private().capture, Some(false));
        let mut screen = Display::new(
            DisplayId(1),
            bounds(point(px(0.), px(0.)), size(px(1440.), px(900.))),
            bounds(point(px(60.), px(24.)), size(px(1380.), px(876.))),
            true,
        );
        assert_eq!(
            below_island(&screen),
            WindowPosition::At(point(px(510.), px(62.)))
        );
        screen
            .cutouts
            .push(bounds(point(px(670.), px(0.)), size(px(100.), px(32.))));
        assert_eq!(
            below_island(&screen),
            WindowPosition::At(point(px(510.), px(70.)))
        );
    }
}
