//! Screen sources and the revocable live microphone channel.

use kotodama_media::RawFrame;
use kotodama_proto::Size;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use tokio::sync::{mpsc, watch};

// Publish the device and mute state together. An interrupting mic change may
// race a user mute, but it must never restore the previous listening choice.
const MUTED: u64 = 1;
const OFFLINE: u64 = 2;

#[derive(Clone, Default)]
pub(crate) struct MicGate(Arc<AtomicU64>);

impl MicGate {
    pub(crate) fn epoch(&self) -> u64 {
        self.0.load(Ordering::Acquire)
    }

    pub(crate) fn accepts(&self, epoch: u64) -> bool {
        epoch & OFFLINE == 0 && epoch == self.epoch()
    }

    pub(crate) fn available(&self) -> bool {
        self.epoch() & OFFLINE == 0
    }

    pub(crate) fn mute(&self, muted: bool) -> bool {
        // A complete mute/unmute cycle must invalidate in-flight work too.
        self.transition(MUTED, muted)
    }

    fn route(&self, available: bool) {
        self.transition(OFFLINE, !available);
    }

    fn transition(&self, flag: u64, set: bool) -> bool {
        let mut old = self.epoch();
        let unmute = flag == MUTED && !set;
        if unmute && old & OFFLINE != 0 {
            return false;
        }
        loop {
            if flag == MUTED && (old & MUTED != 0) == set {
                return true;
            }
            let new = (old.wrapping_add(4) & !flag) | if set { flag } else { 0 };
            match self
                .0
                .compare_exchange(old, new, Ordering::AcqRel, Ordering::Acquire)
            {
                Ok(_) => return true,
                // Don't retry a stale unmute against a different microphone.
                Err(_) if unmute => return false,
                Err(actual) => old = actual,
            }
        }
    }
}

pub(crate) struct MicFrame {
    pub epoch: u64,
    pub samples: Vec<i16>,
}

/// The live source keeps this sender across device replacements. The owner
/// calls `opened` before enabling callbacks and `closed` when retiring a route.
#[derive(Clone)]
pub struct MicSender(Arc<MicOutput>);

struct MicOutput {
    gate: MicGate,
    frames: mpsc::Sender<MicFrame>,
    route: watch::Sender<bool>,
}

impl Drop for MicOutput {
    fn drop(&mut self) {
        // Invalidate the writer even on an unexpected owner exit.
        self.gate.route(false);
    }
}

impl MicSender {
    pub fn opened(&self) {
        self.0.gate.route(true);
        self.0.route.send_replace(true);
    }

    pub fn closed(&self) {
        self.0.gate.route(false);
        self.0.route.send_replace(false);
    }

    pub fn is_closed(&self) -> bool {
        self.0.frames.is_closed()
    }

    /// Read before resampling. Reset all partial samples on change. Odd
    /// values mean muted, including across a replacement of the device.
    pub fn epoch(&self) -> u64 {
        self.0.gate.epoch()
    }

    /// Never wait for the session loop from a sound card callback.
    pub fn send(&self, epoch: u64, mut samples: Vec<i16>) {
        if !self.0.gate.accepts(epoch) {
            return;
        }
        if epoch & MUTED != 0 {
            samples.fill(0);
        }
        let _ = self.0.frames.try_send(MicFrame { epoch, samples });
    }
}

/// Live input for [`crate::ClientIo::live_mic`]. Route notifications use a
/// separate channel so they cannot be dropped when the PCM queue is full.
pub struct MicReceiver {
    pub(crate) gate: MicGate,
    pub(crate) status: Option<MicStatusHandler>,
    frames: mpsc::Receiver<MicFrame>,
    route: watch::Receiver<bool>,
}

pub(crate) type MicStatusHandler = Box<dyn Fn(bool, bool) + Send + Sync>;

pub(crate) enum MicEvent {
    Route(bool),
    Frame(MicFrame),
}

impl MicReceiver {
    /// Report (available, listening) immediately, then on the session thread.
    /// The device can already be active while the client connects. This
    /// replaces the simpler Watch::listening notification for this source.
    pub fn on_status(&mut self, report: impl Fn(bool, bool) + Send + Sync + 'static) {
        let epoch = self.gate.epoch();
        report(epoch & OFFLINE == 0, epoch & (OFFLINE | MUTED) == 0);
        self.status = Some(Box::new(report));
    }

    pub(crate) fn initial_route(&mut self) -> bool {
        *self.route.borrow_and_update() && self.gate.available()
    }

    pub(crate) async fn recv(&mut self) -> Option<MicEvent> {
        loop {
            tokio::select! {
                biased;
                change = self.route.changed() => {
                    change.ok()?;
                    return Some(MicEvent::Route(self.initial_route()));
                }
                frame = self.frames.recv() => {
                    let frame = frame?;
                    // A new callback can win between polling the two queues.
                    // Order the route boundary before accepting any new PCM.
                    if self.gate.accepts(frame.epoch) && !self.route.has_changed().unwrap_or(true) {
                        return Some(MicEvent::Frame(frame));
                    }
                }
            }
        }
    }
}

impl Drop for MicReceiver {
    fn drop(&mut self) {
        self.gate.route(false);
    }
}

/// Bounded live PCM with a generation shared by capture, session and writer.
/// The initial state has no device until the owner calls [`MicSender::opened`].
pub fn microphone_channel(capacity: usize) -> (MicSender, MicReceiver) {
    let gate = MicGate(Arc::new(AtomicU64::new(OFFLINE)));
    let (tx, frames) = mpsc::channel(capacity);
    let (notify, route) = watch::channel(false);
    let sender = MicSender(Arc::new(MicOutput {
        gate: gate.clone(),
        frames: tx,
        route: notify,
    }));
    (
        sender,
        MicReceiver {
            gate,
            status: None,
            frames,
            route,
        },
    )
}

/// Something that can produce full-display frames.
pub trait ScreenSource: Send {
    /// Physical pixel size of the display (the coordinate space actions map to).
    fn size(&self) -> Size;
    fn capture(&mut self) -> anyhow::Result<RawFrame>;
}

/// A moving test pattern: lets the whole pipeline run on machines without a
/// display (CI, containers) and gives the change detector something to see.
pub struct SyntheticScreen {
    size: Size,
    tick: u32,
}

impl SyntheticScreen {
    pub fn new(width: u32, height: u32) -> Self {
        Self {
            size: Size::new(width, height),
            tick: 0,
        }
    }
}

impl ScreenSource for SyntheticScreen {
    fn size(&self) -> Size {
        self.size
    }

    fn capture(&mut self) -> anyhow::Result<RawFrame> {
        let (w, h) = (self.size.width, self.size.height);
        let mut f = RawFrame::solid(w, h, [32, 36, 44]);
        // A box that moves one step every 10 captures, so most frames are static.
        let step = self.tick / 10;
        self.tick += 1;
        let bw = (w / 8).max(1);
        let bh = (h / 8).max(1);
        let x0 = (step * bw / 2) % (w - bw + 1);
        let y0 = h / 2 - bh / 2;
        for y in y0..y0 + bh {
            for x in x0..x0 + bw {
                let i = ((y * w + x) * 4) as usize;
                f.rgba[i..i + 3].copy_from_slice(&[220, 120, 40]);
            }
        }
        Ok(f)
    }
}

#[cfg(feature = "native")]
pub use native::NativeScreen;

#[cfg(feature = "native")]
mod native {
    use super::*;
    use anyhow::Context;

    /// Captures one monitor with xcap (macOS, Windows, X11/Wayland on Linux).
    pub struct NativeScreen {
        monitor: Monitor,
        size: Size,
    }

    /// `xcap::Monitor`, movable to the capture thread on every platform.
    struct Monitor(xcap::Monitor);

    // SAFETY: on Windows the monitor holds an HMONITOR, an identifier that is not
    // tied to the thread that obtained it (xcap creates its device contexts per
    // capture). Elsewhere `xcap::Monitor` is already `Send`.
    #[cfg(windows)]
    unsafe impl Send for Monitor {}

    impl std::ops::Deref for Monitor {
        type Target = xcap::Monitor;
        fn deref(&self) -> &xcap::Monitor {
            &self.0
        }
    }

    impl NativeScreen {
        /// `index` picks a monitor; `None` = primary.
        pub fn open(index: Option<usize>) -> anyhow::Result<Self> {
            let monitors = xcap::Monitor::all().context("listing monitors")?;
            let monitor = match index {
                Some(i) => monitors
                    .into_iter()
                    .nth(i)
                    .context("no monitor with that index")?,
                None => {
                    let mut primary = None;
                    let mut first = None;
                    for m in monitors {
                        if m.is_primary().unwrap_or(false) {
                            primary = Some(m);
                            break;
                        }
                        first.get_or_insert(m);
                    }
                    primary.or(first).context("no monitors found")?
                }
            };
            // Capture once to learn the real pixel size (HiDPI capture is in device pixels).
            let probe = monitor
                .capture_image()
                .context("capturing screen (screen-recording permission?)")?;
            let size = Size::new(probe.width(), probe.height());
            Ok(Self {
                monitor: Monitor(monitor),
                size,
            })
        }

        /// Logical-to-physical factor; input drivers on macOS work in logical points.
        pub fn scale_factor(&self) -> f32 {
            self.monitor.scale_factor().unwrap_or(1.0)
        }

        pub fn origin(&self) -> (i32, i32) {
            (self.monitor.x().unwrap_or(0), self.monitor.y().unwrap_or(0))
        }
    }

    impl ScreenSource for NativeScreen {
        fn size(&self) -> Size {
            self.size
        }

        fn capture(&mut self) -> anyhow::Result<RawFrame> {
            let img = self.monitor.capture_image()?;
            let (w, h) = (img.width(), img.height());
            Ok(RawFrame::new(w, h, img.into_raw()))
        }
    }
}

#[cfg(test)]
mod mic_tests {
    use super::*;
    use futures_util::FutureExt;

    #[test]
    fn full_pcm_queue_cannot_hide_a_rapid_replacement_or_replay_a_frame() {
        let (tx, mut rx) = microphone_channel(1);
        assert!(!rx.gate.available());
        tx.send(tx.epoch(), vec![1]);
        assert!(rx.recv().now_or_never().is_none());
        tx.opened();
        assert!(rx.initial_route());
        let old = tx.epoch();
        tx.send(old, vec![2]);
        tx.closed();
        tx.opened();
        assert!(matches!(
            rx.recv().now_or_never(),
            Some(Some(MicEvent::Route(true)))
        ));
        assert!(!rx.gate.accepts(old));
        assert!(rx.recv().now_or_never().is_none());
        tx.send(old, vec![3]);
        tx.send(tx.epoch(), vec![4]);
        let Some(Some(MicEvent::Frame(frame))) = rx.recv().now_or_never() else {
            panic!()
        };
        assert_eq!(frame.samples, [4]);
    }

    #[test]
    fn mute_revokes_both_directions_and_device_changes_preserve_it() {
        let (tx, mut rx) = microphone_channel(3);
        tx.opened();
        assert!(rx.initial_route());
        let first = tx.epoch();
        tx.send(first, vec![123]);
        rx.gate.mute(true);
        assert!(rx.recv().now_or_never().is_none());
        tx.closed();
        tx.opened();
        assert!(rx.initial_route());
        let muted = tx.epoch();
        assert_eq!(muted & 1, 1);
        tx.send(muted, vec![987]);
        let Some(Some(MicEvent::Frame(frame))) = rx.recv().now_or_never() else {
            panic!()
        };
        assert_eq!(frame.samples, [0]);
        tx.send(muted, vec![654]);
        rx.gate.mute(false);
        tx.send(first, vec![321]);
        tx.send(muted, vec![456]);
        assert!(rx.recv().now_or_never().is_none());
        assert_ne!(tx.epoch(), first);
    }

    #[test]
    fn last_sender_and_receiver_each_revoke_the_writer() {
        let (tx, mut rx) = microphone_channel(1);
        tx.opened();
        assert!(rx.initial_route());
        let first = tx.epoch();
        tx.send(first, vec![1]);
        drop(tx);
        assert!(!rx.gate.accepts(first));
        assert!(matches!(rx.recv().now_or_never(), Some(None)));

        let (tx, rx) = microphone_channel(1);
        tx.opened();
        let gate = rx.gate.clone();
        let first = tx.epoch();
        drop(rx);
        assert!(tx.is_closed());
        assert!(!gate.accepts(first));
    }
}
