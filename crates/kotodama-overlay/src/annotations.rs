//! The teaching layer never receives input. Its coordinates are physical
//! monitor pixels. Only pen widths, labels and margins scale with the display.

use std::collections::VecDeque;

use kotodama_proto::{
    collaboration::{SPEECH_PREVIEW_ID, TRACKED_MARK_PREFIX},
    Annotation, AnnotationKind as Kind, Point, Size,
};
use zeno::{Cap, Command, Fill, Join, Mask, PathBuilder, Stroke};

use crate::letters::Letters;
use crate::paint::Bitmap;

mod dismiss;
pub(crate) use dismiss::Dismiss;

const LIMIT: usize = 32;
const ACCENT: [u8; 3] = [255, 157, 80];
const INK: [u8; 3] = [15, 17, 24];

// Only canonical positive revisions have a one-to-one mapping to protocol IDs.
fn tracked_revision(id: &str) -> Option<u64> {
    let revision = id.strip_prefix(TRACKED_MARK_PREFIX)?;
    match revision.as_bytes() {
        [b'1'..=b'9', ..] => revision.parse().ok(),
        _ => None,
    }
}

// Only canonical stroke IDs belong to the single replaceable sketch.
fn sketch_index(mark: &Annotation) -> Option<u8> {
    if !matches!(mark.kind, Kind::Draw | Kind::Circle) {
        return None;
    }
    match mark.id.strip_prefix("kotodama-sketch-")?.as_bytes() {
        [digit @ b'0'..=b'9'] => Some(digit - b'0'),
        b"10" => Some(10),
        b"11" => Some(11),
        _ => None,
    }
}

struct Item {
    // Protocol IDs may be absent or reused between a press and a release.
    key: u64,
    // A tracked mark keeps its key while its close button needs a new anchor.
    layout: u64,
    mark: Annotation,
    until: Option<f64>,
    note: Option<([i32; 2], Bitmap)>,
}

#[derive(Default)]
pub(crate) struct Annotations {
    items: VecDeque<Item>,
    next_key: u64,
    preview_dismissed: bool,
    dismissed_tracks: VecDeque<u64>,
    dirty: bool,
}

impl Annotations {
    fn remove_sketch(&mut self) {
        self.items.retain(|i| sketch_index(&i.mark).is_none());
    }

    pub fn apply(&mut self, mark: Annotation, now: f64) {
        let until = (mark.ttl_ms > 0).then(|| now + f64::from(mark.ttl_ms) / 1000.0);
        if mark.id == SPEECH_PREVIEW_ID {
            if mark.kind == Kind::Clear {
                self.preview_dismissed = false;
            } else if self.preview_dismissed {
                return;
            } else if let Some(current) = self.items.iter_mut().find(|item| item.mark == mark) {
                // A lease renewal keeps the same close button and drawing.
                current.until = until;
                return;
            }
        } else if let Some(revision) = tracked_revision(&mark.id) {
            if mark.kind == Kind::Clear {
                self.dismissed_tracks.retain(|&r| r != revision);
            } else if self.dismissed_tracks.contains(&revision) {
                return;
            } else if let Some(current) = self.items.iter_mut().find(|i| i.mark.id == mark.id) {
                // Movement during a close gesture must keep the button's key.
                current.until = until;
                if current.mark != mark {
                    if current.mark.points != mark.points
                        || current.mark.kind != mark.kind
                        || (mark.kind == Kind::Note && current.mark.text != mark.text)
                    {
                        current.layout = current.layout.wrapping_add(1);
                        current.note = None;
                    }
                    current.mark = mark;
                    self.dirty = true;
                }
                return;
            }
        }
        if sketch_index(&mark) == Some(0) {
            self.remove_sketch();
        } else if !mark.id.is_empty() {
            let n = self.items.len();
            self.items.retain(|i| i.mark.id != mark.id);
            self.dirty |= self.items.len() != n;
        }
        if mark.kind == Kind::Clear {
            if mark.id.is_empty() {
                self.clear();
            }
            return;
        }
        if self.items.len() == LIMIT {
            self.items.pop_front();
        }
        self.next_key = self.next_key.wrapping_add(1);
        self.items.push_back(Item {
            key: self.next_key,
            layout: 0,
            mark,
            until,
            note: None,
        });
        self.dirty = true;
    }

    fn dismiss(&mut self, key: u64) {
        // A replacement can reuse the same protocol ID between down and up.
        let Some(pos) = self.items.iter().position(|i| i.key == key) else {
            return;
        };
        if self.items[pos].mark.id == SPEECH_PREVIEW_ID {
            self.preview_dismissed = true;
        } else if let Some(revision) = tracked_revision(&self.items[pos].mark.id) {
            // Bound history even if a sender omits clears between targets.
            if self.dismissed_tracks.len() == LIMIT {
                self.dismissed_tracks.pop_front();
            }
            self.dismissed_tracks.push_back(revision);
        }
        if sketch_index(&self.items[pos].mark).is_some() {
            self.remove_sketch();
        } else {
            self.items.remove(pos);
        }
        self.dirty = true;
    }

    /// A secondary click is equivalent to closing every visible mark. Keep
    /// earlier dismissals too, even when the user clicks again on an empty layer.
    pub fn dismiss_all(&mut self) {
        while let Some(item) = self.items.front() {
            self.dismiss(item.key);
        }
    }

    /// Tracking can continue after TurnDone. Only a fresh request or a
    /// protocol reset lets the sender reuse dismissed IDs.
    pub fn reset_dismissals(&mut self) {
        self.preview_dismissed = false;
        self.dismissed_tracks.clear();
    }

    pub fn clear(&mut self) {
        self.reset_dismissals();
        self.dirty |= !self.items.is_empty();
        self.items.clear();
    }

    pub fn expire(&mut self, now: f64) {
        let n = self.items.len();
        self.items.retain(|i| i.until.is_none_or(|t| t > now));
        self.dirty |= self.items.len() != n;
    }

    pub fn invalidate(&mut self) {
        self.dirty = true;
    }

    pub fn dirty(&self) -> bool {
        self.dirty
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    /// Paint only the union of the visible bounds, once per change. All
    /// windows share the same scratch bitmap. An empty layer needs no bitmap.
    pub fn paint(
        &mut self,
        out: &mut Bitmap,
        letters: &mut Letters,
        screen: [u32; 2],
        scale: f32,
    ) -> Option<[i32; 2]> {
        self.dirty = false;
        let size = Size::new(screen[0], screen[1]);
        // Also guard direct users of scene::Msg against malformed geometry.
        self.items.retain(|i| i.mark.validate(size).is_ok());
        if self.items.is_empty() {
            return None;
        }
        let pad = (16.0 * scale).ceil() as i32 + 1;
        let edge = screen.map(|v| v as i32);
        let mut lo = edge;
        let mut hi = [0; 2];
        let mut include = |at: [i32; 2], size: [i32; 2], pad: i32| {
            for k in 0..2 {
                lo[k] = lo[k].min((at[k] - pad).max(0));
                hi[k] = hi[k].max((at[k] + size[k] + pad).min(edge[k]));
            }
        };
        for item in &mut self.items {
            for p in &item.mark.points {
                include([p.x, p.y], [1; 2], pad);
            }
            if item.mark.kind == Kind::Note {
                let (at, words) = item.note.get_or_insert_with(|| {
                    let words = letters.note(&item.mark.text, screen);
                    let anchor = item.mark.points[0];
                    let size = [words.w as i32, words.h as i32];
                    let gap = (10.0 * scale).ceil() as i32;
                    let at = [0, 1].map(|k| {
                        let pos = [anchor.x, anchor.y][k];
                        let max = (edge[k] - size[k]).max(0);
                        let margin = (gap / 2).min(max / 2);
                        let prefer = if pos + gap <= max - margin {
                            pos + gap
                        } else {
                            pos - gap - size[k]
                        };
                        prefer.clamp(margin, max - margin)
                    });
                    (at, words)
                });
                include(*at, [words.w as i32, words.h as i32], pad);
            }
        }
        let [w, h] = [0, 1].map(|i| (hi[i] - lo[i]) as u32);
        out.clear(w, h);
        let mut canvas = Canvas { out, lo, scale };
        for item in &self.items {
            canvas.draw(item);
        }
        Some(lo)
    }
}

struct Canvas<'a> {
    out: &'a mut Bitmap,
    lo: [i32; 2],
    scale: f32,
}

fn color(code: &str) -> [u8; 3] {
    let Some(rgb) = code
        .strip_prefix('#')
        .and_then(|s| u32::from_str_radix(s, 16).ok())
    else {
        return ACCENT;
    };
    [(rgb >> 16) as u8, (rgb >> 8) as u8, rgb as u8]
}

fn at(p: Point) -> [f32; 2] {
    [p.x as f32 + 0.5, p.y as f32 + 0.5]
}

impl Canvas<'_> {
    /// Zeno rasterizes each path to its tight antialiased coverage mask.
    /// Clip against the sheet, including strokes that cross a monitor edge.
    fn path(&mut self, path: &[Command], width: f32, rgb: [u8; 3], opacity: f32) {
        let mut mask = Mask::new(path);
        if width > 0.0 {
            let mut stroke = Stroke::new(width * self.scale);
            stroke.join(Join::Round).cap(Cap::Round);
            mask.style(stroke);
        } else {
            mask.style(Fill::NonZero);
        }
        let (pixels, rect) = mask.render();
        let dx = rect.left - self.lo[0];
        let dy = rect.top - self.lo[1];
        let start = (-dx).max(0) as u32;
        let end = rect.width.min((self.out.w as i32 - dx).max(0) as u32);
        for y in (-dy).max(0) as u32..rect.height.min((self.out.h as i32 - dy).max(0) as u32) {
            for x in start..end {
                let a = pixels[(y * rect.width + x) as usize];
                if a != 0 {
                    self.out.lay(
                        (x as i32 + dx) as u32,
                        (y as i32 + dy) as u32,
                        rgb,
                        opacity * (a as f32 / 255.0),
                    );
                }
            }
        }
    }

    /// A contrasting hairline keeps both light and dark ink visible on
    /// arbitrary desktop content.
    fn stroke(&mut self, path: &[Command], width: f32, rgb: [u8; 3]) {
        let [r, g, b] = rgb.map(u32::from);
        let rim = if 3 * r + 6 * g + b < 1100 {
            [255; 3]
        } else {
            INK
        };
        self.path(path, width + 2.0, rim, 0.55);
        self.path(path, width, rgb, 1.0);
    }

    fn dot(&mut self, p: [f32; 2], rgb: [u8; 3], ring: bool) {
        let mut path = Vec::new();
        if ring {
            path.add_circle(p, 10.0 * self.scale);
            self.path(&path, 0.0, rgb, 0.16);
            self.stroke(&path, 2.0, rgb);
            path.clear();
        }
        path.add_circle(p, 3.25 * self.scale);
        self.path(&path, 1.8, INK, 0.6);
        self.path(&path, 0.0, rgb, 1.0);
    }

    fn draw(&mut self, item: &Item) {
        let mark = &item.mark;
        let rgb = color(&mark.color);
        let a = at(mark.points[0]);
        let s = self.scale;
        let mut path = Vec::new();
        match mark.kind {
            Kind::Point => self.dot(a, rgb, true),
            Kind::Circle | Kind::Highlight => {
                let b = at(mark.points[1]);
                let [w, h] = [0, 1].map(|k| (b[k] - a[k]).abs().max(3.0 * s));
                let mid = [0, 1].map(|k| (a[k] + b[k]) / 2.0);
                if mark.kind == Kind::Circle {
                    path.add_ellipse(mid, w / 2.0, h / 2.0);
                    self.stroke(&path, 2.5, rgb);
                } else {
                    let corner = [mid[0] - w / 2.0, mid[1] - h / 2.0];
                    path.add_round_rect(corner, w, h, 6.0 * s, 6.0 * s);
                    self.path(&path, 0.0, rgb, 0.22);
                    self.stroke(&path, 1.7, rgb);
                }
            }
            Kind::Draw | Kind::Arrow => {
                path.move_to(a);
                for pair in mark.points.windows(2) {
                    if pair[0] != pair[1] {
                        path.line_to(at(pair[1]));
                    }
                }
                if path.len() == 1 {
                    return self.dot(a, rgb, false);
                }
                if mark.kind == Kind::Arrow {
                    let [x, y] = at(mark.points[1]);
                    let (dx, dy) = (x - a[0], y - a[1]);
                    let length = dx.hypot(dy);
                    let head = (12.0 * s).min(length * 0.55);
                    let (u, v) = (dx / length * head, dy / length * head);
                    path.move_to([x - u - 0.52 * v, y - v + 0.52 * u])
                        .line_to([x, y])
                        .line_to([x - u + 0.52 * v, y - v - 0.52 * u]);
                }
                self.stroke(&path, 3.0, rgb);
            }
            Kind::Note => {
                self.dot(a, rgb, false);
                if let Some(([x, y], words)) = &item.note {
                    path.add_round_rect(
                        [*x as f32, *y as f32],
                        words.w as f32,
                        words.h as f32,
                        9.0 * s,
                        9.0 * s,
                    );
                    self.path(&path, 0.0, INK, 0.96);
                    self.path(&path, 1.5, rgb, 1.0);
                    let [dx, dy] = [(*x - self.lo[0]) as u32, (*y - self.lo[1]) as u32];
                    for row in 0..words.h.min(self.out.h - dy) {
                        for col in 0..words.w.min(self.out.w - dx) {
                            let i = ((row * words.w + col) * 4) as usize;
                            if words.px[i + 3] != 0 {
                                self.out.over(dx + col, dy + row, &words.px[i..i + 4], 1.0);
                            }
                        }
                    }
                }
            }
            Kind::Clear => unreachable!("clear removes items before drawing"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scene::{Body, Look, Msg, Scene};

    fn mark(kind: Kind, points: &[[i32; 2]]) -> Annotation {
        Annotation {
            kind,
            points: points.iter().map(|&[x, y]| Point::new(x, y)).collect(),
            color: "#F84c29".into(),
            ..Default::default()
        }
    }

    fn pixel(b: &Bitmap, origin: [i32; 2], x: i32, y: i32) -> [u8; 4] {
        let (x, y) = (x - origin[0], y - origin[1]);
        if !(0..b.w as i32).contains(&x) || !(0..b.h as i32).contains(&y) {
            return [0; 4];
        }
        let i = (y as u32 * b.w + x as u32) as usize * 4;
        b.px[i..i + 4].try_into().unwrap()
    }

    #[test]
    fn only_canonical_draw_and_circle_ids_belong_to_a_sketch() {
        for (kind, id) in [
            (Kind::Circle, "focus"),
            (Kind::Circle, "sketch-0"),
            (Kind::Circle, "kotodama-sketch-00"),
            (Kind::Draw, "kotodama-sketch-+1"),
            (Kind::Circle, "kotodama-sketch-12"),
            (Kind::Draw, "kotodama-sketch-1a"),
            (Kind::Arrow, "kotodama-sketch-11"),
            (Kind::Clear, "kotodama-sketch-0"),
        ] {
            let mut other = mark(kind, &[]);
            other.id = id.into();
            assert_eq!(sketch_index(&other), None, "{kind:?} {id}");
        }
    }

    #[test]
    fn shorter_sketch_replaces_all_old_strokes_and_preserves_other_marks() {
        let mut layer = Annotations::default();
        let mut ordinary = mark(Kind::Circle, &[[10, 10], [20, 20]]);
        ordinary.id = "focus".into();
        layer.apply(ordinary.clone(), 0.0);
        for count in [12, 4] {
            for i in 0..count {
                let kind = if i % 2 == 0 { Kind::Circle } else { Kind::Draw };
                let mut stroke = mark(kind, &[[count, i], [40, 40]]);
                stroke.id = format!("kotodama-sketch-{i}");
                layer.apply(stroke, 0.0);
            }
            assert_eq!(layer.items.len(), 1 + count as usize);
            assert_eq!(layer.items[0].mark, ordinary);
            for (i, item) in layer.items.iter().skip(1).enumerate() {
                assert_eq!(sketch_index(&item.mark), Some(i as u8));
                assert_eq!(item.mark.points[0].x, count);
            }
        }
        // Protocol Clear still targets one exact ID, even for stroke zero.
        let mut clear = mark(Kind::Clear, &[]);
        clear.id = "kotodama-sketch-0".into();
        layer.apply(clear, 1.0);
        assert_eq!(layer.items.len(), 4);
        assert_eq!(layer.items[0].mark, ordinary);
        assert_eq!(sketch_index(&layer.items[1].mark), Some(1));
        layer.apply(Annotation::default(), 2.0);
        assert!(layer.is_empty());
    }

    #[test]
    fn renewing_a_speech_hint_does_not_redraw_or_undo_a_dismissal() {
        let mut layer = Annotations::default();
        let mut hint = mark(Kind::Highlight, &[[10, 10], [20, 20]]);
        hint.id = SPEECH_PREVIEW_ID.into();
        hint.ttl_ms = 2800;
        layer.apply(hint.clone(), 0.);
        let key = layer.items[0].key;
        layer.dirty = false;
        layer.apply(hint.clone(), 2.);
        layer.expire(3.);
        assert!(!layer.dirty && layer.items[0].key == key);
        layer.dismiss(key);
        layer.apply(hint.clone(), 3.1);
        assert!(layer.is_empty());
        let mut clear = mark(Kind::Clear, &[]);
        clear.id = SPEECH_PREVIEW_ID.into();
        layer.apply(clear, 3.2);
        layer.apply(hint, 3.3);
        assert_eq!(layer.items.len(), 1);
    }

    #[test]
    fn tracked_move_keeps_a_pending_close_and_stays_hidden_after_release() {
        let mut layer = Annotations::default();
        let mut target = mark(Kind::Point, &[[100, 100]]);
        target.id = "kt-track:7".into();
        target.ttl_ms = 1000;
        layer.apply(target.clone(), 0.);
        let mut close = Dismiss::default();
        let hover = |close: &mut Dismiss, layer: &Annotations, p| {
            close.update(layer, Some(p), [800, 600], 1., [300, 10, 200, 50])
        };
        assert!(hover(&mut close, &layer, [100, 100]));
        let hit = close.shown.unwrap().at;
        close.input(&mut layer, hit, true);

        layer.dirty = false;
        layer.apply(target.clone(), 0.25);
        assert!(!layer.dirty());
        target.points[0].x = 400;
        layer.apply(target.clone(), 0.5);
        layer.expire(1.25);
        assert!(layer.dirty());
        assert_eq!(layer.items.len(), 1);
        assert_eq!(layer.items[0].mark, target);
        assert!(!hover(&mut close, &layer, hit));
        close.input(&mut layer, hit, false);
        assert!(layer.is_empty());

        layer.dirty = false;
        layer.expire(10.);
        for x in [400, 410, 420] {
            target.points[0].x = x;
            layer.apply(target.clone(), 10.);
        }
        assert!(layer.is_empty() && !layer.dirty());
    }

    #[test]
    fn tracked_dismissal_and_clear_are_scoped_to_the_exact_id() {
        let mut layer = Annotations::default();
        let mut target = mark(Kind::Point, &[[10, 10]]);
        target.id = "kt-track:1".into();
        let mut hint = target.clone();
        hint.id = SPEECH_PREVIEW_ID.into();
        for m in [&target, &hint] {
            layer.apply(m.clone(), 0.);
            layer.dismiss(layer.items[0].key);
        }
        let mut other = target.clone();
        other.id = "kt-track:10".into();
        layer.apply(other.clone(), 1.);
        assert_eq!(layer.items[0].mark, other);
        let mut clear = mark(Kind::Clear, &[]);
        clear.id = other.id;
        layer.apply(clear.clone(), 2.);
        layer.apply(target.clone(), 2.);
        assert!(layer.is_empty());

        clear.id = target.id.clone();
        layer.apply(clear, 3.);
        layer.apply(hint, 3.);
        layer.apply(target.clone(), 3.);
        assert_eq!(layer.items.len(), 1);
        assert_eq!(layer.items[0].mark, target);
    }

    #[test]
    fn island_clear_hides_moves_and_renewals_but_keeps_new_marks() {
        let mut scene = Scene::new(Look::default());
        let point = |id: &str, x| {
            let mut m = mark(Kind::Point, &[[x, 10]]);
            m.id = id.into();
            Msg::Annotation(m)
        };
        scene.tell(point("kt-track:1", 10));
        scene.annotations.dismiss(scene.annotations.items[0].key);
        for id in ["kt-track:2", "kt-track:3", SPEECH_PREVIEW_ID, "focus", ""] {
            scene.tell(point(id, 20));
        }
        scene.annotations.dirty = false;
        scene.dismiss_annotations();
        assert!(scene.annotations.is_empty() && scene.annotations.dirty());

        // Neither a second click on the empty layer nor TurnDone retires a track.
        scene.annotations.dirty = false;
        scene.dismiss_annotations();
        scene.tell(Msg::Done { cut: false });
        for id in ["kt-track:1", "kt-track:2", "kt-track:3", SPEECH_PREVIEW_ID] {
            scene.tell(point(id, 30));
            assert!(scene.annotations.is_empty(), "{id} reappeared");
        }
        assert!(!scene.annotations.dirty());
        for id in ["kt-track:20", "focus", ""] {
            scene.tell(point(id, 40));
        }
        assert_eq!(scene.annotations.items.len(), 3);
    }

    #[test]
    fn island_clear_allows_reuse_on_a_new_request_or_protocol_clear() {
        let mut scene = Scene::new(Look::default());
        scene.tell(Msg::Mic(true));
        scene.tell(Msg::Hearing(true));
        let mut target = mark(Kind::Point, &[[10, 10]]);
        target.id = "kt-track:7".into();
        let mut hint = target.clone();
        hint.id = SPEECH_PREVIEW_ID.into();
        let show = |scene: &mut Scene| {
            scene.tell(Msg::Annotation(target.clone()));
            scene.tell(Msg::Annotation(hint.clone()));
        };
        show(&mut scene);
        scene.dismiss_annotations();
        scene.tell(Msg::Hearing(true)); // A duplicate, not a new utterance.
        scene.tell(Msg::Hearing(false));
        show(&mut scene);
        assert!(scene.annotations.is_empty());

        for next in [
            Msg::Hearing(true),
            Msg::Sent,
            Msg::Annotation(Annotation::default()),
        ] {
            scene.tell(next);
            show(&mut scene);
            assert_eq!(scene.annotations.items.len(), 2);
            scene.dismiss_annotations();
        }
        scene.tell(Msg::Annotation(Annotation {
            id: target.id.clone(),
            ..Default::default()
        }));
        show(&mut scene);
        assert_eq!(scene.annotations.items.len(), 1);
        assert_eq!(scene.annotations.items[0].mark, target);
    }

    #[test]
    fn tracked_lookalikes_keep_ordinary_replacement_and_dismissal() {
        for id in [
            "focus",
            "kt-track:",
            "kt-track:0",
            "kt-track:01",
            "kt-track:+1",
            "kt-track:1x",
            "kt-track:18446744073709551616",
        ] {
            let mut layer = Annotations::default();
            let mut a = mark(Kind::Point, &[[20, 20]]);
            a.id = id.into();
            layer.apply(a.clone(), 0.);
            let old = layer.items[0].key;
            layer.apply(a.clone(), 1.);
            assert_ne!(layer.items[0].key, old, "{id}");
            layer.dismiss(layer.items[0].key);
            layer.apply(a, 2.);
            assert_eq!(layer.items.len(), 1, "{id}");
        }
    }

    #[test]
    fn tracked_dismissals_are_bounded_and_reset_on_stop() {
        let mut scene = Scene::new(Look::default());
        let mut target = mark(Kind::Point, &[[10, 10]]);
        for revision in 1..=LIMIT * 2 {
            target.id = format!("{TRACKED_MARK_PREFIX}{revision}");
            scene.tell(Msg::Annotation(target.clone()));
            scene.annotations.dismiss(scene.annotations.items[0].key);
        }
        assert_eq!(scene.annotations.dismissed_tracks.len(), LIMIT);
        scene.tell(Msg::Done { cut: false });
        scene.tell(Msg::Annotation(target.clone()));
        assert!(scene.annotations.is_empty());
        scene.tell(Msg::Taken);
        scene.tell(Msg::Annotation(target));
        assert_eq!(scene.annotations.items.len(), 1);
    }

    #[test]
    fn persistent_and_expiring_marks_replace_and_clear_by_id() {
        let mut layer = Annotations::default();
        let mut a = mark(Kind::Point, &[[4, 5]]);
        layer.apply(a.clone(), 1.0);
        layer.apply(a.clone(), 1.0);
        a.id = "focus".into();
        a.ttl_ms = 500;
        layer.apply(a.clone(), 1.0);
        a.points[0].x = 10;
        layer.apply(a.clone(), 1.25);
        layer.dirty = false;
        layer.expire(1.5);
        assert!(!layer.dirty());
        assert_eq!(layer.items.len(), 3);
        assert_eq!(layer.items[2].mark.points[0].x, 10);
        layer.expire(1.75);
        assert!(layer.dirty());
        assert_eq!(layer.items.len(), 2);
        layer.apply(a, 2.0);
        layer.apply(
            Annotation {
                id: "focus".into(),
                ..Default::default()
            },
            2.1,
        );
        layer.expire(500.0);
        assert_eq!(layer.items.len(), 2);
        layer.apply(Annotation::default(), 501.0);
        assert!(layer.items.is_empty());
        for x in 0..LIMIT + 1 {
            layer.apply(mark(Kind::Point, &[[x as i32, 0]]), 502.0);
        }
        assert_eq!(layer.items.len(), LIMIT);
        assert_eq!(layer.items[0].mark.points[0].x, 1);
    }

    #[test]
    fn cancellation_and_local_stop_clear_but_turn_done_keeps_guidance() {
        let mut scene = Scene::new(Look::default());
        for stop in [Msg::Done { cut: true }, Msg::Taken, Msg::Quit] {
            scene.tell(Msg::Mic(true));
            scene.tell(Msg::Annotation(mark(Kind::Point, &[[42, 31]])));
            scene.tell(Msg::Listening(false));
            assert_eq!(scene.annotations.items.len(), 1);
            scene.tell(Msg::Mic(false));
            scene.tell(Msg::Done { cut: false });
            assert_eq!(scene.annotations.items.len(), 1);
            scene.tell(stop);
            assert!(scene.annotations.items.is_empty());
        }
    }

    #[test]
    fn strokes_fill_and_arrowhead_are_in_physical_pixels() {
        let mut layer = Annotations::default();
        let mut b = Bitmap::default();
        let mut letters = Letters::new(1.0);
        for a in [
            mark(Kind::Point, &[[25, 30]]),
            mark(Kind::Circle, &[[110, 50], [50, 10]]),
            mark(Kind::Highlight, &[[205, 48], [130, 10]]),
            mark(Kind::Arrow, &[[20, 90], [100, 90]]),
            mark(Kind::Draw, &[[130, 85], [160, 115], [160, 115], [195, 80]]),
        ] {
            layer.apply(a, 0.0);
        }
        let origin = layer.paint(&mut b, &mut letters, [1000, 700], 1.0).unwrap();
        assert!(!layer.dirty());
        assert!(b.w < 240 && b.h < 150);
        let at = |x, y| pixel(&b, origin, x, y);
        let ink = [0x29, 0x4c, 0xf8, 255];
        assert_eq!(at(25, 30), ink);
        assert_eq!(at(35, 30), ink);
        assert_eq!(at(80, 30), [0; 4], "hollow ellipse");
        assert_eq!(at(80, 10), ink);
        assert_eq!(at(50, 30), ink);
        assert!((50..65).contains(&at(160, 20)[3]), "translucent fill");
        assert!(at(130, 23)[3] > 220);
        for (x, y) in [
            (25, 90),
            (100, 90),
            (88, 84),
            (88, 96),
            (145, 100),
            (160, 115),
            (190, 85),
        ] {
            assert_eq!(at(x, y), ink, "{x} {y}");
        }
        assert_eq!(at(25, 96), [0; 4]);
        assert_eq!(at(160, 85), [0; 4]);
        layer.clear();
        assert!(layer
            .paint(&mut b, &mut letters, [1000, 700], 1.0)
            .is_none());
    }

    #[test]
    fn edge_clipping_high_dpi_and_degenerate_paths() {
        let mut layer = Annotations::default();
        let mut letters = Letters::new(2.0);
        let mut b = Bitmap::default();
        for a in [
            mark(Kind::Point, &[[0, 0]]),
            mark(Kind::Arrow, &[[120, 0], [120, 0]]),
            mark(Kind::Draw, &[[0, 119]; 128]),
            mark(Kind::Circle, &[[119, 119], [119, 119]]),
            mark(Kind::Highlight, &[[40, 60], [40, 60]]),
            mark(Kind::Draw, &[[9999, 9999]]),
        ] {
            layer.apply(a, 0.0);
        }
        let origin = layer.paint(&mut b, &mut letters, [121, 120], 2.0).unwrap();
        assert_eq!(origin, [0, 0]);
        assert_eq!([b.w, b.h], [121, 120]);
        for (x, y) in [(0, 0), (20, 0), (120, 0), (0, 119), (119, 116), (40, 60)] {
            assert!(pixel(&b, origin, x, y)[3] > 0, "{x} {y}");
        }
        assert_eq!(pixel(&b, origin, 29, 0)[3], 0);
        for p in b.px.as_chunks::<4>().0 {
            assert!(p[..3].iter().all(|&v| v <= p[3]));
        }
    }

    #[test]
    fn long_note_is_bounded_legible_and_independent_of_approvals() {
        let mut letters = Letters::new(1.25);
        let mut island = Bitmap::default();
        let question = Body::Question {
            text: "确认？".into(),
            no: "不做".into(),
            yes: "执行".into(),
        };
        letters.lay(&question, 540.0);
        assert!(letters.paint(&mut island, None));
        let before = island.clone();
        let mut layer = Annotations::default();
        let mut note = mark(Kind::Note, &[[419, 259]]);
        note.text = "Save 保存\n".repeat(30);
        layer.apply(note, 0.0);
        let mut b = Bitmap::default();
        let origin = layer.paint(&mut b, &mut letters, [420, 260], 1.25).unwrap();
        let (pos, text) = layer.items[0].note.as_ref().unwrap();
        assert!(pos[0] > 0 && pos[1] > 0);
        assert!(pos[0] as u32 + text.w < 420 && pos[1] as u32 + text.h < 260);
        assert!(text.h <= 215 && text.w <= 390);
        assert!(b
            .px
            .as_chunks::<4>()
            .0
            .iter()
            .any(|p| p[0] > 190 && p[1] > 190 && p[2] > 190));
        assert_eq!(pixel(&b, origin, 419, 259)[3], 255);
        assert!(!letters.paint(&mut island, None));
        assert!(letters.paint(&mut island, Some(true)));
        assert!(letters.paint(&mut island, None));
        assert_eq!(island, before);
    }
}
