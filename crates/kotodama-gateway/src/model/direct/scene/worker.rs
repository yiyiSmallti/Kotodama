//! One blocking job per session. A newer frame replaces, never queues behind,
//! the one being inspected. Only the session may publish verified locations.
use super::{matches, tracking, Annotation, Located, VideoFrame};
use std::sync::Arc;
use tokio::sync::watch;

pub(super) struct Job {
    pub revision: u64,
    pub from: Arc<VideoFrame>,
    pub marks: Vec<Annotation>,
    pub previous: tracking::Offsets,
    pub prepared: Option<Arc<tracking::Reference>>,
    pub question: Option<String>,
    pub latest: watch::Receiver<Arc<VideoFrame>>,
}

impl Job {
    pub fn run(mut self) -> Located {
        let prepared = self.prepared.or_else(|| {
            self.latest.has_changed().ok()?;
            tracking::Reference::prepare(&self.from, &self.marks).map(Arc::new)
        });
        // Capture *after* preparing the original. If an animation overtakes
        // the destination scan too, check one fresher image in the same job.
        // Do not hold the watch lock across decoding, OCR or the search.
        let mut checked = self.latest.borrow_and_update().clone();
        let mut observation = tracking::Observation::default();
        if let Some(reference) = &prepared {
            for pass in 0..2 {
                if self.latest.has_changed().is_err() {
                    break;
                }
                let mut next = reference
                    .observe(&checked, self.previous, || {
                        text_boxes(
                            self.question.as_deref()?,
                            &self.from,
                            &checked,
                            self.marks.first()?,
                        )
                    })
                    .unwrap_or_default();
                // An intervening obstruction must still revoke speech even
                // if the earlier pixels have returned by the second pass.
                if pass > 0 {
                    next.changed |= observation.changed || observation.marks != next.marks;
                    for (slot, mark) in next.marks.iter_mut().enumerate() {
                        if !observation.marks.get(slot).is_some_and(Option::is_some) {
                            *mark = None;
                        }
                    }
                }
                observation = next;
                if pass != 0
                    || reference.needs_text()
                    || !self.latest.has_changed().unwrap_or(false)
                {
                    break;
                }
                let newest = self.latest.borrow_and_update().clone();
                if matches(&checked, &newest) {
                    break;
                }
                checked = newest;
            }
        }
        Located {
            revision: self.revision,
            from: self.from,
            checked,
            prepared,
            observation,
        }
    }
}

#[cfg(not(target_os = "macos"))]
fn text_boxes(
    _: &str,
    _: &VideoFrame,
    _: &VideoFrame,
    _: &Annotation,
) -> Option<(Annotation, Annotation)> {
    None
}

#[cfg(target_os = "macos")]
fn text_boxes(
    question: &str,
    from: &VideoFrame,
    to: &VideoFrame,
    mark: &Annotation,
) -> Option<(Annotation, Annotation)> {
    use super::super::preview;
    let _slot = preview::SLOT.try_acquire().ok()?;
    let read = |image: &VideoFrame| {
        let lines =
            kotodama_ocr::recognize(&image.jpeg, image.width.into(), image.height.into()).ok()?;
        label(question, &lines)
    };
    let (name, old) = read(from)?;
    let [lo, hi] = old.points.as_slice() else {
        return None;
    };
    let at = super::center(mark)?;
    let p = super::center(&old)?;
    if at.x.abs_diff(p.x) > (hi.x - lo.x).unsigned_abs() / 2 + 14
        || at.y.abs_diff(p.y) > (hi.y - lo.y).unsigned_abs() / 2 + 14
    {
        return None;
    }
    let (found, new) = read(to)?;
    (name == found).then_some((old, new))
}

// Never use the ordinal of an identical label as an identity across frames.
// A faint copy still counts, even if it could not itself be selected.
#[cfg(any(test, target_os = "macos"))]
pub(super) fn label(question: &str, lines: &[kotodama_ocr::Line]) -> Option<(String, Annotation)> {
    let mark = super::super::preview::target(question, lines)?;
    let [lo, hi] = mark.points.as_slice() else {
        return None;
    };
    let line = lines.iter().find(|line| {
        line.x == lo.x as u32
            && line.y == lo.y as u32
            && line.w == lo.x.abs_diff(hi.x) + 1
            && line.h == lo.y.abs_diff(hi.y) + 1
    })?;
    let normalize = |value: &str| {
        value
            .chars()
            .filter(|c| !c.is_whitespace())
            .map(|c| {
                if c == '’' {
                    '\''
                } else {
                    c.to_ascii_lowercase()
                }
            })
            .collect::<String>()
    };
    let name = normalize(&line.text);
    (line.confidence >= 0.8
        && lines
            .iter()
            .filter(|other| normalize(&other.text) == name)
            .count()
            == 1)
        .then_some((name, mark))
}
