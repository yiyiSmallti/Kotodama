//! Windows: layered windows, which are as see-through as their picture says.

use std::mem::{size_of, zeroed};
use std::ptr::{null, null_mut};
use std::time::{Duration, Instant};

use anyhow::{bail, ensure, Result};
use tracing::debug;
use windows_sys::w;
use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Graphics::Dwm::DwmFlush;
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::HiDpi::GetDpiForWindow;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, GetCapture, ReleaseCapture, SetCapture, VK_LBUTTON, VK_RBUTTON,
};
use windows_sys::Win32::UI::WindowsAndMessaging::*;

use super::raises::Raises;
use super::{cover, Event, Place, Sheet, SHEETS};
use crate::paint::Bitmap;
use crate::scene::Rect;

/// They lie on top of everything, never take the keyboard, and are in no list of windows. Clicks
/// go through.
const STYLE: WINDOW_EX_STYLE =
    WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOPMOST | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW;

#[derive(Clone, Copy)]
struct Win {
    id: HWND,
    at: [i32; 2],
    shown: bool,
}

pub struct Desk {
    /// From the lowest to the topmost, see [`Sheet`].
    wins: [Win; SHEETS],
    place: Place,
    density: f32,
    easel: Easel,
    /// Where on the monitor the island takes clicks.
    caught: Option<[i32; 4]>,
    pressed: bool,
    over: bool,
    looked: Instant,
    raises: Raises,
    /// What the model's clicks bear.
    mark: u32,
}

/// A picture that lies where the system can take it from.
struct Easel {
    dc: HDC,
    picture: HBITMAP,
    px: *mut u8,
    size: [u32; 2],
}

impl Easel {
    fn new() -> Result<Self> {
        let dc = unsafe { CreateCompatibleDC(null_mut()) };
        ensure!(!dc.is_null(), "no device to draw on");
        Ok(Self {
            dc,
            picture: null_mut(),
            px: null_mut(),
            size: [0; 2],
        })
    }

    fn put(&mut self, b: &Bitmap) -> Result<()> {
        let row = b.w as usize * 4;
        if b.w > self.size[0] || b.h > self.size[1] {
            let [w, h] = [b.w.max(self.size[0]), b.h.max(self.size[1])];
            let mut info: BITMAPINFO = unsafe { zeroed() };
            info.bmiHeader = BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w as i32,
                // The first row is at the top.
                biHeight: -(h as i32),
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB,
                ..info.bmiHeader
            };
            let mut px = null_mut();
            let picture =
                unsafe { CreateDIBSection(self.dc, &info, DIB_RGB_COLORS, &mut px, null_mut(), 0) };
            ensure!(!picture.is_null(), "no memory for a picture");
            unsafe {
                SelectObject(self.dc, picture);
                DeleteObject(self.picture);
            }
            (self.picture, self.px, self.size) = (picture, px.cast(), [w, h]);
        }
        let stride = self.size[0] as usize * 4;
        // Nothing of the last one may still be on its way to a window.
        unsafe { GdiFlush() };
        for (y, line) in b.px.chunks_exact(row).enumerate() {
            unsafe { self.px.add(y * stride).copy_from(line.as_ptr(), row) };
        }
        Ok(())
    }
}

impl Drop for Easel {
    fn drop(&mut self) {
        unsafe {
            DeleteDC(self.dc);
            DeleteObject(self.picture);
        }
    }
}

fn wrong(what: &str) -> anyhow::Error {
    anyhow::anyhow!("{what}: {}", std::io::Error::last_os_error())
}

impl Drop for Desk {
    fn drop(&mut self) {
        for w in &self.wins {
            unsafe { DestroyWindow(w.id) };
        }
    }
}

impl Desk {
    /// Opens the windows, still hidden. `force`: even if they are in pictures of the screen.
    pub fn open(place: Place, force: bool, mark: u32) -> Result<Self> {
        let me = unsafe { GetModuleHandleW(null()) };
        let class = WNDCLASSW {
            lpfnWndProc: Some(DefWindowProcW),
            hInstance: me,
            hCursor: unsafe { LoadCursorW(null_mut(), IDC_ARROW) },
            lpszClassName: w!("kotodama"),
            ..unsafe { zeroed() }
        };
        // It is there already if this is not the first time.
        unsafe { RegisterClassW(&class) };
        let mut desk = Self {
            wins: [Win {
                id: null_mut(),
                at: [0; 2],
                shown: false,
            }; SHEETS],
            place,
            density: 1.0,
            easel: Easel::new()?,
            caught: None,
            pressed: false,
            over: false,
            looked: Instant::now(),
            raises: Raises::default(),
            mark,
        };
        for (i, w) in desk.wins.iter_mut().enumerate() {
            let style = if i == Sheet::Dismiss as usize {
                STYLE & !WS_EX_TRANSPARENT
            } else {
                STYLE
            };
            w.id = unsafe {
                CreateWindowExW(
                    style,
                    w!("kotodama"),
                    w!("Kotodama"),
                    WS_POPUP,
                    place.x,
                    place.y,
                    1,
                    1,
                    null_mut(),
                    null_mut(),
                    me,
                    null(),
                )
            };
            ensure!(!w.id.is_null(), wrong("opening a window"));
            // Pictures of the screen show what is below.
            let out = unsafe { SetWindowDisplayAffinity(w.id, WDA_EXCLUDEFROMCAPTURE) } != 0;
            if !out && !force {
                bail!(
                    "this Windows would show the model the overlay instead of what is under it \
                     (version 2004 of Windows 10 and later ones do not); set `overlay = \"on\"` \
                     to use it all the same"
                );
            }
        }
        let dpi = unsafe { GetDpiForWindow(desk.wins[0].id) };
        desk.density = (dpi.max(96) as f32 / 96.0).min(4.0);
        debug!(density = desk.density, "overlay windows ready");
        Ok(desk)
    }

    /// Our windows.
    pub fn windows(&self) -> Vec<u32> {
        self.wins.iter().map(|w| w.id as usize as u32).collect()
    }

    pub fn density(&self) -> f32 {
        self.density
    }

    /// Where the island hangs, in logical pixels.
    pub fn top(&self) -> f32 {
        5.0
    }

    /// The system asks for as little motion as possible.
    pub fn calm(&self) -> bool {
        let mut moves: windows_sys::core::BOOL = 1;
        let to = (&raw mut moves).cast();
        unsafe { SystemParametersInfoW(SPI_GETCLIENTAREAANIMATION, 0, to, 0) };
        moves == 0
    }

    pub fn pump(&mut self, out: &mut Vec<Event>, track: bool) -> Result<Option<[i32; 2]>> {
        let isle = self.wins[Sheet::Isle as usize].id;
        let close = self.wins[Sheet::Dismiss as usize].id;
        let mut m: MSG = unsafe { zeroed() };
        while unsafe { PeekMessageW(&mut m, null_mut(), 0, 0, PM_REMOVE) } != 0 {
            if m.hwnd == close
                && matches!(m.message, WM_LBUTTONDOWN | WM_LBUTTONUP)
                && unsafe { GetMessageExtraInfo() } as u32 != self.mark
            {
                out.push(Event::Dismiss {
                    at: [m.pt.x - self.place.x, m.pt.y - self.place.y],
                    down: m.message == WM_LBUTTONDOWN,
                });
            } else if m.hwnd == isle && unsafe { GetMessageExtraInfo() } as u32 != self.mark {
                match m.message {
                    WM_LBUTTONDOWN => {
                        unsafe { SetCapture(isle) };
                        self.pressed = true;
                        out.push(Event::Down(self.logical(m.pt)));
                    }
                    WM_MOUSEMOVE if self.pressed => out.push(Event::Drag(self.logical(m.pt))),
                    WM_LBUTTONUP if self.pressed => {
                        self.release();
                        out.push(Event::Up(self.logical(m.pt)));
                    }
                    WM_RBUTTONDOWN if !self.pressed => out.push(Event::Clear),
                    _ => {}
                }
            }
            unsafe { DispatchMessageW(&m) };
        }
        let mut at = POINT { x: 0, y: 0 };
        let located = unsafe { GetCursorPos(&mut at) } != 0;
        if self.pressed {
            // A non-activating window can lose capture outside its bounds.
            // Never synthesize a click when the release was lost.
            let primary = if unsafe { GetSystemMetrics(SM_SWAPBUTTON) } != 0 {
                VK_RBUTTON
            } else {
                VK_LBUTTON
            };
            if !located || unsafe { GetCapture() } != isle {
                self.release();
                out.push(Event::Cancel);
            } else if unsafe { GetAsyncKeyState(primary.into()) } >= 0 {
                self.release();
                out.push(Event::EndDrag(self.logical(at)));
            } else {
                out.push(Event::Drag(self.logical(at)));
            }
        }
        let over = located
            && self.caught.is_some_and(|[x, y, w, h]| {
                let (px, py) = (at.x - self.place.x, at.y - self.place.y);
                (x..x + w).contains(&px) && (y..y + h).contains(&py)
            });
        if over {
            out.push(Event::Over(Some(self.logical(at))));
        } else if self.over {
            out.push(Event::Over(None));
        }
        self.over = over;
        if self.looked.elapsed() > Duration::from_millis(200) {
            self.looked = Instant::now();
            self.surface();
        }
        Ok((track && located).then_some([at.x - self.place.x, at.y - self.place.y]))
    }

    /// Sleeps for at most `nap`.
    pub fn wait(&mut self, nap: Duration) {
        std::thread::sleep(nap);
    }

    fn logical(&self, at: POINT) -> [f32; 2] {
        [
            (at.x - self.place.x) as f32 / self.density,
            (at.y - self.place.y) as f32 / self.density,
        ]
    }

    fn release(&mut self) {
        self.pressed = false;
        if unsafe { GetCapture() } == self.wins[Sheet::Isle as usize].id {
            unsafe { ReleaseCapture() };
        }
    }

    /// Comes up above windows that insist on being on top, too, and were opened since.
    fn surface(&mut self) {
        let mut left = self.wins.iter().filter(|w| w.shown).count();
        let mut w = unsafe { GetTopWindow(null_mut()) };
        while left > 0 && !w.is_null() {
            if self.wins.iter().any(|m| m.shown && m.id == w) {
                left -= 1;
            } else if unsafe { IsWindowVisible(w) } != 0 {
                break;
            }
            w = unsafe { GetWindow(w, GW_HWNDNEXT) };
        }
        if left > 0 && self.raises.may() {
            let keep = SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE;
            for w in &self.wins {
                unsafe { SetWindowPos(w.id, HWND_TOPMOST, 0, 0, 0, 0, keep) };
            }
        }
    }

    /// Moves a window; `at` is in device pixels of the monitor.
    pub fn slide(&mut self, sheet: Sheet, at: [i32; 2]) -> Result<()> {
        let w = &mut self.wins[sheet as usize];
        if w.at != at {
            w.at = at;
            let (x, y) = (self.place.x + at[0], self.place.y + at[1]);
            let keep = SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE;
            let ok = unsafe { SetWindowPos(w.id, null_mut(), x, y, 0, 0, keep) };
            ensure!(ok != 0, wrong("moving a window"));
        }
        Ok(())
    }

    /// Shows a picture in a window as large as the picture.
    pub fn put(&mut self, sheet: Sheet, at: [i32; 2], b: &Bitmap) -> Result<()> {
        self.easel.put(b)?;
        let isle = self.wins[Sheet::Isle as usize].id;
        let close = self.wins[Sheet::Dismiss as usize];
        let w = &mut self.wins[sheet as usize];
        w.at = at;
        let to = POINT {
            x: self.place.x + at[0],
            y: self.place.y + at[1],
        };
        let size = SIZE {
            cx: b.w as i32,
            cy: b.h as i32,
        };
        let from = POINT { x: 0, y: 0 };
        let blend = BLENDFUNCTION {
            BlendOp: AC_SRC_OVER as u8,
            BlendFlags: 0,
            SourceConstantAlpha: 255,
            AlphaFormat: AC_SRC_ALPHA as u8,
        };
        let (none, dc) = (null_mut(), self.easel.dc);
        let ok =
            unsafe { UpdateLayeredWindow(w.id, none, &to, &size, dc, &from, 0, &blend, ULW_ALPHA) };
        ensure!(ok != 0, wrong("drawing a window"));
        if !w.shown {
            if matches!(sheet, Sheet::Annotations | Sheet::Dismiss) {
                // A newly shown topmost window must never cover the approval
                // buttons, even for the first frame after clearing guidance.
                let flags = SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW;
                let above = if sheet == Sheet::Annotations && close.shown {
                    close.id
                } else {
                    isle
                };
                let ok = unsafe { SetWindowPos(w.id, above, 0, 0, 0, 0, flags) };
                ensure!(ok != 0, wrong("showing annotations beneath the island"));
            } else {
                unsafe { ShowWindow(w.id, SW_SHOWNOACTIVATE) };
            }
            w.shown = true;
        }
        Ok(())
    }

    pub fn hide(&mut self, sheet: Sheet) -> Result<()> {
        let w = &mut self.wins[sheet as usize];
        if w.shown {
            w.shown = false;
            unsafe { ShowWindow(w.id, SW_HIDE) };
            if sheet == Sheet::Dismiss {
                unsafe { DwmFlush() };
            }
        }
        Ok(())
    }

    /// Has the island take clicks in `area`, as far as something of it shows there.
    pub fn catch(&mut self, area: Option<Rect>) -> Result<Option<[i32; 4]>> {
        let isle = self.wins[Sheet::Isle as usize];
        let want = area.filter(|_| isle.shown).map(|r| cover(r, self.density));
        if want.is_none() && self.pressed {
            self.release();
        }
        if want.is_some() != self.caught.is_some() {
            let through = if want.is_some() { WS_EX_TRANSPARENT } else { 0 };
            let style = STYLE & !through;
            unsafe { SetWindowLongPtrW(isle.id, GWL_EXSTYLE, style as isize) };
            if want.is_none() {
                // Clicks go by what was on the screen last.
                unsafe { DwmFlush() };
            }
        }
        self.caught = want;
        Ok(want)
    }
}
