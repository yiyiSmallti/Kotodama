//! Local veto for a single next-page click, never a source of authority.
//! The caller must separately gate on the *user's* goal, a fresh explicit
//! next-page plan for THIS image, and after_check for every pick (including
//! the last). Discard the guard on interruption, failed receipt, or page turn.
//! All image work is synchronous and belongs on the blocking worker.

mod intent;
mod labels;
mod pixels;
#[cfg(test)]
mod tests;

use std::hash::{DefaultHasher, Hash, Hasher};

use kotodama_ocr::{CheckboxList, Line};
use kotodama_proto::{Point, VideoFrame};

use labels::Navigation;
use pixels::Image;

pub(super) fn allows(goal: &str) -> bool {
    intent::allows(goal)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Rect {
    x: u32,
    y: u32,
    w: u32,
    h: u32,
}

impl From<&Line> for Rect {
    fn from(l: &Line) -> Self {
        Self {
            x: l.x,
            y: l.y,
            w: l.w,
            h: l.h,
        }
    }
}

impl Rect {
    fn right(self) -> u32 {
        self.x + self.w
    }
    fn bottom(self) -> u32 {
        self.y + self.h
    }
    fn center(self) -> (u32, u32) {
        (self.x + self.w / 2, self.y + self.h / 2)
    }
    fn intersects(self, b: Self) -> bool {
        self.x < b.right() && b.x < self.right() && self.y < b.bottom() && b.y < self.bottom()
    }
    fn union(self, b: Self) -> Self {
        let x = self.x.min(b.x);
        let y = self.y.min(b.y);
        Self {
            x,
            y,
            w: self.right().max(b.right()) - x,
            h: self.bottom().max(b.bottom()) - y,
        }
    }
    fn padded(self, pad: u32) -> Self {
        let x = self.x.saturating_sub(pad);
        let y = self.y.saturating_sub(pad);
        Self {
            x,
            y,
            w: self.right() + pad - x,
            h: self.bottom() + pad - y,
        }
    }
    fn contains(self, x: u32, y: u32) -> bool {
        (self.x..self.right()).contains(&x) && (self.y..self.bottom()).contains(&y)
    }
    fn near(self, b: Self, height_slack: u32) -> bool {
        let (x, y) = self.center();
        let (u, v) = b.center();
        x.abs_diff(u) <= 4
            && y.abs_diff(v) <= 4
            && self.w.abs_diff(b.w) <= 8
            && self.h.abs_diff(b.h) <= height_slack
    }
}

// Bind a short-lived observation to the original packet, not just the point
// or page number. Don't keep another copy of the frame or arbitrary OCR text.
fn identity(frame: &VideoFrame) -> u64 {
    let mut hash = DefaultHasher::new();
    (
        frame.seq,
        frame.ts_us,
        frame.width,
        frame.height,
        &frame.jpeg,
    )
        .hash(&mut hash);
    hash.finish()
}

#[derive(Clone)]
pub(super) struct Guard {
    source: u64,
    nav: Navigation,
    button: Rect,
    rows: Vec<[u32; 2]>,
    status: Vec<labels::Status>,
}

fn recognize(frame: &std::sync::Arc<VideoFrame>) -> Option<Vec<Line>> {
    if !cfg!(target_os = "macos") || !frame.jpeg.ends_with(&[0xff, 0xd9]) {
        return None;
    }
    super::vision::labels(frame, &super::preview::SLOT)
}

pub(super) fn inspect(source: &std::sync::Arc<VideoFrame>) -> Option<Guard> {
    inspect_with(source, |_| recognize(source))
}

fn inspect_with(
    source: &VideoFrame,
    ocr: impl FnOnce(&VideoFrame) -> Option<Vec<Line>>,
) -> Option<Guard> {
    let list = CheckboxList::detect(&source.jpeg, source.width.into(), source.height.into())?;
    let rows: Vec<_> = list.centers().collect();
    drop(list);
    let lines = ocr(source)?;
    let nav = labels::navigation(&lines)?;
    let image = Image::decoded(source)?;
    let button = target(&image, &nav, &lines, &rows)?;
    Some(Guard {
        source: identity(source),
        nav,
        button,
        rows,
        status: labels::statuses(&lines)?,
    })
}

// The page indicator and navigation must be outside the list, and no second
// line of text (including a split "and submit") may share the button.
fn target(image: &Image, nav: &Navigation, lines: &[Line], rows: &[[u32; 2]]) -> Option<Rect> {
    let button = image.button(nav.label)?;
    let top = rows.first()?[1];
    let bottom = rows.last()?[1];
    if [button, nav.count]
        .iter()
        .any(|area| area.y <= bottom && area.bottom() > top)
        || button.intersects(nav.count)
        || lines
            .iter()
            .filter(|line| Rect::from(*line).intersects(button))
            .count()
            != 1
    {
        return None;
    }
    Some(button)
}

impl Guard {
    pub(super) fn point(&self) -> Point {
        let (x, y) = self.button.center();
        Point::new(x as i32, y as i32)
    }

    pub(super) fn verify(
        &self,
        source: &VideoFrame,
        current: &std::sync::Arc<VideoFrame>,
        scan: Option<super::vision::Labels>,
    ) -> bool {
        self.verified(source, current, |_| {
            match scan.filter(|s| s.matches(current)) {
                Some(s) => s.read(current),
                None => recognize(current),
            }
        })
        .is_some()
    }

    fn verified(
        &self,
        source: &VideoFrame,
        current: &VideoFrame,
        ocr: impl FnOnce(&VideoFrame) -> Option<Vec<Line>>,
    ) -> Option<()> {
        if (source.width, source.height) != (current.width, current.height)
            || !(1..(1 << 31)).contains(&current.seq.wrapping_sub(source.seq))
            || current.ts_us < source.ts_us
            || source.jpeg == current.jpeg
            || identity(source) != self.source
        {
            return None;
        }
        let lines = ocr(current)?;
        let nav = labels::navigation(&lines)?;
        if !self.nav.agrees(&nav) {
            return None;
        }
        let after = Image::decoded(current)?;
        let button = target(&after, &nav, &lines, &self.rows)?;
        if self.button != button {
            return None;
        }
        let before = Image::decoded(source)?;
        let changes = labels::status_changes(&self.status, &lines)?;
        before
            .same_scene(
                &after,
                &self.rows,
                &changes,
                self.nav.count.union(nav.count),
                button,
            )
            .then_some(())
    }
}
