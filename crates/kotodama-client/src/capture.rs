//! Screen sources.

use kotodama_media::RawFrame;
use kotodama_proto::Size;

/// Something that can produce full-display frames.
pub trait ScreenSource: Send {
    /// Physical pixel size of the display (the coordinate space actions map to).
    fn size(&self) -> Size;
    fn capture(&mut self) -> anyhow::Result<RawFrame>;
}

/// A moving test pattern: lets the whole pipeline run on machines without a
/// display (CI, containers) and gives the change detector something to see.
pub struct SyntheticScreen {
    size: Size,
    tick: u32,
}

impl SyntheticScreen {
    pub fn new(width: u32, height: u32) -> Self {
        Self {
            size: Size::new(width, height),
            tick: 0,
        }
    }
}

impl ScreenSource for SyntheticScreen {
    fn size(&self) -> Size {
        self.size
    }

    fn capture(&mut self) -> anyhow::Result<RawFrame> {
        let (w, h) = (self.size.width, self.size.height);
        let mut f = RawFrame::solid(w, h, [32, 36, 44]);
        // A box that moves one step every 10 captures, so most frames are static.
        let step = self.tick / 10;
        self.tick += 1;
        let bw = (w / 8).max(1);
        let bh = (h / 8).max(1);
        let x0 = (step * bw / 2) % (w - bw + 1);
        let y0 = h / 2 - bh / 2;
        for y in y0..y0 + bh {
            for x in x0..x0 + bw {
                let i = ((y * w + x) * 4) as usize;
                f.rgba[i..i + 3].copy_from_slice(&[220, 120, 40]);
            }
        }
        Ok(f)
    }
}

#[cfg(feature = "native")]
pub use native::NativeScreen;

#[cfg(feature = "native")]
mod native {
    use super::*;
    use anyhow::Context;

    /// Captures one monitor with xcap (macOS, Windows, X11/Wayland on Linux).
    pub struct NativeScreen {
        monitor: Monitor,
        size: Size,
    }

    /// `xcap::Monitor`, movable to the capture thread on every platform.
    struct Monitor(xcap::Monitor);

    // SAFETY: on Windows the monitor holds an HMONITOR, an identifier that is not
    // tied to the thread that obtained it (xcap creates its device contexts per
    // capture). Elsewhere `xcap::Monitor` is already `Send`.
    #[cfg(windows)]
    unsafe impl Send for Monitor {}

    impl std::ops::Deref for Monitor {
        type Target = xcap::Monitor;
        fn deref(&self) -> &xcap::Monitor {
            &self.0
        }
    }

    impl NativeScreen {
        /// `index` picks a monitor; `None` = primary.
        pub fn open(index: Option<usize>) -> anyhow::Result<Self> {
            let monitors = xcap::Monitor::all().context("listing monitors")?;
            let monitor = match index {
                Some(i) => monitors
                    .into_iter()
                    .nth(i)
                    .context("no monitor with that index")?,
                None => {
                    let mut primary = None;
                    let mut first = None;
                    for m in monitors {
                        if m.is_primary().unwrap_or(false) {
                            primary = Some(m);
                            break;
                        }
                        first.get_or_insert(m);
                    }
                    primary.or(first).context("no monitors found")?
                }
            };
            // Capture once to learn the real pixel size (HiDPI capture is in device pixels).
            let probe = monitor
                .capture_image()
                .context("capturing screen (screen-recording permission?)")?;
            let size = Size::new(probe.width(), probe.height());
            Ok(Self {
                monitor: Monitor(monitor),
                size,
            })
        }

        /// Logical-to-physical factor; input drivers on macOS work in logical points.
        pub fn scale_factor(&self) -> f32 {
            self.monitor.scale_factor().unwrap_or(1.0)
        }

        pub fn origin(&self) -> (i32, i32) {
            (self.monitor.x().unwrap_or(0), self.monitor.y().unwrap_or(0))
        }
    }

    impl ScreenSource for NativeScreen {
        fn size(&self) -> Size {
            self.size
        }

        fn capture(&mut self) -> anyhow::Result<RawFrame> {
            let img = self.monitor.capture_image()?;
            let (w, h) = (img.width(), img.height());
            Ok(RawFrame::new(w, h, img.into_raw()))
        }
    }
}
