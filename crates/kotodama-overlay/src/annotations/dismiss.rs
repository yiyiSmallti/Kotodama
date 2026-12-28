//! Only this small sheet takes clicks. The mark and the path from the mark
//! to its button are hover targets, always transparent to input.

use super::{Annotations, Bitmap, Canvas, Item, Kind, PathBuilder, INK};

type Pixel = [i32; 2];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Button {
    key: u64,
    layout: u64,
    pub at: Pixel,
    size: i32,
}

impl Button {
    fn current(self, layer: &Annotations, held: bool) -> bool {
        layer
            .items
            .iter()
            .any(|i| i.key == self.key && (held || i.layout == self.layout))
    }

    fn contains(self, p: Pixel) -> bool {
        (0..2).all(|i| (self.at[i]..self.at[i] + self.size).contains(&p[i]))
    }

    pub fn paint(self, out: &mut Bitmap, scale: f32) {
        let side = self.size as f32;
        out.clear(self.size as u32, self.size as u32);
        let mut canvas = Canvas {
            out,
            lo: [0; 2],
            scale,
        };
        let mut path = Vec::new();
        let inset = scale * 0.5;
        let w = side - 2.0 * inset;
        // macOS and X11 route the entire little rectangle to us. Paint
        // every corner too, so there is no invisible input padding.
        path.add_rect([inset; 2], w, w);
        canvas.path(&path, 0.0, INK, 0.96);
        canvas.path(&path, 1.0, [255; 3], 0.76);
        path.clear();
        let (a, b) = (side * 0.31, side * 0.69);
        path.move_to([a, a])
            .line_to([b, b])
            .move_to([a, b])
            .line_to([b, a]);
        canvas.path(&path, 1.8, [255; 3], 1.0);
    }
}

/// Distance to a line segment, including degenerate pen strokes.
fn near(p: Pixel, a: Pixel, b: Pixel, radius: f32) -> bool {
    let [x, y] = [0, 1].map(|i| (p[i] - a[i]) as f32);
    let [u, v] = [0, 1].map(|i| (b[i] - a[i]) as f32);
    let t = ((x * u + y * v) / (u * u + v * v).max(1.0)).clamp(0.0, 1.0);
    (x - t * u).hypot(y - t * v) <= radius
}

impl Item {
    /// Use the actual laid-out label. Long diagonal lines should not light
    /// up when the cursor merely crosses their empty bounding rectangles.
    fn hovered(&self, p: Pixel, scale: f32) -> Option<[Pixel; 2]> {
        let points = &self.mark.points;
        let first = points.first()?;
        let origin = [first.x, first.y];
        let mut lo = origin;
        let mut hi = origin;
        for q in points.iter().skip(1) {
            lo = [lo[0].min(q.x), lo[1].min(q.y)];
            hi = [hi[0].max(q.x), hi[1].max(q.y)];
        }
        let pad = (5.0 * scale).ceil() as i32;
        let inside = |a: Pixel, b: Pixel| (0..2).all(|i| (a[i] - pad..=b[i] + pad).contains(&p[i]));
        let hit = match self.mark.kind {
            Kind::Point => {
                let r = (12.0 * scale).ceil() as i32;
                lo = origin.map(|v| v - r);
                hi = origin.map(|v| v + r);
                near(p, origin, origin, 16.0 * scale)
            }
            Kind::Note => {
                let (at, words) = self.note.as_ref()?;
                lo = *at;
                hi = [at[0] + words.w as i32, at[1] + words.h as i32];
                inside(lo, hi) || near(p, origin, origin, 7.0 * scale)
            }
            Kind::Arrow | Kind::Draw => points
                .windows(2)
                .any(|q| near(p, [q[0].x, q[0].y], [q[1].x, q[1].y], 7.0 * scale)),
            Kind::Circle => {
                let [x, y] = [0, 1].map(|i| {
                    let radius = (hi[i] - lo[i]) as f32 * 0.5;
                    ((p[i] - lo[i]) as f32 - radius) / (radius + pad as f32)
                });
                x * x + y * y <= 1.0
            }
            Kind::Highlight => inside(lo, hi),
            Kind::Clear => false,
        };
        hit.then_some([lo, hi])
    }
}

#[derive(Default)]
pub(crate) struct Dismiss {
    pub shown: Option<Button>,
    /// Last point on the mark. Keep a corridor to the button as the user
    /// crosses the gap, even on a long freehand stroke.
    from: Pixel,
    armed: bool,
}

impl Dismiss {
    /// Only a down and up on the same visible button remove anything.
    pub fn input(&mut self, layer: &mut Annotations, p: Pixel, down: bool) {
        // A move may already be queued before the next hover/layout pass.
        // Only a press started on the current layout may finish at the old spot.
        let hit = self
            .shown
            .filter(|b| b.contains(p) && b.current(layer, !down && self.armed));
        let armed = std::mem::replace(&mut self.armed, down && hit.is_some());
        if armed && !down {
            if let Some(button) = hit {
                layer.dismiss(button.key);
            }
        }
    }

    /// Called after layout. Returns true only when the native sheet changed.
    pub fn update(
        &mut self,
        layer: &Annotations,
        cursor: Option<Pixel>,
        screen: [u32; 2],
        scale: f32,
        island: [i32; 4],
    ) -> bool {
        let size = (18.0 * scale).round().max(1.0) as i32;
        let edge = screen.map(|v| v as i32);
        let gap = (3.0 * scale).ceil() as i32;
        // On a Retina display a window starts on a whole point. Keep the
        // painted and native hit rectangles aligned at either edge.
        let grid = (scale as i32).max(1);
        let clear = |at: Pixel, width: i32| {
            (0..2).any(|i| {
                at[i] + width + gap <= island[i] || at[i] >= island[i] + island[i + 2] + gap
            })
        };
        let next = cursor
            .filter(|p| {
                clear(*p, 1) && (0..2).all(|i| edge[i] >= size && (0..edge[i]).contains(&p[i]))
            })
            .and_then(|p| {
                if let Some(b) = self.shown.filter(|b| {
                    clear(b.at, b.size) && b.current(layer, self.armed && b.contains(p))
                }) {
                    let center = b.at.map(|x| x + b.size / 2);
                    if b.contains(p) || near(p, self.from, center, 12.0 * scale) {
                        return Some(b);
                    }
                }
                for item in layer.items.iter().rev() {
                    let Some([[l, t], [r, b]]) = item.hovered(p, scale) else {
                        continue;
                    };
                    let mut sides = [r + gap, l - gap - size];
                    if sides[0] + size > edge[0] && sides[1] >= 0 {
                        sides.swap(0, 1);
                    }
                    for y in [t, b] {
                        for x in sides {
                            let at = [0, 1].map(|i| {
                                [x, y - size / 2][i].clamp(0, edge[i] - size) / grid * grid
                            });
                            let button = Button {
                                key: item.key,
                                layout: item.layout,
                                at,
                                size,
                            };
                            // Never create a new click target under a stationary pointer.
                            if clear(at, size) && !button.contains(p) {
                                self.from = p;
                                return Some(button);
                            }
                        }
                    }
                }
                None
            });
        let changed = self.shown != next;
        if changed || !next.zip(cursor).is_some_and(|(b, p)| b.contains(p)) {
            self.armed = false;
        }
        self.shown = next;
        changed
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::letters::Letters;
    use kotodama_proto::{Annotation, Point};

    const SCREEN: [u32; 2] = [800, 600];
    const ISLE: [i32; 4] = [300, 10, 200, 50];

    fn mark(kind: Kind, points: &[Pixel]) -> Annotation {
        Annotation {
            kind,
            points: points.iter().map(|&[x, y]| Point::new(x, y)).collect(),
            ..Default::default()
        }
    }

    fn center(b: Button) -> Pixel {
        b.at.map(|v| v + b.size / 2)
    }

    #[test]
    fn a_stroke_only_responds_near_the_ink_and_keeps_a_path_to_the_button() {
        let mut layer = Annotations::default();
        for kind in [Kind::Draw, Kind::Arrow] {
            layer.clear();
            layer.apply(mark(kind, &[[100, 100], [680, 500]]), 0.0);
            let mut d = Dismiss::default();
            let mut hover = |p| d.update(&layer, Some(p), SCREEN, 1.0, ISLE);
            assert!(!hover([120, 400]));
            assert!(hover([390, 300]));
            let b = d.shown.unwrap();
            let to = center(b);
            for n in 1..=20 {
                let p = [0, 1].map(|i| ([390, 300][i] * (20 - n) + to[i] * n) / 20);
                assert!(!d.update(&layer, Some(p), SCREEN, 1.0, ISLE));
                assert_eq!(d.shown, Some(b));
            }
            assert!(d.update(&layer, Some([780, 510]), SCREEN, 1.0, ISLE));
            assert!(d.shown.is_none());
        }
    }

    #[test]
    fn only_a_complete_click_removes_the_topmost_anonymous_mark() {
        let mut layer = Annotations::default();
        let p = [402, 310];
        layer.apply(mark(Kind::Circle, &[[460, 340], [360, 280]]), 0.0);
        layer.apply(mark(Kind::Highlight, &[[360, 280], [460, 340]]), 0.0);
        layer.dirty = false;
        let mut d = Dismiss::default();
        d.update(&layer, Some(p), SCREEN, 1.0, ISLE);
        let button = d.shown.unwrap();
        let hit = center(button);
        assert!(!button.contains(p));
        assert!(!button.contains([button.at[0] + button.size, hit[1]]));
        for (down, up) in [(p, hit), (hit, p), (p, p)] {
            d.input(&mut layer, down, true);
            d.input(&mut layer, up, false);
        }
        d.input(&mut layer, hit, false);
        assert!(!layer.dirty());
        d.input(&mut layer, hit, true);
        d.input(&mut layer, hit, false);
        assert!(layer.dirty());
        assert_eq!(layer.items.len(), 1);
        assert_eq!(layer.items[0].mark.kind, Kind::Circle);
        // The previous button cannot close another mark underneath it.
        d.input(&mut layer, hit, true);
        d.input(&mut layer, hit, false);
        assert_eq!(layer.items.len(), 1);
    }

    #[test]
    fn a_sketch_button_closes_only_its_own_live_group() {
        let mut layer = Annotations::default();
        let ordinary = mark(Kind::Circle, &[[100, 100], [200, 200]]);
        layer.apply(ordinary.clone(), 0.0);
        let mut outline = mark(Kind::Draw, &[[100, 100], [200, 200]]);
        outline.id = "kotodama-sketch-0".into();
        let mut eye = ordinary.clone();
        eye.id = "kotodama-sketch-1".into();
        let mut d = Dismiss::default();
        let p = [150, 150];
        layer.apply(outline.clone(), 0.0);
        layer.apply(eye.clone(), 0.0);
        d.update(&layer, Some(p), SCREEN, 1.0, ISLE);
        let hit = center(d.shown.unwrap());
        d.input(&mut layer, hit, true);
        layer.apply(outline, 1.0);
        layer.apply(eye, 1.0);
        layer.dirty = false;
        d.input(&mut layer, hit, false);
        assert!(!layer.dirty());
        assert_eq!(layer.items.len(), 3);

        assert!(d.update(&layer, Some(p), SCREEN, 1.0, ISLE));
        let hit = center(d.shown.unwrap());
        d.input(&mut layer, hit, true);
        d.input(&mut layer, hit, false);
        assert!(layer.dirty());
        assert_eq!(layer.items.len(), 1);
        assert_eq!(layer.items[0].mark, ordinary);
    }

    #[test]
    fn an_unpressed_close_button_follows_the_mark_not_its_old_corridor() {
        let mut layer = Annotations::default();
        let mut a = mark(Kind::Point, &[[100, 100]]);
        a.id = "kt-track:7".into();
        layer.apply(a.clone(), 0.);
        let mut d = Dismiss::default();
        let hover =
            |d: &mut Dismiss, layer: &Annotations, p| d.update(layer, Some(p), SCREEN, 2., ISLE);
        assert!(hover(&mut d, &layer, [100, 100]));
        let old = d.shown.unwrap();
        a.points[0].x = 400;
        layer.apply(a.clone(), 0.1);
        assert!(hover(&mut d, &layer, [100, 100]));
        assert!(d.shown.is_none());
        assert!(hover(&mut d, &layer, [400, 100]));
        let moved = d.shown.unwrap();
        assert_eq!(moved.at[0], old.at[0] + 300);
        // A small move still under the cursor must re-anchor the button.
        a.points[0].x += 10;
        layer.apply(a.clone(), 0.2);
        assert!(hover(&mut d, &layer, [400, 100]));
        let hit = center(d.shown.unwrap());
        assert_eq!(hit[0], center(moved)[0] + 10);
        // Input can arrive between receiving the move and redrawing the layer.
        a.points[0].x = 600;
        layer.apply(a, 0.3);
        d.input(&mut layer, hit, true);
        d.input(&mut layer, hit, false);
        assert!(!layer.is_empty());
        assert!(hover(&mut d, &layer, hit));
        assert!(d.shown.is_none());
    }

    #[test]
    fn a_renewal_preserves_the_hover_path_but_a_move_cancels_an_unstarted_close() {
        let mut layer = Annotations::default();
        let mut a = mark(Kind::Point, &[[120, 200]]);
        a.id = "kt-track:8".into();
        layer.apply(a.clone(), 0.);
        let mut d = Dismiss::default();
        d.update(&layer, Some([120, 200]), SCREEN, 1., ISLE);
        let hit = center(d.shown.unwrap());
        a.ttl_ms = 500;
        layer.apply(a.clone(), 0.1);
        assert!(!d.update(&layer, Some(hit), SCREEN, 1., ISLE));
        a.points[0].y += 100;
        layer.apply(a, 0.2);
        assert!(d.update(&layer, Some(hit), SCREEN, 1., ISLE));
        assert!(d.shown.is_none());
        d.input(&mut layer, hit, true);
        d.input(&mut layer, hit, false);
        assert!(!layer.is_empty());
        assert!(d.update(&layer, Some([120, 300]), SCREEN, 1., ISLE));
        let next = center(d.shown.unwrap());
        d.input(&mut layer, next, true);
        d.input(&mut layer, next, false);
        assert!(layer.is_empty());
    }

    #[test]
    fn replacement_expiry_and_hiding_cancel_a_pending_click() {
        let mut layer = Annotations::default();
        let mut d = Dismiss::default();
        let p = [300, 420];
        let mut a = mark(Kind::Point, &[p]);
        a.id = "same".into();
        a.ttl_ms = 300;
        layer.apply(a.clone(), 0.0);
        d.update(&layer, Some(p), SCREEN, 1.0, ISLE);
        let hit = center(d.shown.unwrap());
        d.input(&mut layer, hit, true);
        layer.apply(a.clone(), 0.1);
        d.input(&mut layer, hit, false);
        assert_eq!(layer.items.len(), 1);
        d.update(&layer, Some(p), SCREEN, 1.0, ISLE);
        d.input(&mut layer, hit, true);
        d.update(&layer, None, SCREEN, 1.0, ISLE);
        d.update(&layer, Some(p), SCREEN, 1.0, ISLE);
        d.input(&mut layer, hit, false);
        assert_eq!(layer.items.len(), 1);
        layer.expire(1.0);
        d.update(&layer, Some(hit), SCREEN, 1.0, ISLE);
        assert!(d.shown.is_none());
        layer.apply(a, 1.0);
        d.update(&layer, Some(p), SCREEN, 1.0, ISLE);
        layer.clear();
        d.update(&layer, Some(hit), SCREEN, 1.0, ISLE);
        assert!(d.shown.is_none());
    }

    #[test]
    fn visible_button_stays_on_screen_and_away_from_the_island() {
        for scale in [1.0, 1.25, 2.0, 4.0] {
            for p in [[0, 0], [799, 0], [0, 599], [799, 599], [278, 27]] {
                let mut layer = Annotations::default();
                layer.apply(mark(Kind::Point, &[p]), 0.0);
                let mut d = Dismiss::default();
                d.update(&layer, Some(p), SCREEN, scale, ISLE);
                let b = d.shown.unwrap();
                assert!(!b.contains(p));
                let [x, y] = b.at;
                assert!(x >= 0 && y >= 0 && x + b.size <= 800 && y + b.size <= 600);
                assert!(x + b.size <= 300 || x >= 500 || y + b.size <= 10 || y >= 60);
                let mut bitmap = Bitmap::default();
                b.paint(&mut bitmap, scale);
                assert_eq!([bitmap.w, bitmap.h], [b.size as u32; 2]);
                assert!(bitmap.px.as_chunks::<4>().0.iter().all(|p| p[3] != 0));
                let middle = (bitmap.h / 2 * bitmap.w + bitmap.w / 2) as usize;
                assert!(bitmap.px[4 * middle] > 200);
                d.update(&layer, Some([301, 12]), SCREEN, scale, ISLE);
                assert!(d.shown.is_none());
            }
        }
    }

    #[test]
    fn a_right_edge_mark_uses_the_opposite_corner_without_covering_ink() {
        let mut layer = Annotations::default();
        layer.apply(mark(Kind::Circle, &[[799, 353], [505, 119]]), 0.0);
        let mut d = Dismiss::default();
        assert!(!d.update(&layer, Some([507, 120]), SCREEN, 2.0, ISLE));
        assert!(d.update(&layer, Some([650, 213]), SCREEN, 2.0, ISLE));
        let button = d.shown.unwrap();
        assert!(button.at[0] + button.size < 505);
        assert!(button.at.iter().all(|v| v % 2 == 0));
        assert!(d.update(&layer, Some([-1, 213]), SCREEN, 2.0, ISLE));
        assert!(d.shown.is_none());
    }

    #[test]
    fn label_hover_follows_its_laid_out_position_and_not_just_the_anchor() {
        let mut layer = Annotations::default();
        let mut a = mark(Kind::Note, &[[799, 599]]);
        a.text = "Move here".into();
        layer.apply(a, 0.0);
        layer.paint(&mut Bitmap::default(), &mut Letters::new(2.0), SCREEN, 2.0);
        let (at, note) = layer.items[0].note.as_ref().unwrap();
        let p = [at[0] + note.w as i32 / 2, at[1] + note.h as i32 / 2];
        let mut d = Dismiss::default();
        assert!(d.update(&layer, Some(p), SCREEN, 2.0, ISLE));
        let hit = center(d.shown.unwrap());
        d.input(&mut layer, hit, true);
        d.input(&mut layer, hit, false);
        assert!(layer.is_empty());
    }
}
