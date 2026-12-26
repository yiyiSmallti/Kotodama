//! X11, with a compositor.

use std::time::{Duration, Instant};

use anyhow::{ensure, Context, Result};
use tracing::{debug, warn};
use x11rb::connection::{Connection, RequestConnection};
use x11rb::protocol::shape::SK;
use x11rb::protocol::xfixes::{self, ConnectionExt as _};
use x11rb::protocol::xproto::*;
use x11rb::protocol::Event as X;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;

use super::raises::Raises;
use super::{cover, Event, Place, Sheet, SHEETS};
use crate::paint::Bitmap;
use crate::scene::Rect;

/// Window managers that draw title bars, panels or whole windows themselves. What they draw is
/// in no window, so the model could not be shown the desktop without the overlay on it.
const PAINTERS: &[&str] = &[
    "gnome shell",
    "mutter",
    "muffin",
    "kwin",
    "gala",
    "budgie",
    "deepin",
];

#[derive(Clone, Copy)]
struct Win {
    id: Window,
    at: [i32; 2],
    size: [u32; 2],
    shown: bool,
}

pub struct Desk {
    conn: RustConnection,
    root: Window,
    pen: Gcontext,
    /// From the lowest to the topmost, see [`Sheet`].
    wins: [Win; SHEETS],
    place: Place,
    density: f32,
    compositor: Atom,
    /// Where on the monitor the island takes clicks, and where in its window that is.
    caught: Option<([i32; 4], [i32; 2])>,
    pressed: bool,
    /// Some other window came up; ours belong on top.
    buried: bool,
    looked: Instant,
    raises: Raises,
    lost: bool,
}

impl Drop for Desk {
    /// Some compositors (picom 10 for one) crash if a window goes away before they have noticed
    /// its last change of size.
    fn drop(&mut self) {
        std::thread::sleep(Duration::from_millis(100));
        for w in &self.wins {
            let _ = self.conn.unmap_window(w.id);
        }
        let _ = self.conn.flush();
        std::thread::sleep(Duration::from_millis(40));
    }
}

impl Desk {
    /// Opens the windows, still hidden. `force` skips the check whether this window manager gets
    /// along with the overlay.
    pub fn open(place: Place, force: bool, _mark: u32) -> Result<Self> {
        ensure!(
            force || std::env::var("XDG_SESSION_TYPE").as_deref() != Ok("wayland"),
            "this is a Wayland session; the overlay needs X11"
        );
        let (conn, screen) = x11rb::connect(None).context("connecting to the X server")?;
        let setup = &conn.setup().roots[screen];
        let root = setup.root;
        let visual = setup
            .allowed_depths
            .iter()
            .filter(|d| d.depth == 32)
            .flat_map(|d| &d.visuals)
            .find(|v| v.class == VisualClass::TRUE_COLOR && v.red_mask == 0xff_0000)
            .map(|v| v.visual_id)
            .context("the X server has no see-through windows")?;
        ensure!(
            conn.xfixes_query_version(5, 0)?.reply()?.major_version >= 4,
            "the X server is too old"
        );
        let atom = |name: String| -> Result<Atom> {
            Ok(conn.intern_atom(false, name.as_bytes())?.reply()?.atom)
        };
        let compositor = atom(format!("_NET_WM_CM_S{screen}"))?;
        ensure!(
            conn.get_selection_owner(compositor)?.reply()?.owner != x11rb::NONE,
            "no compositor is running, so windows cannot be see-through (picom would do)"
        );
        let wm = manager(&conn, root).unwrap_or_default();
        ensure!(
            force || !PAINTERS.iter().any(|p| wm.to_lowercase().contains(p)),
            "{wm} draws parts of the desktop itself, so the model would see the overlay instead \
             of what is under it; set `overlay = \"on\"` to use it all the same"
        );

        let density = dpi(&conn).map_or(1.0, |d| ((d / 96.0 * 4.0).round() / 4.0).clamp(1.0, 4.0));
        let colors = conn.generate_id()?;
        conn.create_colormap(ColormapAlloc::NONE, colors, root, visual)?;
        let none = conn.generate_id()?;
        conn.xfixes_create_region(none, &[])?;
        let kind = atom("_NET_WM_WINDOW_TYPE".into())?;
        let notification = atom("_NET_WM_WINDOW_TYPE_NOTIFICATION".into())?;
        let shadow = atom("_COMPTON_SHADOW".into())?;
        let mut wins = [Win {
            id: x11rb::NONE,
            at: [0; 2],
            size: [1; 2],
            shown: false,
        }; SHEETS];
        for (i, win) in wins.iter_mut().enumerate() {
            win.id = conn.generate_id()?;
            let mut look = CreateWindowAux::new()
                .background_pixel(0)
                .border_pixel(0)
                .colormap(colors)
                .override_redirect(1);
            if i == Sheet::Dismiss as usize {
                look = look.event_mask(EventMask::BUTTON_PRESS | EventMask::BUTTON_RELEASE);
            } else if i == Sheet::Isle as usize {
                // It grows round its middle, and what it shows stays where it is.
                look = look.bit_gravity(Gravity::NORTH).event_mask(
                    EventMask::BUTTON_PRESS
                        | EventMask::BUTTON_RELEASE
                        | EventMask::ENTER_WINDOW
                        | EventMask::LEAVE_WINDOW
                        | EventMask::POINTER_MOTION,
                );
            }
            conn.create_window(
                32,
                win.id,
                root,
                place.x as i16,
                place.y as i16,
                1,
                1,
                0,
                WindowClass::INPUT_OUTPUT,
                visual,
                &look,
            )?
            .check()?;
            // Only the tiny button uses its own window as the input region.
            if i != Sheet::Dismiss as usize {
                conn.xfixes_set_window_shape_region(win.id, SK::INPUT, 0, 0, none)?;
            }
            conn.change_property32(
                PropMode::REPLACE,
                win.id,
                kind,
                AtomEnum::ATOM,
                &[notification],
            )?;
            conn.change_property32(PropMode::REPLACE, win.id, shadow, AtomEnum::CARDINAL, &[0])?;
            conn.change_property8(
                PropMode::REPLACE,
                win.id,
                AtomEnum::WM_CLASS,
                AtomEnum::STRING,
                b"kotodama\0kotodama\0",
            )?;
        }
        conn.xfixes_destroy_region(none)?;
        let pen = conn.generate_id()?;
        conn.create_gc(pen, wins[0].id, &CreateGCAux::new())?;

        conn.change_window_attributes(
            root,
            &ChangeWindowAttributesAux::new().event_mask(EventMask::SUBSTRUCTURE_NOTIFY),
        )?;
        conn.xfixes_select_selection_input(
            root,
            compositor,
            xfixes::SelectionEventMask::SET_SELECTION_OWNER
                | xfixes::SelectionEventMask::SELECTION_WINDOW_DESTROY
                | xfixes::SelectionEventMask::SELECTION_CLIENT_CLOSE,
        )?;
        let desk = Self {
            conn,
            root,
            pen,
            wins,
            place,
            density,
            compositor,
            caught: None,
            pressed: false,
            buried: false,
            looked: Instant::now(),
            raises: Raises::default(),
            lost: false,
        };
        desk.conn.sync()?;
        debug!(%wm, density, "X11 overlay windows ready");
        Ok(desk)
    }

    /// Our windows, which a picture of the desktop leaves out.
    pub fn windows(&self) -> Vec<u32> {
        self.wins.iter().map(|w| w.id).collect()
    }

    pub fn density(&self) -> f32 {
        self.density
    }

    /// Where the island hangs, in logical pixels.
    pub fn top(&self) -> f32 {
        5.0
    }

    /// The system asks for as little motion as possible. X11 has no such switch.
    pub fn calm(&self) -> bool {
        false
    }

    pub fn pump(&mut self, out: &mut Vec<Event>, track: bool) -> Result<Option<[i32; 2]>> {
        let isle = self.wins[Sheet::Isle as usize].id;
        let close = self.wins[Sheet::Dismiss as usize].id;
        let place = self.place;
        let pixels = |x: i16, y: i16| [i32::from(x) - place.x, i32::from(y) - place.y];
        while let Some(e) = self.conn.poll_for_event()? {
            let mine = |w: Window| self.wins.iter().any(|m| m.id == w);
            match e {
                X::ButtonPress(e) | X::ButtonRelease(e)
                    if e.event == close && e.detail == 1 && e.response_type & 0x80 == 0 =>
                {
                    out.push(Event::Dismiss {
                        at: pixels(e.root_x, e.root_y),
                        down: e.response_type == BUTTON_PRESS_EVENT,
                    });
                }
                X::ButtonPress(e) if e.event == isle && e.detail == 1 => {
                    // X implicitly grabs the pointer until release.
                    self.pressed = true;
                    out.push(Event::Down(self.logical(e.root_x, e.root_y)));
                }
                X::ButtonRelease(e) if e.event == isle && e.detail == 1 => {
                    self.pressed = false;
                    out.push(Event::Up(self.logical(e.root_x, e.root_y)));
                }
                X::ButtonPress(e) if e.event == isle && e.detail == 3 && !self.pressed => {
                    out.push(Event::Clear);
                }
                X::EnterNotify(e) if e.event == isle => {
                    out.push(Event::Over(Some(self.logical(e.root_x, e.root_y))));
                }
                X::MotionNotify(e) if e.event == isle => {
                    let at = self.logical(e.root_x, e.root_y);
                    if self.pressed && !e.state.contains(KeyButMask::BUTTON1) {
                        self.pressed = false;
                        out.push(Event::Cancel);
                    }
                    if self.pressed {
                        out.push(Event::Drag(at));
                    } else {
                        out.push(Event::Over(Some(at)));
                    }
                }
                X::LeaveNotify(e) if e.event == isle => out.push(Event::Over(None)),
                X::XfixesSelectionNotify(e) if e.selection == self.compositor => {
                    self.compositor_changed(out)?;
                }
                X::MapNotify(e) if !mine(e.window) => self.buried = true,
                X::ConfigureNotify(e) if !mine(e.window) => self.buried = true,
                X::CirculateNotify(e) if !mine(e.window) => self.buried = true,
                X::Error(e) => debug!("X11: {e:?}"),
                _ => {}
            }
        }
        if self.buried && !self.lost {
            self.surface()?;
        }
        // Click-through drawings receive no MotionNotify. Only query while
        // guidance is visible, without subscribing to other windows' input.
        if track && !self.lost {
            let p = self.conn.query_pointer(self.root)?.reply()?;
            return Ok(p.same_screen.then(|| pixels(p.root_x, p.root_y)));
        }
        Ok(None)
    }

    /// Sleeps for at most `nap`.
    pub fn wait(&mut self, nap: Duration) {
        std::thread::sleep(nap);
    }

    fn logical(&self, x: i16, y: i16) -> [f32; 2] {
        [
            (x as i32 - self.place.x) as f32 / self.density,
            (y as i32 - self.place.y) as f32 / self.density,
        ]
    }

    /// Without a compositor see-through windows turn black.
    fn compositor_changed(&mut self, out: &mut Vec<Event>) -> Result<()> {
        let owner = self.conn.get_selection_owner(self.compositor)?.reply()?;
        let lost = owner.owner == x11rb::NONE;
        if lost == self.lost {
            return Ok(());
        }
        if lost {
            warn!("the compositor is gone; hiding the overlay until it is back");
            self.catch(None)?;
            for w in &mut self.wins {
                self.conn.unmap_window(w.id)?;
                w.shown = false;
            }
            self.conn.sync()?;
        }
        self.lost = lost;
        out.push(if lost { Event::Lost } else { Event::Back });
        Ok(())
    }

    /// Comes up above windows that were opened or raised since.
    fn surface(&mut self) -> Result<()> {
        if self.looked.elapsed() < Duration::from_millis(200) {
            return Ok(());
        }
        self.looked = Instant::now();
        let all = self.conn.query_tree(self.root)?.reply()?.children;
        let top = &all[all.len().saturating_sub(SHEETS)..];
        if self.wins.iter().all(|w| top.contains(&w.id)) {
            self.buried = false;
            return Ok(());
        }
        if !self.raises.may() {
            return Ok(());
        }
        self.buried = false;
        for w in &self.wins {
            self.conn.configure_window(
                w.id,
                &ConfigureWindowAux::new().stack_mode(StackMode::ABOVE),
            )?;
        }
        self.conn.flush()?;
        Ok(())
    }

    /// Moves a window; `at` is in device pixels of the monitor.
    pub fn slide(&mut self, sheet: Sheet, at: [i32; 2]) -> Result<()> {
        let w = &mut self.wins[sheet as usize];
        if w.at != at {
            w.at = at;
            let to = ConfigureWindowAux::new()
                .x(self.place.x + at[0])
                .y(self.place.y + at[1]);
            self.conn.configure_window(w.id, &to)?;
            self.conn.flush()?;
        }
        Ok(())
    }

    /// Shows a picture in a window as large as the picture.
    pub fn put(&mut self, sheet: Sheet, at: [i32; 2], b: &Bitmap) -> Result<()> {
        if self.lost {
            return Ok(());
        }
        let w = &mut self.wins[sheet as usize];
        if w.size != [b.w, b.h] {
            (w.at, w.size) = (at, [b.w, b.h]);
            let to = ConfigureWindowAux::new()
                .x(self.place.x + at[0])
                .y(self.place.y + at[1])
                .width(b.w)
                .height(b.h);
            self.conn.configure_window(w.id, &to)?;
        }
        if !w.shown {
            w.shown = true;
            self.conn.map_window(w.id)?;
        }
        let id = w.id;
        self.slide(sheet, at)?;
        // As many rows as fit into one request.
        let row = b.w as usize * 4;
        let rows = ((self.conn.maximum_request_bytes() - 64) / row).max(1);
        for (i, part) in b.px.chunks(row * rows).enumerate() {
            self.conn.put_image(
                ImageFormat::Z_PIXMAP,
                id,
                self.pen,
                b.w as u16,
                (part.len() / row) as u16,
                0,
                (i * rows) as i16,
                0,
                32,
                part,
            )?;
        }
        self.conn.flush()?;
        Ok(())
    }

    pub fn hide(&mut self, sheet: Sheet) -> Result<()> {
        let w = &mut self.wins[sheet as usize];
        if w.shown {
            w.shown = false;
            self.conn.unmap_window(w.id)?;
            if sheet == Sheet::Dismiss {
                // Unmapping also releases an implicit button grab. Wait for
                // the server before letting the client inject an event.
                self.conn.sync()?;
            } else {
                self.conn.flush()?;
            }
        }
        Ok(())
    }

    /// Has the island take clicks in `area`. Returns once the X server does so, or no longer.
    pub fn catch(&mut self, area: Option<Rect>) -> Result<Option<[i32; 4]>> {
        let isle = self.wins[Sheet::Isle as usize];
        let want = area
            .filter(|_| isle.shown)
            .map(|r| cover(r, self.density))
            .map(|r| (r, [r[0] - isle.at[0], r[1] - isle.at[1]]));
        if want != self.caught {
            if want.is_none() && self.pressed {
                self.conn.ungrab_pointer(x11rb::CURRENT_TIME)?;
                self.pressed = false;
            }
            let shape = want.map(|([_, _, w, h], [x, y])| Rectangle {
                x: x as i16,
                y: y as i16,
                width: w as u16,
                height: h as u16,
            });
            let region = self.conn.generate_id()?;
            self.conn.xfixes_create_region(region, shape.as_slice())?;
            self.conn
                .xfixes_set_window_shape_region(isle.id, SK::INPUT, 0, 0, region)?;
            self.conn.xfixes_destroy_region(region)?;
            match want {
                Some(_) => self.conn.flush()?,
                None => self.conn.sync()?,
            }
            self.caught = want;
        }
        Ok(want.map(|w| w.0))
    }
}

/// The name the window manager gives itself.
fn manager(conn: &RustConnection, root: Window) -> Option<String> {
    let atom = |n: &str| {
        Some(
            conn.intern_atom(false, n.as_bytes())
                .ok()?
                .reply()
                .ok()?
                .atom,
        )
    };
    let check = atom("_NET_SUPPORTING_WM_CHECK")?;
    let win = conn
        .get_property(false, root, check, AtomEnum::WINDOW, 0, 1)
        .ok()?
        .reply()
        .ok()?
        .value32()?
        .next()?;
    let name = conn
        .get_property(false, win, atom("_NET_WM_NAME")?, AtomEnum::ANY, 0, 64)
        .ok()?
        .reply()
        .ok()?
        .value;
    Some(String::from_utf8_lossy(&name).into_owned())
}

fn dpi(conn: &RustConnection) -> Option<f32> {
    x11rb::resource_manager::new_from_default(conn)
        .ok()?
        .get_value::<f32>("Xft.dpi", "")
        .ok()?
}
