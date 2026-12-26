//! The windows the overlay lives in, and what it learns from the desktop.
//!
//! Only the island and a separate, small dismissal button receive input.
//! The annotation artwork always remains click-through.

use crate::scene::Rect;

#[cfg(target_os = "linux")]
mod eye;
#[cfg(target_os = "macos")]
mod mac;
#[cfg(not(target_os = "macos"))]
mod raises;
#[cfg(windows)]
mod win;
#[cfg(target_os = "linux")]
mod x11;

#[cfg(target_os = "macos")]
pub use mac::{Desk, Eye};
#[cfg(windows)]
pub use win::Desk;
#[cfg(target_os = "linux")]
pub use {eye::Eye, x11::Desk};

/// The monitor the overlay lies on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Place {
    /// Top left corner, in the units the system positions windows in.
    pub x: i32,
    pub y: i32,
    /// Size in pixels.
    pub w: u32,
    pub h: u32,
}

/// The windows, from the lowest to the topmost.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Sheet {
    Annotations,
    Top,
    Right,
    Bottom,
    Left,
    Dismiss,
    Isle,
    Mark,
    Tip,
}
pub const SHEETS: usize = Sheet::Tip as usize + 1;
pub const SIDES: [Sheet; 4] = [Sheet::Top, Sheet::Right, Sheet::Bottom, Sheet::Left];

/// Something happened to a window.
#[derive(Clone, Copy, Debug, PartialEq)]
// Only on X11 can the last two happen.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub enum Event {
    /// Never route this press or release to the island. Device pixels.
    Dismiss {
        at: [i32; 2],
        down: bool,
    },
    /// A primary press on the island, in logical pixels of the monitor.
    Down([f32; 2]),
    Drag([f32; 2]),
    Up([f32; 2]),
    /// The physical button went up but we missed the release event. Only
    /// an existing drag may finish. Never infer a click from a poll.
    #[cfg(windows)]
    EndDrag([f32; 2]),
    Cancel,
    /// Secondary press on the island. Never answers a question.
    Clear,
    /// The pointer is over the island, or left it.
    Over(Option<[f32; 2]>),
    /// See-through windows stopped to work: everything is hidden.
    Lost,
    /// They work again.
    Back,
}

/// Device pixels that cover `r`.
pub(super) fn cover(r: Rect, density: f32) -> [i32; 4] {
    let (x, y) = ((r.x * density).floor(), (r.y * density).floor());
    [
        x as i32,
        y as i32,
        ((r.x + r.w) * density - x).ceil().max(1.0) as i32,
        ((r.y + r.h) * density - y).ceil().max(1.0) as i32,
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn covers_every_touched_pixel() {
        let r = Rect {
            x: 10.2,
            y: 8.0,
            w: 100.0,
            h: 32.0,
        };
        assert_eq!(cover(r, 1.0), [10, 8, 101, 32]);
        assert_eq!(cover(r, 2.0), [20, 16, 201, 64]);
    }
}
