//! Ask the server which local client owns the window, including unmanaged popups.

use anyhow::{ensure, Context, Result};
use x11rb::connection::{Connection, RequestConnection};
use x11rb::protocol::res::{ClientIdMask, ClientIdSpec, ConnectionExt as _};
use x11rb::protocol::shape::{ConnectionExt as _, SK};
use x11rb::protocol::xproto::{ConnectionExt as _, MapState, Window};
use x11rb::rust_connection::RustConnection;
use x11rb::NONE;

use crate::keep_off::Windows;

pub(crate) struct System(Result<(RustConnection, Window)>);

fn open() -> Result<(RustConnection, Window)> {
    ensure!(
        std::env::var_os("WAYLAND_DISPLAY").is_none()
            && std::env::var_os("WAYLAND_SOCKET").is_none()
            && std::env::var("XDG_SESSION_TYPE").as_deref() != Ok("wayland"),
        "Wayland cannot identify the target window"
    );
    let (c, screen) = x11rb::connect(None)?;
    ensure!(
        c.extension_information("XWAYLAND")?.is_none(),
        "XWayland cannot see all windows"
    );
    let v = c.res_query_version(1, 2)?.reply()?;
    ensure!((v.server_major, v.server_minor) >= (1, 2), "need XRes 1.2");
    let root = c.setup().roots[screen].root;
    Ok((c, root))
}

impl Default for System {
    fn default() -> Self {
        Self(open())
    }
}

fn owner(c: &RustConnection, client: Window) -> Result<u32> {
    let mask = ClientIdMask::LOCAL_CLIENT_PID;
    let ids = c
        .res_query_client_ids(&[ClientIdSpec { client, mask }])?
        .reply()?
        .ids;
    ids.iter()
        .find(|id| id.spec.mask == mask)
        .and_then(|id| id.value.first().copied())
        .context("no local PID for X window")
}

pub(super) fn focused(c: &RustConnection) -> Result<u32> {
    let w = c.get_input_focus()?.reply()?.focus;
    ensure!(w > 1, "no focused X window");
    owner(c, w)
}

impl Windows for System {
    fn at(&self, (x, y): (i32, i32)) -> Result<Vec<u32>> {
        let (c, root) = self.0.as_ref().map_err(|e| anyhow::anyhow!("{e:#}"))?;
        let (x, y) = (i16::try_from(x)?, i16::try_from(y)?);
        let all = c.query_tree(*root)?.reply()?.children;
        for mut w in all.into_iter().rev() {
            let g = c.get_geometry(w)?.reply()?;
            let (dx, dy) = (i32::from(x) - i32::from(g.x), i32::from(y) - i32::from(g.y));
            let b = i32::from(g.border_width);
            if dx < 0
                || dy < 0
                || dx >= i32::from(g.width) + 2 * b
                || dy >= i32::from(g.height) + 2 * b
            {
                continue;
            }
            if c.get_window_attributes(w)?.reply()?.map_state != MapState::VIEWABLE {
                continue;
            }
            // Our overlay has a bounding rectangle but an empty input region.
            let covers = |kind| -> Result<bool> {
                let region = c.shape_get_rectangles(w, kind)?.reply()?;
                Ok(region.rectangles.iter().any(|r| {
                    let (u, v) = (dx - b - i32::from(r.x), dy - b - i32::from(r.y));
                    (0..i32::from(r.width)).contains(&u) && (0..i32::from(r.height)).contains(&v)
                }))
            };
            if !covers(SK::INPUT)? || !covers(SK::BOUNDING)? {
                continue;
            }
            // Descend through the window manager's frame to the actual client.
            loop {
                let at = c.translate_coordinates(*root, w, x, y)?.reply()?;
                ensure!(at.same_screen, "window on another X screen");
                if at.child == NONE {
                    return Ok(vec![owner(c, w)?]);
                }
                w = at.child;
            }
        }
        Ok(Vec::new())
    }

    fn focused(&self) -> Result<Vec<u32>> {
        let (c, _) = self.0.as_ref().map_err(|e| anyhow::anyhow!("{e:#}"))?;
        Ok(vec![focused(c)?])
    }
}
