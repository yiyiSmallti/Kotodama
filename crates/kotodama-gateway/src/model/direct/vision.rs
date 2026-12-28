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

#[cfg(test)]
mod tests {
    use super::*;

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
