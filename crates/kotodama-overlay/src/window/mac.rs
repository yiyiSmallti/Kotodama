//! macOS: panels that never come to the front and never take the keyboard, each with a picture.

use std::ptr::null;
use std::time::Duration;

use anyhow::{Context, Result};
use kotodama_media::RawFrame;
use objc2::rc::{autoreleasepool, Retained};
use objc2::runtime::{NSObjectProtocol, ProtocolObject};
use objc2::{sel, MainThreadMarker, MainThreadOnly};
use objc2_app_kit::*;
use objc2_core_foundation::{CFData, CFRetained, CGPoint, CGRect, CGSize};
use objc2_core_graphics::*;
use objc2_foundation::{ns_string, NSActivityOptions, NSDate, NSDefaultRunLoopMode, NSProcessInfo};
use objc2_quartz_core::{CALayer, CATransaction};
use tracing::debug;

use super::{cover, Event, Place, Sheet, SHEETS};
use crate::paint::Bitmap;
use crate::scene::Rect;

/// Above menus, the Dock and whatever else programs show, as screen savers are.
const LEVEL: isize = 1000;

/// The island's window has room for all it may say (in points), so that its size need not change
/// together with the picture.
const ISLE: [f64; 2] = [560.0, 360.0];

struct Win {
    panel: Retained<NSPanel>,
    picture: Retained<CALayer>,
    /// Left, top, right and bottom on the monitor, in points.
    frame: [f64; 4],
    shown: bool,
}

pub struct Desk {
    app: Retained<NSApplication>,
    /// From the lowest to the topmost. Only the dismiss sheet is interactive.
    wins: Vec<Win>,
    /// Takes the clicks that the island wants. It cannot be seen.
    pad: Retained<NSPanel>,
    /// Lies under all of them, and cannot be seen either: what is below it is the desktop.
    floor: Retained<NSPanel>,
    colors: CFRetained<CGColorSpace>,
    place: Place,
    density: f64,
    /// Height of the first screen in points; the system counts from its bottom.
    high: f64,
    top: f32,
    /// Where on the monitor the island takes clicks.
    caught: Option<[i32; 4]>,
    over: bool,
    /// What the model's clicks bear.
    mark: u32,
    /// Programs without a window of the usual kind would be put to sleep now and then.
    _awake: Retained<ProtocolObject<dyn NSObjectProtocol>>,
}

impl Drop for Desk {
    fn drop(&mut self) {
        let all = self.wins.iter().map(|w| &w.panel);
        for panel in all.chain([&self.pad, &self.floor]) {
            panel.orderOut(None);
            panel.close();
        }
    }
}

fn panel(main: MainThreadMarker, level: isize) -> Retained<NSPanel> {
    let p = NSPanel::initWithContentRect_styleMask_backing_defer(
        NSPanel::alloc(main),
        CGRect::new(CGPoint::new(0.0, 0.0), CGSize::new(1.0, 1.0)),
        NSWindowStyleMask::Borderless | NSWindowStyleMask::NonactivatingPanel,
        NSBackingStoreType::Buffered,
        false,
    );
    unsafe { p.setReleasedWhenClosed(false) };
    p.setOpaque(false);
    p.setBackgroundColor(Some(&NSColor::clearColor()));
    p.setHasShadow(false);
    p.setHidesOnDeactivate(false);
    p.setIgnoresMouseEvents(true);
    p.setLevel(level);
    p.setAnimationBehavior(NSWindowAnimationBehavior::None);
    p.setCollectionBehavior(
        NSWindowCollectionBehavior::CanJoinAllSpaces
            | NSWindowCollectionBehavior::Stationary
            | NSWindowCollectionBehavior::FullScreenAuxiliary
            | NSWindowCollectionBehavior::IgnoresCycle,
    );
    p
}

/// What happens in `f` shows at once, and in one piece.
fn at_once(f: impl FnOnce()) {
    CATransaction::begin();
    CATransaction::setDisableActions(true);
    f();
    CATransaction::commit();
}

impl Desk {
    /// Opens the windows, still hidden. Nobody has to `force` anything here: [`Eye`] sees what is
    /// below them.
    pub fn open(place: Place, _force: bool, mark: u32) -> Result<Self> {
        let main = MainThreadMarker::new().context("only the main thread may open windows")?;
        let app = NSApplication::sharedApplication(main);
        // No icon in the Dock and no menu bar.
        app.setActivationPolicy(NSApplicationActivationPolicy::Accessory);
        app.finishLaunching();

        let screens = NSScreen::screens(main);
        let high = screens.firstObject().context("there is no screen")?;
        let high = high.frame().size.height;
        let ours = screens.iter().find(|s| {
            let f = s.frame();
            let y = high - f.origin.y - f.size.height;
            (f.origin.x - f64::from(place.x)).abs() < 1.0 && (y - f64::from(place.y)).abs() < 1.0
        });
        let screen = ours.context("the monitor is gone")?;
        // Around the camera of newer laptops there is no screen.
        let notch = if screen.respondsToSelector(sel!(safeAreaInsets)) {
            screen.safeAreaInsets().top as f32
        } else {
            0.0
        };
        // The menu bar, unless it hides itself: what is in it is the user's, to see and to click.
        let (whole, free) = (screen.frame(), screen.visibleFrame());
        let bar = whole.origin.y + whole.size.height - free.origin.y - free.size.height;
        let taken = notch.max(bar as f32);
        let density = f64::from(place.w) / screen.frame().size.width;

        let mut wins = Vec::new();
        for i in 0..SHEETS {
            let panel = panel(main, LEVEL + 1 + i as isize);
            let (ground, picture) = (CALayer::layer(), CALayer::layer());
            ground.addSublayer(&picture);
            picture.setContentsScale(density);
            let view = panel.contentView().context("a window without a view")?;
            view.setLayer(Some(&ground));
            view.setWantsLayer(true);
            wins.push(Win {
                panel,
                picture,
                frame: [0.0; 4],
                shown: false,
            });
        }
        let middle = (screen.frame().size.width / 2.0).round();
        wins[Sheet::Isle as usize].frame =
            [middle - ISLE[0] / 2.0, 0.0, middle + ISLE[0] / 2.0, ISLE[1]];

        let desk = Self {
            app,
            wins,
            pad: panel(main, LEVEL + 1 + SHEETS as isize),
            floor: panel(main, LEVEL),
            colors: CGColorSpace::with_name(Some(unsafe { kCGColorSpaceSRGB }))
                .context("no colors")?,
            place,
            density,
            high,
            top: if taken > 0.0 { taken + 6.0 } else { 5.0 },
            caught: None,
            over: false,
            mark,
            _awake: NSProcessInfo::processInfo().beginActivityWithOptions_reason(
                NSActivityOptions::UserInitiatedAllowingIdleSystemSleep
                    | NSActivityOptions::LatencyCritical,
                ns_string!("watches the screen and listens"),
            ),
        };
        desk.lay(&desk.floor, [0.0, 0.0, 1.0, 1.0]);
        desk.floor.orderFrontRegardless();
        let isle = &desk.wins[Sheet::Isle as usize];
        desk.lay(&isle.panel, isle.frame);
        // Clicks count where nothing can be seen only if this is said.
        desk.pad.setIgnoresMouseEvents(false);
        desk.wins[Sheet::Dismiss as usize]
            .panel
            .setIgnoresMouseEvents(false);
        debug!(density, notch, bar, "overlay windows ready");
        Ok(desk)
    }

    /// Our windows, the lowest first.
    pub fn windows(&self) -> Vec<u32> {
        let wins = self.wins.iter().map(|w| &w.panel);
        let all = [&self.floor].into_iter().chain(wins).chain([&self.pad]);
        all.map(|p| p.windowNumber() as u32).collect()
    }

    pub fn density(&self) -> f32 {
        self.density as f32
    }

    /// Where the island hangs, in logical pixels.
    pub fn top(&self) -> f32 {
        self.top
    }

    /// The system asks for as little motion as possible.
    pub fn calm(&self) -> bool {
        NSWorkspace::sharedWorkspace().accessibilityDisplayShouldReduceMotion()
    }

    pub fn pump(&mut self, out: &mut Vec<Event>, track: bool) -> Result<Option<[i32; 2]>> {
        autoreleasepool(|_| {
            let close = &self.wins[Sheet::Dismiss as usize].panel;
            let pixels = |p: [f32; 2]| p.map(|v| (v * self.density as f32).floor() as i32);
            while let Some(e) = self.next(None, true) {
                let dismiss = e.windowNumber() == close.windowNumber();
                if !dismiss && e.windowNumber() != self.pad.windowNumber() {
                    self.app.sendEvent(&e);
                } else if matches!(
                    e.r#type(),
                    NSEventType::LeftMouseDown
                        | NSEventType::LeftMouseDragged
                        | NSEventType::LeftMouseUp
                        | NSEventType::RightMouseDown
                ) {
                    let sent = e.CGEvent();
                    let field = CGEventField::EventSourceUserData;
                    if CGEvent::integer_value_field(sent.as_deref(), field) == i64::from(self.mark)
                    {
                        debug!("a click of the model's came to the overlay");
                        continue;
                    }
                    // The pad itself moves during a drag. Use the event's global
                    // screen position, even for events queued before that move.
                    let at = if let Some(ref sent) = sent {
                        let p = CGEvent::location(Some(sent));
                        [
                            p.x as f32 - self.place.x as f32,
                            p.y as f32 - self.place.y as f32,
                        ]
                    } else {
                        let panel = if dismiss { close } else { &self.pad };
                        let (corner, at) = (panel.frame().origin, e.locationInWindow());
                        self.logical(corner.x + at.x, corner.y + at.y)
                    };
                    if dismiss {
                        if matches!(
                            e.r#type(),
                            NSEventType::LeftMouseDown | NSEventType::LeftMouseUp
                        ) && !e.modifierFlags().contains(NSEventModifierFlags::Control)
                        {
                            out.push(Event::Dismiss {
                                at: pixels(at),
                                down: e.r#type() == NSEventType::LeftMouseDown,
                            });
                        }
                        continue;
                    }
                    out.push(match e.r#type() {
                        NSEventType::LeftMouseDown
                            if e.modifierFlags().contains(NSEventModifierFlags::Control) =>
                        {
                            Event::Clear
                        }
                        NSEventType::LeftMouseDown => Event::Down(at),
                        NSEventType::LeftMouseDragged => Event::Drag(at),
                        NSEventType::LeftMouseUp => Event::Up(at),
                        _ => Event::Clear,
                    });
                }
            }
            let at = NSEvent::mouseLocation();
            let at = self.logical(at.x, at.y);
            let over = self.caught.is_some_and(|[x, y, w, h]| {
                let [px, py] = pixels(at);
                (x..x + w).contains(&px) && (y..y + h).contains(&py)
            });
            if over {
                out.push(Event::Over(Some(at)));
            } else if self.over {
                out.push(Event::Over(None));
            }
            self.over = over;
            Ok(track.then(|| pixels(at)))
        })
    }

    /// Sleeps for at most `nap`, or until something happens.
    pub fn wait(&mut self, nap: Duration) {
        autoreleasepool(|_| {
            let until = NSDate::dateWithTimeIntervalSinceNow(nap.as_secs_f64());
            self.next(Some(&until), false);
        });
    }

    fn next(&self, until: Option<&NSDate>, take: bool) -> Option<Retained<NSEvent>> {
        let mode = unsafe { NSDefaultRunLoopMode };
        let any = NSEventMask::Any;
        let app = &self.app;
        app.nextEventMatchingMask_untilDate_inMode_dequeue(any, until, mode, take)
    }

    /// From the system's point on the screen to one on the monitor.
    fn logical(&self, x: f64, y: f64) -> [f32; 2] {
        [
            (x - f64::from(self.place.x)) as f32,
            (self.high - y - f64::from(self.place.y)) as f32,
        ]
    }

    /// Lays a window over a part of the monitor.
    fn lay(&self, panel: &NSPanel, [x0, y0, x1, y1]: [f64; 4]) {
        let (x, y) = (f64::from(self.place.x), f64::from(self.place.y));
        let corner = CGPoint::new(x + x0, self.high - y - y1);
        panel.setFrame_display(CGRect::new(corner, CGSize::new(x1 - x0, y1 - y0)), false);
    }

    /// Where in points something is that lies `at` this pixel. The pointer's window goes from one
    /// whole point to the next: windows lie nowhere else.
    fn spot(&self, sheet: Sheet, at: [i32; 2]) -> [f64; 2] {
        at.map(|v| {
            let v = f64::from(v) / self.density;
            if sheet == Sheet::Tip {
                v.round()
            } else {
                v
            }
        })
    }

    /// Moves a window; `at` is in device pixels of the monitor.
    pub fn slide(&mut self, sheet: Sheet, at: [i32; 2]) -> Result<()> {
        let [x, y] = self.spot(sheet, at);
        let w = &self.wins[sheet as usize];
        let [x0, y0, x1, y1] = w.frame;
        let frame = [x, y, x + x1 - x0, y + y1 - y0];
        if w.frame != frame {
            self.lay(&w.panel, frame);
            self.wins[sheet as usize].frame = frame;
        }
        Ok(())
    }

    /// Shows a picture in a window that is large enough for it.
    pub fn put(&mut self, sheet: Sheet, at: [i32; 2], b: &Bitmap) -> Result<()> {
        let image = self.image(b).context("no memory for a picture")?;
        let [x, y] = self.spot(sheet, at);
        let [w, h] = [b.w, b.h].map(|v| f64::from(v) / self.density);
        let win = &self.wins[sheet as usize];
        let mut frame = [x.floor(), y.floor(), (x + w).ceil(), (y + h).ceil()];
        if sheet == Sheet::Isle {
            let [x0, y0, x1, y1] = win.frame;
            // Move the reserved space with the island. Taking the union of
            // all previous positions would grow a monitor-wide backing store.
            let width = (x1 - x0).max(frame[2] - frame[0]);
            let left = x0.clamp(frame[2] - width, frame[0]);
            frame = [left, frame[1].min(y0), left + width, frame[3].max(y1)];
        }
        autoreleasepool(|_| {
            at_once(|| {
                if win.frame != frame {
                    self.lay(&win.panel, frame);
                }
                // In a window the system counts from the bottom, too.
                let corner = CGPoint::new(x - frame[0], frame[3] - y - h);
                win.picture.setFrame(CGRect::new(corner, CGSize::new(w, h)));
                unsafe { win.picture.setContents(Some(image.as_ref())) };
            });
            if !win.shown {
                win.panel.orderFrontRegardless();
            }
        });
        let win = &mut self.wins[sheet as usize];
        (win.frame, win.shown) = (frame, true);
        Ok(())
    }

    fn image(&self, b: &Bitmap) -> Option<CFRetained<CGImage>> {
        let data = CFData::from_bytes(&b.px[..(b.w * b.h * 4) as usize]);
        let kind = CGImageAlphaInfo::PremultipliedFirst.0 | CGImageByteOrderInfo::Order32Little.0;
        unsafe {
            CGImage::new(
                b.w as usize,
                b.h as usize,
                8,
                32,
                b.w as usize * 4,
                Some(&self.colors),
                CGBitmapInfo::from_bits_retain(kind),
                CGDataProvider::with_cf_data(Some(&data)).as_deref(),
                null(),
                false,
                CGColorRenderingIntent::RenderingIntentDefault,
            )
        }
    }

    pub fn hide(&mut self, sheet: Sheet) -> Result<()> {
        let w = &mut self.wins[sheet as usize];
        if w.shown {
            w.shown = false;
            w.panel.orderOut(None);
            if sheet == Sheet::Dismiss {
                CATransaction::flush();
            }
        }
        Ok(())
    }

    /// Has the island take clicks in `area`.
    pub fn catch(&mut self, area: Option<Rect>) -> Result<Option<[i32; 4]>> {
        let want = area.map(|r| cover(r, self.density as f32));
        if want != self.caught {
            if let Some([x, y, w, h]) = want {
                let [x, y, w, h] = [x, y, w, h].map(|v| f64::from(v) / self.density);
                let frame = [x.floor(), y.floor(), (x + w).ceil(), (y + h).ceil()];
                self.lay(&self.pad, frame);
                if self.caught.is_none() {
                    self.pad.orderFrontRegardless();
                }
            } else {
                self.pad.orderOut(None);
            }
            CATransaction::flush();
        }
        self.caught = want;
        Ok(want)
    }
}

/// Takes pictures of the desktop without the overlay on it.
pub struct Eye {
    /// The lowest window of the overlay.
    floor: u32,
    area: CGRect,
}

impl Eye {
    /// `windows` are the overlay's, the lowest first.
    pub fn open(place: Place, windows: &[u32]) -> Result<Self> {
        let floor = *windows.first().context("there is no overlay")?;
        let within = CGPoint::new(f64::from(place.x) + 0.5, f64::from(place.y) + 0.5);
        let (mut monitor, mut n) = (0, 0);
        unsafe { CGGetDisplaysWithPoint(within, 1, &mut monitor, &mut n) };
        anyhow::ensure!(n > 0, "the monitor is gone");
        Ok(Self {
            floor,
            area: CGDisplayBounds(monitor),
        })
    }

    pub fn look(&mut self) -> Result<RawFrame> {
        let below = CGWindowListOption::OptionOnScreenBelowWindow;
        let plain = CGWindowImageOption::Default;
        #[allow(deprecated)] // Its successor has to be asked days in advance, so to say.
        let image = CGWindowListCreateImage(self.area, below, self.floor, plain);
        let image = image.context("the system gives no picture of the screen")?;
        let image = Some(&*image);
        let (w, h) = (CGImage::width(image), CGImage::height(image));
        let from = CGImage::data_provider(image);
        let data = CGDataProvider::data(from.as_deref()).context("an empty picture")?;
        // Blue, green, red, and rows that may be longer than they are wide.
        let px = unsafe { data.as_bytes_unchecked() };
        unpack(px, w, h, CGImage::bytes_per_row(image))
    }
}

// Give the compiler a fixed output slice per row for vectorized BGRA → RGBA.
fn unpack(px: &[u8], w: usize, h: usize, stride: usize) -> Result<RawFrame> {
    let row_bytes = w.checked_mul(4).context("invalid screen width")?;
    anyhow::ensure!(
        row_bytes > 0 && h > 0 && stride >= row_bytes && px.len() / stride >= h,
        "incomplete screen image"
    );
    let mut rgba = vec![0; row_bytes * h];
    for (row, dst) in px
        .chunks_exact(stride)
        .zip(rgba.chunks_exact_mut(row_bytes))
    {
        let src = row[..row_bytes].as_chunks::<4>().0;
        for (d, &[b, g, r, _]) in dst.as_chunks_mut::<4>().0.iter_mut().zip(src) {
            *d = [r, g, b, 255];
        }
    }
    Ok(RawFrame::new(w as u32, h as u32, rgba))
}

#[test]
fn screen_rows_drop_padding_and_ignore_unused_alpha() {
    let data = [3, 2, 1, 0, 9, 9, 9, 9, 6, 5, 4, 19, 9, 9, 9, 9];
    assert_eq!(
        unpack(&data, 1, 2, 8).unwrap().rgba,
        [1, 2, 3, 255, 4, 5, 6, 255]
    );
    assert!(unpack(&data[..8], 1, 2, 8).is_err());
    assert!(unpack(&data, 1, 2, 0).is_err());
}
