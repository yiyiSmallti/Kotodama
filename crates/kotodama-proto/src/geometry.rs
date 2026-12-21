//! Mapping between physical screen pixels and stream-frame pixels.

use serde::{Deserialize, Serialize};

use crate::action::Point;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Size {
    pub width: u32,
    pub height: u32,
}

impl Size {
    pub const fn new(width: u32, height: u32) -> Self {
        Self { width, height }
    }
}

/// Picks the stream size for a screen: the largest aspect-preserving size that
/// fits both `max_edge` and `max_pixels`, never upscaling.
pub fn fit_stream_size(screen: Size, max_edge: u32, max_pixels: u64) -> Size {
    let (w, h) = (screen.width.max(1) as f64, screen.height.max(1) as f64);
    let edge_scale = max_edge as f64 / w.max(h);
    let pixel_scale = (max_pixels as f64 / (w * h)).sqrt();
    let s = edge_scale.min(pixel_scale).min(1.0);
    Size::new(
        ((w * s).floor() as u32).max(1),
        ((h * s).floor() as u32).max(1),
    )
}

/// An axis-aligned rectangle (top-left corner + size) in some pixel space.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub w: u32,
    pub h: u32,
}

impl Rect {
    pub const fn new(x: i32, y: i32, w: u32, h: u32) -> Self {
        Self { x, y, w, h }
    }

    pub fn contains(&self, p: Point) -> bool {
        p.x >= self.x
            && p.y >= self.y
            && ((p.x - self.x) as u32) < self.w
            && ((p.y - self.y) as u32) < self.h
    }
}

/// Screen <-> stream transform, agreed at session start.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StreamGeometry {
    /// Physical size of the captured display.
    pub screen: Size,
    /// Size of the frames sent to the model.
    pub stream: Size,
}

impl StreamGeometry {
    pub fn new(screen: Size, stream: Size) -> Self {
        Self { screen, stream }
    }

    /// Stream-frame point -> physical screen point, clamped to the screen.
    pub fn to_screen(&self, p: Point) -> Point {
        let sx = self.screen.width as f64 / self.stream.width as f64;
        let sy = self.screen.height as f64 / self.stream.height as f64;
        let x = (p.x as f64 * sx).round() as i64;
        let y = (p.y as f64 * sy).round() as i64;
        Point::new(
            x.clamp(0, self.screen.width as i64 - 1) as i32,
            y.clamp(0, self.screen.height as i64 - 1) as i32,
        )
    }

    /// Physical screen point -> stream-frame point.
    pub fn to_stream(&self, p: Point) -> Point {
        let sx = self.stream.width as f64 / self.screen.width as f64;
        let sy = self.stream.height as f64 / self.screen.height as f64;
        Point::new(
            (p.x as f64 * sx).round() as i32,
            (p.y as f64 * sy).round() as i32,
        )
    }

    /// Stream-frame rectangle -> the physical screen pixels it covers (rounded
    /// outward, clamped to the screen). `None` if nothing is left after clamping.
    pub fn rect_to_screen(&self, r: Rect) -> Option<Rect> {
        let sx = self.screen.width as f64 / self.stream.width as f64;
        let sy = self.screen.height as f64 / self.stream.height as f64;
        let x0 = ((r.x as f64 * sx).floor() as i64).clamp(0, self.screen.width as i64);
        let y0 = ((r.y as f64 * sy).floor() as i64).clamp(0, self.screen.height as i64);
        let x1 =
            (((r.x as f64 + r.w as f64) * sx).ceil() as i64).clamp(0, self.screen.width as i64);
        let y1 =
            (((r.y as f64 + r.h as f64) * sy).ceil() as i64).clamp(0, self.screen.height as i64);
        (x1 > x0 && y1 > y0)
            .then(|| Rect::new(x0 as i32, y0 as i32, (x1 - x0) as u32, (y1 - y0) as u32))
    }

    /// Physical screen rectangle -> the stream-frame rectangle covering it.
    pub fn rect_to_stream(&self, r: Rect) -> Rect {
        let sx = self.stream.width as f64 / self.screen.width as f64;
        let sy = self.stream.height as f64 / self.screen.height as f64;
        let x0 = (r.x as f64 * sx).floor();
        let y0 = (r.y as f64 * sy).floor();
        let x1 = ((r.x as f64 + r.w as f64) * sx).ceil();
        let y1 = ((r.y as f64 + r.h as f64) * sy).ceil();
        Rect::new(x0 as i32, y0 as i32, (x1 - x0) as u32, (y1 - y0) as u32)
    }

    /// Whether a stream-frame point lies inside the frame.
    pub fn in_stream(&self, p: Point) -> bool {
        p.x >= 0
            && p.y >= 0
            && (p.x as u32) < self.stream.width
            && (p.y as u32) < self.stream.height
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fit_never_upscales() {
        assert_eq!(
            fit_stream_size(Size::new(800, 600), 1568, 1_150_000),
            Size::new(800, 600)
        );
    }

    #[test]
    fn fit_respects_both_limits() {
        let s = fit_stream_size(Size::new(3840, 2160), 1280, 1_000_000);
        assert!(s.width <= 1280 && s.height <= 1280);
        assert!((s.width as u64 * s.height as u64) <= 1_000_000);
        // aspect ratio preserved within a pixel
        let ratio = s.width as f64 / s.height as f64;
        assert!((ratio - 16.0 / 9.0).abs() < 0.01);
    }

    #[test]
    fn roundtrip_mapping() {
        let g = StreamGeometry::new(Size::new(2560, 1440), Size::new(1280, 720));
        assert_eq!(g.to_screen(Point::new(640, 360)), Point::new(1280, 720));
        assert_eq!(g.to_stream(Point::new(1280, 720)), Point::new(640, 360));
        assert_eq!(g.to_screen(Point::new(5000, -3)), Point::new(2559, 0));
        assert!(!g.in_stream(Point::new(1280, 0)));
    }

    #[test]
    fn rect_mapping() {
        let g = StreamGeometry::new(Size::new(3840, 2160), Size::new(1280, 720));
        assert_eq!(
            g.rect_to_screen(Rect::new(100, 50, 320, 320)),
            Some(Rect::new(300, 150, 960, 960))
        );
        // clamped at the screen edge
        assert_eq!(
            g.rect_to_screen(Rect::new(1200, 700, 500, 500)),
            Some(Rect::new(3600, 2100, 240, 60))
        );
        assert_eq!(g.rect_to_screen(Rect::new(2000, 0, 10, 10)), None);
        assert_eq!(
            g.rect_to_stream(Rect::new(300, 150, 960, 960)),
            Rect::new(100, 50, 320, 320)
        );
        assert!(Rect::new(10, 10, 5, 5).contains(Point::new(14, 10)));
        assert!(!Rect::new(10, 10, 5, 5).contains(Point::new(15, 10)));
    }
}
