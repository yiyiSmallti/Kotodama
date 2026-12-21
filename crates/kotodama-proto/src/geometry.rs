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
}
