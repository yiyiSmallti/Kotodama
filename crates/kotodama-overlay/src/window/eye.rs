//! Pictures of the X11 desktop without the overlay on it.
//!
//! The screen itself shows everything, so the picture is put together again from the windows, one
//! above the other, leaving out our own.

use anyhow::{Context, Result};
use kotodama_media::RawFrame;
use x11rb::connection::Connection;
use x11rb::protocol::composite::{ConnectionExt as _, Redirect};
use x11rb::protocol::shape::{ConnectionExt as _, SK};
use x11rb::protocol::xproto::*;
use x11rb::rust_connection::RustConnection;

use super::Place;

/// Behind windows on a desktop without a wallpaper.
const BARE: [u8; 4] = [0, 0, 0, 255];

pub struct Eye {
    conn: RustConnection,
    root: Window,
    place: Place,
    skip: Vec<Window>,
    wallpaper: Atom,
    opacity: Atom,
}

/// A window as it lies on the monitor.
struct Layer {
    win: Window,
    /// Outer edge relative to the monitor, border included.
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    solid: bool,
    opacity: u32,
    /// Its real outline, if it is not a plain rectangle.
    outline: Option<Vec<Rectangle>>,
}

impl Layer {
    /// The part on the monitor: x0, y0, x1, y1.
    fn on(&self, p: &Place) -> Option<[i32; 4]> {
        let r = [
            self.x.max(0),
            self.y.max(0),
            (self.x + self.w).min(p.w as i32),
            (self.y + self.h).min(p.h as i32),
        ];
        (r[0] < r[2] && r[1] < r[3]).then_some(r)
    }
}

impl Eye {
    /// `skip` are the windows to leave out.
    pub fn open(place: Place, skip: &[u32]) -> Result<Self> {
        let (conn, screen) = x11rb::connect(None).context("connecting to the X server")?;
        let root = conn.setup().roots[screen].root;
        conn.composite_query_version(0, 4)?.reply()?;
        // Keeps a picture of every window around, also of those under others.
        conn.composite_redirect_subwindows(root, Redirect::AUTOMATIC)?
            .check()?;
        let atom =
            |n: &str| -> Result<Atom> { Ok(conn.intern_atom(false, n.as_bytes())?.reply()?.atom) };
        let (wallpaper, opacity) = (atom("_XROOTPMAP_ID")?, atom("_NET_WM_WINDOW_OPACITY")?);
        Ok(Self {
            conn,
            root,
            place,
            skip: skip.to_vec(),
            wallpaper,
            opacity,
        })
    }

    pub fn look(&mut self) -> Result<RawFrame> {
        let (w, h) = (self.place.w, self.place.h);
        let mut out = RawFrame::new(w, h, BARE.repeat((w * h) as usize));
        let layers = self.layers()?;
        // Nothing below a window that covers the whole monitor shows.
        let first = layers
            .iter()
            .rposition(|l| l.solid && l.on(&self.place) == Some([0, 0, w as i32, h as i32]));
        if first.is_none() {
            // A missing wallpaper is no reason to go blind.
            let _ = self.paper(&mut out);
        }
        let layers = &layers[first.unwrap_or(0)..];
        for (i, l) in layers.iter().enumerate() {
            let Some(r) = l.on(&self.place) else { continue };
            let hidden = layers[i + 1..].iter().any(|o| {
                o.solid
                    && o.on(&self.place).is_some_and(|q| {
                        q[0] <= r[0] && q[1] <= r[1] && q[2] >= r[2] && q[3] >= r[3]
                    })
            });
            if !hidden {
                // Windows come and go while we look; one that just went is not in the picture.
                let _ = self.add(&mut out, l, r);
            }
        }
        Ok(out)
    }

    fn layers(&self) -> Result<Vec<Layer>> {
        let c = &self.conn;
        let all = c.query_tree(self.root)?.reply()?.children;
        let mut asked = Vec::with_capacity(all.len());
        for win in all {
            if !self.skip.contains(&win) {
                asked.push((
                    win,
                    c.get_window_attributes(win)?,
                    c.get_geometry(win)?,
                    c.get_property(false, win, self.opacity, AtomEnum::CARDINAL, 0, 1)?,
                    c.shape_query_extents(win)?,
                ));
            }
        }
        let mut out = Vec::new();
        for (win, a, g, o, s) in asked {
            let (Ok(a), Ok(g)) = (a.reply(), g.reply()) else {
                continue;
            };
            let border = 2 * g.border_width as i32;
            let mut l = Layer {
                win,
                x: g.x as i32 - self.place.x,
                y: g.y as i32 - self.place.y,
                w: g.width as i32 + border,
                h: g.height as i32 + border,
                solid: g.depth != 32,
                opacity: 255,
                outline: None,
            };
            if a.map_state != MapState::VIEWABLE
                || a.class != WindowClass::INPUT_OUTPUT
                || l.on(&self.place).is_none()
            {
                continue;
            }
            if let Some(v) = o
                .reply()
                .ok()
                .and_then(|o| o.value32().and_then(|mut v| v.next()))
            {
                l.opacity = v >> 24;
                l.solid &= l.opacity == 255;
            }
            if s.reply().is_ok_and(|s| s.bounding_shaped) {
                let r = c.shape_get_rectangles(win, SK::BOUNDING)?.reply();
                l.outline = r.ok().map(|r| r.rectangles);
                l.solid = false;
            }
            out.push(l);
        }
        Ok(out)
    }

    fn paper(&self, out: &mut RawFrame) -> Result<()> {
        let c = &self.conn;
        let id = c
            .get_property(false, self.root, self.wallpaper, AtomEnum::PIXMAP, 0, 1)?
            .reply()?
            .value32()
            .and_then(|mut v| v.next())
            .context("no wallpaper")?;
        let g = c.get_geometry(id)?.reply()?;
        let (x0, y0) = (self.place.x.max(0), self.place.y.max(0));
        let w = (g.width as i32 - x0).min(out.width as i32);
        let h = (g.height as i32 - y0).min(out.height as i32);
        if w > 0 && h > 0 {
            let px = self.read(id, [x0, y0, w, h])?;
            blend(out, &px, [0, 0, w, h], [0, 0], true, 255, None);
        }
        Ok(())
    }

    /// Lays the visible part `r` of a window over the picture.
    fn add(&self, out: &mut RawFrame, l: &Layer, r: [i32; 4]) -> Result<()> {
        let c = &self.conn;
        let pixmap = c.generate_id()?;
        c.composite_name_window_pixmap(l.win, pixmap)?.check()?;
        let part = [r[0] - l.x, r[1] - l.y, r[2] - r[0], r[3] - r[1]];
        let px = self.read(pixmap, part);
        c.free_pixmap(pixmap)?;
        let opaque = l.solid
            || l.outline.is_some() && l.opacity == 255 && {
                // A window with an outline of its own may still have no alpha.
                px.as_ref()
                    .is_ok_and(|p| p.as_chunks::<4>().0.iter().all(|p| p[3] == 0))
            };
        blend(
            out,
            &px?,
            [r[0], r[1], part[2], part[3]],
            [part[0], part[1]],
            opaque,
            l.opacity,
            l.outline.as_deref(),
        );
        Ok(())
    }

    /// Pixels as the server keeps them: blue, green, red, alpha.
    fn read(&self, from: Drawable, [x, y, w, h]: [i32; 4]) -> Result<Vec<u8>> {
        let r = self
            .conn
            .get_image(
                ImageFormat::Z_PIXMAP,
                from,
                x as i16,
                y as i16,
                w as u16,
                h as u16,
                !0,
            )?
            .reply()?;
        anyhow::ensure!(
            r.data.len() == (w * h * 4) as usize,
            "the X server does not use 32 bits per pixel"
        );
        Ok(r.data)
    }
}

/// Lays `px` over `out` at `to` (x, y, width, height). `part` is where `px` begins in the window
/// whose `outline` is given.
fn blend(
    out: &mut RawFrame,
    px: &[u8],
    to: [i32; 4],
    part: [i32; 2],
    solid: bool,
    opacity: u32,
    outline: Option<&[Rectangle]>,
) {
    let [x, y, w, h] = to;
    for row in 0..h {
        let s = &px[(row * w * 4) as usize..][..(w * 4) as usize];
        let i = (((y + row) * out.width as i32 + x) * 4) as usize;
        let d = &mut out.rgba[i..i + (w * 4) as usize];
        let mut run = |a: i32, b: i32| {
            let (a, b) = (a.clamp(0, w) as usize * 4, b.clamp(0, w) as usize * 4);
            if a >= b {
                return;
            }
            let (d, s) = (d[a..b].as_chunks_mut::<4>().0, s[a..b].as_chunks::<4>().0);
            for (d, s) in d.iter_mut().zip(s) {
                if solid && opacity == 255 {
                    d.copy_from_slice(&[s[2], s[1], s[0], 255]);
                } else {
                    let own = if solid { 255 } else { s[3] as u32 };
                    let rest = 255 - own * opacity / 255;
                    for k in 0..3 {
                        let v = (s[2 - k] as u32 * opacity + d[k] as u32 * rest) / 255;
                        d[k] = v.min(255) as u8;
                    }
                }
            }
        };
        match outline {
            None => run(0, w),
            Some(rects) => {
                let line = part[1] + row;
                for r in rects {
                    let (top, left) = (r.y as i32, r.x as i32 - part[0]);
                    if (top..top + r.height as i32).contains(&line) {
                        run(left, left + r.width as i32);
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layers_blend() {
        let mut out = RawFrame::solid(3, 1, [100, 100, 100]);
        // Half see-through red, premultiplied: blue, green, red, alpha.
        let px = [0, 0, 128, 128, 0, 0, 128, 128, 0, 0, 0, 0];
        blend(&mut out, &px, [0, 0, 3, 1], [0, 0], false, 255, None);
        assert_eq!(out.rgba[..4], [177, 49, 49, 255]);
        assert_eq!(out.rgba[8..], [100, 100, 100, 255]);
        // Only what lies within the outline.
        let r = [Rectangle {
            x: 11,
            y: 5,
            width: 1,
            height: 1,
        }];
        blend(
            &mut out,
            &[9; 12],
            [0, 0, 3, 1],
            [10, 5],
            true,
            255,
            Some(&r),
        );
        assert_eq!(out.rgba[4..8], [9, 9, 9, 255]);
        assert_eq!(out.rgba[8..], [100, 100, 100, 255]);
    }
}
