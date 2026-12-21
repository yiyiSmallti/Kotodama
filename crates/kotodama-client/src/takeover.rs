//! Local kill switch: the user grabbing the mouse or pressing Esc stops the
//! model at once, without a network round trip.
//!
//! A poller samples the physical cursor and the Esc key every few
//! milliseconds. Anything that happens while the executor is *not* injecting
//! input (plus a short grace period for injected events to settle) is the
//! user: the executor's queue is cancelled locally on the spot, new actions
//! are refused for a hold period, and the gateway is told afterwards
//! (`stop` with reason `physical_takeover`) so it can interrupt the model.
//!
//! Polling instead of OS hooks keeps this portable (X11, macOS, Windows via
//! `device_query`), at the cost of up to one poll interval of latency. It can
//! not see input on Wayland.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use kotodama_media::SessionClock;
use tokio::sync::mpsc;
use tracing::info;

use crate::executor::Executor;

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct TakeoverConfig {
    /// Cursor movement (px, OS units) between polls that counts as the user.
    pub move_threshold_px: i32,
    /// After an injected action ends, ignore input this long (event latency).
    pub grace_ms: u64,
    /// After a takeover, refuse new actions this long (renewed while the user keeps going).
    pub hold_ms: u64,
    pub poll_ms: u64,
}

impl Default for TakeoverConfig {
    fn default() -> Self {
        Self {
            move_threshold_px: 4,
            grace_ms: 150,
            hold_ms: 1500,
            poll_ms: 5,
        }
    }
}

/// Shared between the executor (which marks when it injects input) and the
/// poller (which marks takeovers).
#[derive(Default)]
pub struct Takeover {
    injecting: AtomicBool,
    /// Session clock when the last injected action ended.
    last_inject_end_us: AtomicU64,
    /// No actions run before this time.
    hold_until_us: AtomicU64,
}

impl Takeover {
    pub fn begin_inject(&self) {
        self.injecting.store(true, Ordering::SeqCst);
    }

    pub fn end_inject(&self, now_us: u64) {
        self.last_inject_end_us.store(now_us, Ordering::SeqCst);
        self.injecting.store(false, Ordering::SeqCst);
    }

    /// Whether input seen now may come from our own injection.
    pub fn maybe_ours(&self, now_us: u64, grace_us: u64) -> bool {
        self.injecting.load(Ordering::SeqCst)
            || now_us < self.last_inject_end_us.load(Ordering::SeqCst) + grace_us
    }

    pub fn hold(&self, until_us: u64) {
        self.hold_until_us.fetch_max(until_us, Ordering::SeqCst);
    }

    /// The user has (recently) taken over: actions must not run.
    pub fn held(&self, now_us: u64) -> bool {
        now_us < self.hold_until_us.load(Ordering::SeqCst)
    }
}

/// What the user did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Trip {
    Escape,
    MouseMoved { dx: i32, dy: i32 },
}

/// One sample of the physical input devices.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InputSample {
    pub cursor: (i32, i32),
    pub escape_down: bool,
}

/// Source of [`InputSample`]s: the OS in production, a fake in tests.
pub trait InputProbe {
    fn sample(&mut self) -> Option<InputSample>;
}

/// Builds the probe on the poller thread (OS handles need not be `Send`).
pub type ProbeFactory = Box<dyn FnOnce() -> anyhow::Result<Box<dyn InputProbe>> + Send>;

/// Pure decision logic, fed one sample per poll.
#[derive(Default)]
pub struct Detector {
    last: Option<InputSample>,
    /// The current Esc press already tripped.
    esc_tripped: bool,
}

impl Detector {
    pub fn observe(
        &mut self,
        s: InputSample,
        maybe_ours: bool,
        cfg: &TakeoverConfig,
    ) -> Option<Trip> {
        let prev = self.last.replace(s);
        if !s.escape_down {
            self.esc_tripped = false;
        }
        if maybe_ours {
            // Our own moves and key presses: just follow along.
            return None;
        }
        // Once per press. An Esc we injected is released before the grace
        // period ends; one still held after it is the user's.
        if s.escape_down && !self.esc_tripped {
            self.esc_tripped = true;
            return Some(Trip::Escape);
        }
        let prev = prev?;
        let (dx, dy) = (s.cursor.0 - prev.cursor.0, s.cursor.1 - prev.cursor.1);
        (dx.abs().max(dy.abs()) >= cfg.move_threshold_px).then_some(Trip::MouseMoved { dx, dy })
    }
}

/// Starts the poller thread. On a takeover it cancels `executor` immediately,
/// holds new actions, and reports the first trip of each episode on `trips`.
/// Returns once the probe is open (or failed to open).
pub fn spawn_poller(
    make_probe: ProbeFactory,
    cfg: TakeoverConfig,
    state: Arc<Takeover>,
    executor: Executor,
    clock: SessionClock,
    trips: mpsc::UnboundedSender<Trip>,
    stop: Arc<AtomicBool>,
) -> anyhow::Result<()> {
    let (ready_tx, ready_rx) = std::sync::mpsc::channel();
    std::thread::Builder::new()
        .name("takeover".into())
        .spawn(move || {
            let mut probe = match make_probe() {
                Ok(p) => {
                    let _ = ready_tx.send(Ok(()));
                    p
                }
                Err(e) => {
                    let _ = ready_tx.send(Err(e));
                    return;
                }
            };
            let mut det = Detector::default();
            let grace_us = cfg.grace_ms * 1000;
            while !stop.load(Ordering::Relaxed) {
                if let Some(s) = probe.sample() {
                    let now = clock.now_us();
                    if let Some(trip) = det.observe(s, state.maybe_ours(now, grace_us), &cfg) {
                        let new_episode = !state.held(now);
                        state.hold(now + cfg.hold_ms * 1000);
                        executor.cancel_all();
                        if new_episode {
                            info!(?trip, "physical takeover: cancelled queued actions");
                            if trips.send(trip).is_err() {
                                break;
                            }
                        }
                    }
                }
                std::thread::sleep(Duration::from_millis(cfg.poll_ms.max(1)));
            }
        })?;
    ready_rx
        .recv()
        .map_err(|_| anyhow::anyhow!("takeover thread died"))?
}

#[cfg(feature = "kill-switch")]
pub use native::NativeProbe;

#[cfg(feature = "kill-switch")]
mod native {
    use super::*;
    use device_query::{DeviceQuery, DeviceState, Keycode};

    /// Reads the real cursor and keyboard (X11, macOS, Windows).
    pub struct NativeProbe {
        dev: DeviceState,
    }

    impl NativeProbe {
        /// Fails without an X display (Linux) or accessibility permission (macOS).
        pub fn open() -> anyhow::Result<Self> {
            let dev = DeviceState::checked_new().ok_or_else(|| {
                anyhow::anyhow!(
                    "cannot read the mouse/keyboard (no X display, or missing accessibility permission)"
                )
            })?;
            Ok(Self { dev })
        }
    }

    impl InputProbe for NativeProbe {
        fn sample(&mut self) -> Option<InputSample> {
            let m = self.dev.get_mouse();
            let keys = self.dev.get_keys();
            Some(InputSample {
                cursor: m.coords,
                escape_down: keys.contains(&Keycode::Escape),
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(x: i32, y: i32, esc: bool) -> InputSample {
        InputSample {
            cursor: (x, y),
            escape_down: esc,
        }
    }

    #[test]
    fn detects_user_input_but_not_ours() {
        let cfg = TakeoverConfig::default();
        let mut d = Detector::default();
        assert_eq!(d.observe(s(0, 0, false), false, &cfg), None); // first sample
        assert_eq!(d.observe(s(2, 1, false), false, &cfg), None); // jitter
        assert_eq!(
            d.observe(s(30, 1, false), false, &cfg),
            Some(Trip::MouseMoved { dx: 28, dy: 0 })
        );
        // The executor moved the cursor: not a takeover, and the new position is the baseline.
        assert_eq!(d.observe(s(500, 400, false), true, &cfg), None);
        assert_eq!(d.observe(s(500, 400, false), false, &cfg), None);
        // Esc once per press; our own (short) Esc presses are ignored.
        assert_eq!(d.observe(s(500, 400, true), true, &cfg), None);
        assert_eq!(d.observe(s(500, 400, false), false, &cfg), None);
        assert_eq!(
            d.observe(s(500, 400, true), false, &cfg),
            Some(Trip::Escape)
        );
        assert_eq!(d.observe(s(500, 400, true), false, &cfg), None);
        // Pressed during our injection window and still held after it: the user's.
        assert_eq!(d.observe(s(500, 400, false), false, &cfg), None);
        assert_eq!(d.observe(s(500, 400, true), true, &cfg), None);
        assert_eq!(
            d.observe(s(500, 400, true), false, &cfg),
            Some(Trip::Escape)
        );
    }

    #[test]
    fn injection_window_and_hold() {
        let t = Takeover::default();
        assert!(!t.maybe_ours(1_000_000, 150_000));
        t.begin_inject();
        assert!(t.maybe_ours(1_000_000, 150_000));
        t.end_inject(1_000_000);
        assert!(t.maybe_ours(1_100_000, 150_000));
        assert!(!t.maybe_ours(1_200_000, 150_000));
        t.hold(2_000_000);
        assert!(t.held(1_999_999) && !t.held(2_000_000));
    }
}
