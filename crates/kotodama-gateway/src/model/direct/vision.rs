//! Bounded, optional local recognition. A late result has no authority.
use kotodama_ocr::Line;
use kotodama_proto::VideoFrame;
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};
use tokio::sync::Semaphore;

// Vision can block for longer than the entire HTTP timeout, before the
// HTTP request even starts. Keep at most one native call in flight, with
// no queue and no runtime shutdown dependency. A late hint has no reader.
#[cfg(target_os = "macos")]
pub(super) fn optional_hint<T: Send + 'static>(
    slots: &'static Semaphore,
    budget: Duration,
    work: impl FnOnce() -> Option<T> + Send + 'static,
) -> Option<T> {
    let start = Instant::now();
    let rx = start_scan(slots, work)?;
    rx.recv_timeout(budget.saturating_sub(start.elapsed()))
        .ok()?
}

// Navigation can overlap its first scan with a model request. Keep the permit
// until the native call finishes, even if that caller has already gone away.
pub(super) fn start_scan<T: Send + 'static>(
    slots: &'static Semaphore,
    work: impl FnOnce() -> Option<T> + Send + 'static,
) -> Option<mpsc::Receiver<Option<T>>> {
    let permit = slots.try_acquire().ok()?;
    let (tx, rx) = mpsc::sync_channel(1);
    std::thread::Builder::new()
        .name("local-vision".into())
        .spawn(move || {
            let value = work();
            drop(permit);
            let _ = tx.send(value);
        })
        .ok()?;
    Some(rx)
}

// Only a blocking decision worker waits here. Share the input JPEG by
// reference and never keep a backlog while a native request is stalled.
pub(super) fn labels(frame: &Arc<VideoFrame>, slots: &'static Semaphore) -> Option<Vec<Line>> {
    Labels::start(frame, slots)?.read(frame)
}

// Pure text recognition, never a stored decision or permission to click.
// A receiver belongs to one observation and cannot be polled after replacement.
pub(super) struct Labels {
    source: std::sync::Weak<VideoFrame>,
    started: Instant,
    results: mpsc::Receiver<Option<Vec<Line>>>,
}

impl Labels {
    pub fn start(frame: &Arc<VideoFrame>, slots: &'static Semaphore) -> Option<Self> {
        let source = Arc::downgrade(frame);
        let started = Instant::now();
        let frame = frame.clone();
        let results = start_scan(slots, move || {
            kotodama_ocr::recognize(&frame.jpeg, frame.width.into(), frame.height.into()).ok()
        })?;
        Some(Self {
            source,
            started,
            results,
        })
    }

    pub fn matches(&self, frame: &Arc<VideoFrame>) -> bool {
        self.source.ptr_eq(&Arc::downgrade(frame))
    }

    pub fn read(self, frame: &Arc<VideoFrame>) -> Option<Vec<Line>> {
        if !self.matches(frame) {
            return None;
        }
        let left = Duration::from_millis(400).checked_sub(self.started.elapsed())?;
        self.results.recv_timeout(left).ok()?
    }
}

// A lookup matches a user-supplied service name, never model-supplied
// text. Return just one rectangle. No OCR content crosses the worker.
fn lookup_box(name: &str, lines: &[Line]) -> Option<[u32; 4]> {
    let name = name.trim().to_lowercase();
    if !(2..=80).contains(&name.chars().count()) {
        return None;
    }
    let mut candidates = lines.iter().filter(|line| {
        if !(0.9..=1.0).contains(&line.confidence) || line.h == 0 || line.w == 0 {
            return false;
        }
        let text = line.text.trim().to_lowercase();
        text.strip_prefix(&name).is_some_and(|rest| {
            !(name.ends_with(|c: char| c.is_ascii_alphanumeric())
                && rest.starts_with(|c: char| c.is_ascii_alphanumeric()))
        })
    });
    let line = candidates.next()?;
    candidates
        .next()
        .is_none()
        .then_some([line.x, line.y, line.w, line.h])
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum LookupHit {
    Inside,
    Outside,
    Pending,
    Unavailable,
}

pub(super) struct LookupCheck {
    seq: u32,
    result: mpsc::Receiver<Option<[u32; 4]>>,
}

impl LookupCheck {
    // Run beside inference. A busy worker, a late result or a new
    // observation cannot delay a decision or affect a different image.
    pub(super) fn start(image: &Arc<VideoFrame>, name: String) -> Option<Self> {
        static SLOT: Semaphore = Semaphore::const_new(1);
        let seq = image.seq;
        let frame = image.clone();
        let result = start_scan(&SLOT, move || {
            let lines =
                kotodama_ocr::recognize(&frame.jpeg, frame.width.into(), frame.height.into())
                    .ok()?;
            lookup_box(&name, &lines)
        })?;
        Some(Self { seq, result })
    }

    pub(super) fn hit(self, seq: u32, at: kotodama_proto::Point) -> LookupHit {
        if self.seq != seq {
            return LookupHit::Unavailable;
        }
        let [x, y, w, h] = match self.result.try_recv() {
            Ok(Some(area)) => area,
            Err(mpsc::TryRecvError::Empty) => return LookupHit::Pending,
            _ => return LookupHit::Unavailable,
        };
        // Include the surrounding padding of a typical text control.
        let pad = (h / 2).clamp(4, 24);
        let inside = |pos: i32, start: u32, size: u32| {
            u32::try_from(pos).is_ok_and(|p| {
                (start.saturating_sub(pad)..start.saturating_add(size).saturating_add(pad))
                    .contains(&p)
            })
        };
        if inside(at.x, x, w) && inside(at.y, y, h) {
            LookupHit::Inside
        } else {
            LookupHit::Outside
        }
    }

    #[cfg(test)]
    pub(super) fn pending(seq: u32) -> (mpsc::SyncSender<Option<[u32; 4]>>, Self) {
        let (tx, result) = mpsc::sync_channel(1);
        (tx, Self { seq, result })
    }

    #[cfg(test)]
    pub(super) fn ready(seq: u32, area: [u32; 4]) -> Self {
        let (tx, result) = mpsc::sync_channel(1);
        tx.send(Some(area)).unwrap();
        Self { seq, result }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lookup_requires_one_confident_label_and_never_reuses_a_different_frame() {
        let line = |name: &str, confidence| Line {
            text: name.into(),
            confidence,
            x: 114,
            y: 105,
            w: 164,
            h: 22,
        };
        let strong = line("Harbour – index", 0.98);
        let labels = [strong.clone(), line("Harbours", 1.0), line("Harbour", 0.3)];
        let area = lookup_box("harbour", &labels).unwrap();
        assert_eq!(area, [114, 105, 164, 22]);
        assert!(lookup_box("Harbour", &[strong.clone(), strong]).is_none());
        assert!(lookup_box("x", &[line("X", 1.)]).is_none());
        assert!(lookup_box("Harbour", &[line("Harbour", f32::NAN)]).is_none());
        assert!(lookup_box("松林", &[line("松林阅读", 1.)]).is_some());
        let at = kotodama_proto::Point::new(143, 116);
        assert_eq!(LookupCheck::ready(10, area).hit(10, at), LookupHit::Inside);
        assert_eq!(
            LookupCheck::ready(10, area).hit(11, at),
            LookupHit::Unavailable
        );
        assert_eq!(
            LookupCheck::ready(10, area).hit(10, kotodama_proto::Point::new(143, 167)),
            LookupHit::Outside
        );
        let (_sender, result) = mpsc::sync_channel(1);
        assert_eq!(
            LookupCheck { seq: 10, result }.hit(10, at),
            LookupHit::Pending
        );
        let (sender, result) = mpsc::sync_channel(1);
        sender.send(None).unwrap();
        assert_eq!(
            LookupCheck { seq: 10, result }.hit(10, at),
            LookupHit::Unavailable
        );
    }

    fn frame(seq: u32) -> Arc<VideoFrame> {
        Arc::new(VideoFrame {
            seq,
            ts_us: 100,
            width: 400,
            height: 300,
            jpeg: vec![1, 2, 3],
        })
    }

    fn prepared(source: &Arc<VideoFrame>, age: Duration) -> Labels {
        let (tx, results) = mpsc::sync_channel(1);
        tx.send(Some(Vec::new())).unwrap();
        Labels {
            source: Arc::downgrade(source),
            started: Instant::now() - age,
            results,
        }
    }

    #[test]
    fn only_the_live_source_can_consume_prepared_labels() {
        let source = frame(12);
        let scan = prepared(&source, Duration::ZERO);
        assert!(scan.matches(&source.clone()));
        assert!(!scan.matches(&frame(13)));
        // Even a new observation with the same seq, ts and JPEG must recheck.
        assert!(scan.read(&frame(12)).is_none());
        assert!(prepared(&source, Duration::ZERO).read(&source).is_some());
        assert!(prepared(&source, Duration::from_secs(1))
            .read(&source)
            .is_none());
    }

    #[test]
    fn pending_recognition_does_not_retain_the_picture_or_block_replacement() {
        let source = frame(12);
        let (tx, results) = mpsc::sync_channel(1);
        let scan = Labels {
            source: Arc::downgrade(&source),
            started: Instant::now(),
            results,
        };
        let weak = Arc::downgrade(&source);
        drop(source);
        assert!(weak.upgrade().is_none());
        assert!(scan.read(&frame(13)).is_none());
        assert!(tx.send(Some(Vec::new())).is_err());
    }
}
