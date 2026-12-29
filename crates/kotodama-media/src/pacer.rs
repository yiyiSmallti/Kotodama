//! Frame pacing and latest-only delivery.
//!
//! Low latency for a video model is mostly about never queueing stale frames:
//! if the consumer is slower than the producer, intermediate frames are
//! dropped and only the newest one is delivered.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::sync::Notify;

/// Decides whether a captured frame should be sent, given how much changed.
#[derive(Clone, Debug)]
pub struct FrameScheduler {
    min_gap_us: u64,
    idle_gap_us: u64,
    last_sent_us: Option<u64>,
}

impl FrameScheduler {
    /// `max_fps` while the screen changes, `idle_fps` keyframes while it is static.
    pub fn new(max_fps: f32, idle_fps: f32) -> Self {
        let gap = |fps: f32| (1_000_000.0 / fps.max(0.01)) as u64;
        Self {
            min_gap_us: gap(max_fps),
            idle_gap_us: gap(idle_fps),
            last_sent_us: None,
        }
    }

    /// Capture interval to use for polling the screen.
    pub fn poll_interval(&self) -> Duration {
        Duration::from_micros(self.min_gap_us)
    }

    /// Poll a resting desktop at most 10 times a second unless the next
    /// idle keyframe is due sooner. Do not speed up a slower preset.
    pub fn resting_interval(&self, now_us: u64) -> Duration {
        let left = self.last_sent_us.map_or(0, |last| {
            self.idle_gap_us.saturating_sub(now_us.saturating_sub(last))
        });
        Duration::from_micros(left.min(100_000).max(self.min_gap_us))
    }

    /// Returns true if the frame captured at `now_us` should be sent.
    /// `changed` says whether the change detector saw any difference.
    pub fn should_send(&mut self, now_us: u64, changed: bool, force: bool) -> bool {
        let since = self.last_sent_us.map(|t| now_us.saturating_sub(t));
        let send = match since {
            None => true,
            Some(_) if force => true,
            Some(d) if changed => d + 500 >= self.min_gap_us, // small slack for timer jitter
            Some(d) => d >= self.idle_gap_us,
        };
        if send {
            self.last_sent_us = Some(now_us);
        }
        send
    }
}

struct SlotInner<T> {
    value: Option<T>,
    overwritten: u32,
    closed: bool,
}

/// Single-value mailbox: `put` replaces whatever is unread.
pub struct LatestSlot<T> {
    inner: Arc<(Mutex<SlotInner<T>>, Notify)>,
}

impl<T> Clone for LatestSlot<T> {
    fn clone(&self) -> Self {
        Self {
            inner: self.inner.clone(),
        }
    }
}

impl<T> Default for LatestSlot<T> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T> LatestSlot<T> {
    pub fn new() -> Self {
        Self {
            inner: Arc::new((
                Mutex::new(SlotInner {
                    value: None,
                    overwritten: 0,
                    closed: false,
                }),
                Notify::new(),
            )),
        }
    }

    /// Stores `v`, dropping any unread value. Returns true if one was dropped.
    pub fn put(&self, v: T) -> bool {
        let dropped = {
            let mut g = self.inner.0.lock().unwrap();
            let dropped = g.value.replace(v).is_some();
            if dropped {
                g.overwritten += 1;
            }
            dropped
        };
        self.inner.1.notify_one();
        dropped
    }

    pub fn close(&self) {
        self.inner.0.lock().unwrap().closed = true;
        self.inner.1.notify_waiters();
        self.inner.1.notify_one();
    }

    /// Takes the value without waiting.
    pub fn try_take(&self) -> Option<(T, u32)> {
        let mut g = self.inner.0.lock().unwrap();
        let v = g.value.take()?;
        let n = std::mem::take(&mut g.overwritten);
        Some((v, n))
    }

    /// Waits for a value. Returns it with the number of values dropped since the
    /// last take, or `None` once closed and empty.
    pub async fn take(&self) -> Option<(T, u32)> {
        loop {
            let notified = self.inner.1.notified();
            {
                let mut g = self.inner.0.lock().unwrap();
                if let Some(v) = g.value.take() {
                    let n = std::mem::take(&mut g.overwritten);
                    return Some((v, n));
                }
                if g.closed {
                    return None;
                }
            }
            notified.await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resting_poll_respects_the_next_keyframe_and_the_configured_limit() {
        let mut s = FrameScheduler::new(30.0, 2.0);
        assert!(s.should_send(0, true, false));
        assert_eq!(s.resting_interval(100_000), Duration::from_millis(100));
        assert_eq!(s.resting_interval(450_000), Duration::from_millis(50));
        assert_eq!(s.resting_interval(480_000), s.poll_interval());
        for (fps, idle) in [(4., 1.), (8., 2.), (30., 30.)] {
            let mut s = FrameScheduler::new(fps, idle);
            assert!(s.should_send(0, true, false));
            assert_eq!(s.resting_interval(0), s.poll_interval());
        }
    }

    #[test]
    fn scheduler_rates() {
        let mut s = FrameScheduler::new(10.0, 1.0);
        assert!(s.should_send(0, true, false));
        assert!(!s.should_send(50_000, true, false)); // too soon at 10 fps
        assert!(s.should_send(100_000, true, false));
        assert!(!s.should_send(600_000, false, false)); // static, idle 1 fps
        assert!(s.should_send(1_100_000, false, false));
        assert!(s.should_send(1_110_000, false, true)); // forced
    }

    #[tokio::test]
    async fn slot_keeps_latest() {
        let slot = LatestSlot::new();
        assert!(!slot.put(1));
        assert!(slot.put(2));
        assert!(slot.put(3));
        assert_eq!(slot.take().await, Some((3, 2)));
        let s2 = slot.clone();
        let h = tokio::spawn(async move { s2.take().await });
        tokio::time::sleep(Duration::from_millis(10)).await;
        slot.put(9);
        assert_eq!(h.await.unwrap(), Some((9, 0)));
        slot.close();
        assert_eq!(slot.take().await, None);
    }
}
