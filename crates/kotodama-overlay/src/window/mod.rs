//! The windows the overlay lives in, and what it learns from the desktop.
//!
//! There are seven, none larger than what it shows: one along each side of the screen, the
//! island, the ring round a target and the pointer. Clicks go through all of them, except through
//! the island while it takes some.

use crate::scene::Rect;

#[cfg(target_os = "linux")]
mod eye;
#[cfg(target_os = "linux")]
mod x11;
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
    Top,
    Right,
    Bottom,
    Left,
    Isle,
    Mark,
    Tip,
}
pub const SHEETS: usize = 7;
pub const SIDES: [Sheet; 4] = [Sheet::Top, Sheet::Right, Sheet::Bottom, Sheet::Left];

/// Something happened to a window.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Event {
    /// A click on the island; logical pixels of the monitor.
    Click([f32; 2]),
    /// The pointer is over the island, or left it.
    Over(Option<[f32; 2]>),
    /// See-through windows stopped to work: everything is hidden.
    Lost,
    /// They work again.
    Back,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Pointer {
    /// Logical pixels of the monitor.
    pub at: [f32; 2],
    /// An ordinary arrow (or hand), for which ours can stand in.
    pub arrow: bool,
}

/// Device pixels that cover `r`.
fn cover(r: Rect, density: f32) -> [i32; 4] {
    let (x, y) = ((r.x * density).floor(), (r.y * density).floor());
    [
        x as i32,
        y as i32,
        ((r.x + r.w) * density - x).ceil().max(1.0) as i32,
        ((r.y + r.h) * density - y).ceil().max(1.0) as i32,
    ]
}

/// Judges a pointer by its name and by where its hot spot lies in the picture.
#[cfg_attr(target_os = "macos", allow(dead_code))]
fn is_arrow(name: &str, hot: [u32; 2], size: [u32; 2]) -> bool {
    const OTHER: &[&str] = &[
        "text",
        "xterm",
        "ibeam",
        "cross",
        "cell",
        "plus",
        "pencil",
        "resize",
        "_side",
        "_corner",
        "double_arrow",
        "grab",
        "fleur",
        "move",
        "all-scroll",
        "wait",
        "watch",
        "progress",
        "none",
        "zoom",
        "picker",
        "not-allowed",
        "no-drop",
        "forbidden",
    ];
    const ARROWS: &[&str] = &[
        "default",
        "left_ptr",
        "arrow",
        "top_left_arrow",
        "pointer",
        "hand",
        "context-menu",
        "help",
    ];
    let name = name.to_ascii_lowercase();
    if ARROWS
        .iter()
        .any(|a| name == *a || name.starts_with("hand"))
    {
        return true;
    }
    if OTHER.iter().any(|o| name.contains(o)) {
        return false;
    }
    // Nameless: arrows point with their top left corner, text cursors with their middle.
    hot[0] * 3 <= size[0] && hot[1] * 3 <= size[1]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arrows() {
        assert!(is_arrow("left_ptr", [4, 4], [24, 24]));
        assert!(is_arrow("hand2", [12, 2], [24, 24]));
        assert!(is_arrow("", [6, 4], [32, 32]));
        for n in [
            "xterm",
            "text",
            "ew-resize",
            "sb_h_double_arrow",
            "left_side",
            "none",
        ] {
            assert!(!is_arrow(n, [0, 0], [24, 24]), "{n}");
        }
        assert!(!is_arrow("", [12, 12], [24, 24]));
    }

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
