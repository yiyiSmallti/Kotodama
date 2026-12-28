//! Local, sampled screen dynamics for direct vision requests. Feed accepted
//! frames only while observation is allowed. Reset on pause, stop, new task or
//! privacy boundary, and do not feed frames while suspended. Nothing here owns
//! a provider, an action, or any authority to retry one.

mod history;
mod keyframes;
mod tiles;

use std::{
    sync::{Arc, Mutex, Weak},
    time::Duration,
};

use kotodama_proto::VideoFrame;
use tokio::{
    runtime::Handle,
    sync::{Notify, Semaphore},
    task::JoinHandle,
    time::Instant,
};

use history::History;

const PERIOD: Duration = Duration::from_millis(100);
const STALE: Duration = Duration::from_secs(3);
const RECALL: Duration = Duration::from_secs(12);
const BRIEF: Duration = Duration::from_secs(2);
// Bound concurrent full RGB decodes across sessions, including a decode that
// outlives the session which submitted it.
static DECODERS: Semaphore = Semaphore::const_new(2);

#[derive(Clone, Copy)]
struct Stamp {
    seq: u32,
    ts_us: u64,
    size: (u16, u16),
    arrived: Instant,
}

impl Stamp {
    fn new(frame: &VideoFrame) -> Self {
        Self {
            seq: frame.seq,
            ts_us: frame.ts_us,
            size: (frame.width, frame.height),
            arrived: Instant::now(),
        }
    }

    // Neither a stalled capture clock nor a burst of old packets can make
    // observations look fresher than they are.
    fn since(self, old: Self) -> Duration {
        self.arrived
            .saturating_duration_since(old.arrived)
            .max(Duration::from_micros(self.ts_us.saturating_sub(old.ts_us)))
    }

    fn discontinuity(self, old: Self) -> bool {
        self.size != old.size || self.ts_us < old.ts_us || self.since(old) > STALE
    }
}

#[derive(Default)]
pub(super) struct Perception {
    worker: Option<Worker>,
    latest: Option<Stamp>,
    keep_jpegs: bool,
    history: Option<Arc<Mutex<History>>>,
}

impl Perception {
    /// Default observation keeps only tile statistics after analysis.
    pub(super) fn observe(&mut self, frame: Arc<VideoFrame>) {
        self.enqueue(frame, false);
    }

    /// Only for sessions with visual recall explicitly enabled.
    pub(super) fn observe_with_recall(&mut self, frame: Arc<VideoFrame>) {
        self.enqueue(frame, true);
    }

    // Never decode, copy JPEG data, or wait for worker capacity here. One
    // pending frame replaces any unread predecessor.
    fn enqueue(&mut self, frame: Arc<VideoFrame>, keep_jpegs: bool) {
        if self.keep_jpegs != keep_jpegs {
            // Jobs in flight must not write across either privacy boundary.
            self.reset();
        }
        let stamp = Stamp::new(&frame);
        if let Some(prev) = self.latest {
            if !matches!(stamp.seq.wrapping_sub(prev.seq), 1..=0x7fff_ffff) {
                return;
            }
            if stamp.discontinuity(prev) {
                self.reset();
            }
        }
        if !tiles::within_budget(&frame) {
            self.reset();
            return;
        }
        if self.worker.as_ref().is_none_or(|w| w.task.is_finished()) {
            let Ok(handle) = Handle::try_current() else {
                return;
            };
            self.worker = Some(Worker::start(&handle));
        }
        self.latest = Some(stamp);
        self.keep_jpegs = keep_jpegs;
        let history = self.history.get_or_insert_with(Default::default);
        if let Some(worker) = &self.worker {
            worker.input.put(Job {
                frame,
                stamp,
                keep_jpegs,
                history: Arc::downgrade(history),
            });
        }
    }

    /// Invalidate the entire generation, including work already in the blocking
    /// pool. Preserve the worker's rate limit even across rapid reset/resume.
    pub(super) fn reset(&mut self) {
        self.latest = None;
        self.keep_jpegs = false;
        self.history = None;
        if let Some(worker) = &self.worker {
            worker.input.take();
        }
    }

    fn current(&self, frame: &VideoFrame) -> Option<Stamp> {
        let last = self.latest?;
        (last.seq == frame.seq
            && last.ts_us == frame.ts_us
            && last.size == (frame.width, frame.height)
            && last.arrived.elapsed() <= STALE)
            .then_some(last)
    }

    /// Read-only lookup in this observation generation. No decoding, waiting
    /// for the worker, consuming hints or sending images from this path.
    pub(super) fn recall(&self, current: &VideoFrame) -> Option<Arc<VideoFrame>> {
        if !self.keep_jpegs {
            return None;
        }
        let stamp = self.current(current)?;
        self.history
            .as_ref()?
            .try_lock()
            .ok()?
            .recall(stamp, current)
    }

    /// Consume intermediate events once, just before a *new* vision decision.
    /// Includes the newline expected by dialogue::add_hint.
    pub(super) fn hint(&mut self, frame: &VideoFrame) -> Option<String> {
        let current = self.current(frame)?;
        self.history.as_ref()?.try_lock().ok()?.hint(current)
    }

    /// Positive evidence only. Missing, busy or lagging analysis is never a
    /// reason to delay a request or to relax the normal frame checks.
    pub(super) fn unsettled(&mut self, frame: &VideoFrame) -> bool {
        let Some(current) = self.current(frame) else {
            return false;
        };
        self.history
            .as_ref()
            .and_then(|history| history.try_lock().ok())
            .is_some_and(|history| history.unsettled(current))
    }
}

struct Job {
    frame: Arc<VideoFrame>,
    stamp: Stamp,
    keep_jpegs: bool,
    history: Weak<Mutex<History>>,
}

impl Job {
    fn analyze(self) {
        if self.history.strong_count() == 0 || self.stamp.arrived.elapsed() > STALE {
            return;
        }
        let grid = tiles::decode(&self.frame);
        let image = self.keep_jpegs.then_some(self.frame);
        // Do not hold the generation alive during decode. Even a reset that
        // races the upgrade below can only leave us writing to detached state.
        if let Some(history) = self.history.upgrade() {
            if let Ok(mut history) = history.lock() {
                match grid {
                    Some(grid) if self.stamp.arrived.elapsed() <= STALE => {
                        history.observe(self.stamp, grid, image);
                    }
                    _ => *history = History::default(),
                }
            }
        }
    }
}

// Wake on the transition from empty to occupied. Unlike taking a LatestSlot
// before waiting for a permit, this lets reset and newer frames replace even
// the packet waiting for a decoder or a blocking-pool thread.
#[derive(Default)]
struct Inbox {
    pending: Mutex<Option<Job>>,
    ready: Notify,
}

impl Inbox {
    fn put(&self, job: Job) {
        let previous = self.pending.lock().unwrap().replace(job);
        if previous.is_none() {
            self.ready.notify_one();
        }
    }

    fn take(&self) -> Option<Job> {
        self.pending.lock().unwrap().take()
    }
}

struct Worker {
    input: Arc<Inbox>,
    task: JoinHandle<()>,
}

impl Worker {
    fn start(handle: &Handle) -> Self {
        let input = Arc::new(Inbox::default());
        let task = handle.spawn(Self::run(input.clone()));
        Self { input, task }
    }

    async fn run(input: Arc<Inbox>) {
        let mut observed = Weak::<Mutex<History>>::new();
        loop {
            // A silent capture stream cannot drive per-sample expiry. Release
            // its JPEGs once stale, without keeping a reset generation alive.
            if observed.strong_count() == 0 {
                input.ready.notified().await;
            } else if tokio::time::timeout(STALE, input.ready.notified())
                .await
                .is_err()
            {
                if let Some(owner) = observed.upgrade() {
                    if let Ok(mut history) = owner.try_lock() {
                        *history = History::default();
                        observed = Weak::new();
                    }
                }
                continue;
            }
            let Ok(permit) = DECODERS.acquire().await else {
                return;
            };
            let slot = input.clone();
            // Hold the permit until the actual decode completes, even if the
            // async owner is cancelled. Never hold an inbox lock during work.
            let cost = tokio::task::spawn_blocking(move || {
                let _permit = permit;
                let job = slot.take()?;
                let owner = if job.keep_jpegs {
                    job.history.clone()
                } else {
                    Weak::new()
                };
                let started = std::time::Instant::now();
                job.analyze();
                Some((started.elapsed(), owner))
            })
            .await;
            // At most 10 Hz. Target 10% of one core on costly streams,
            // without charging time spent waiting for a free decoder.
            let delay = match cost {
                Ok(Some((spent, owner))) => {
                    observed = owner;
                    PERIOD.saturating_sub(spent).max(spent.saturating_mul(9))
                }
                Ok(None) => continue, // reset before the worker started
                Err(_) => PERIOD,
            };
            tokio::time::sleep(delay.min(STALE)).await;
        }
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.input.take();
        self.task.abort();
    }
}

#[cfg(test)]
mod tests;
