use super::*;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering::SeqCst;

#[derive(Default)]
struct Counts {
    handles: AtomicUsize,
    plays: AtomicUsize,
    opened: AtomicUsize,
    closed: AtomicUsize,
}

struct Fake {
    route: Result<Route<u32>, Error>,
    play_error: Option<ErrorKind>,
    callback_error: Option<ErrorKind>,
    quit_in_build: Option<Arc<AtomicBool>>,
    counts: Arc<Counts>,
}

fn route(id: u32, rate: u32, channels: u16, format: SampleFormat) -> Result<Route<u32>, Error> {
    Route::new(
        id,
        SupportedStreamConfig::new(channels, rate, Default::default(), format),
    )
}

impl Default for Fake {
    fn default() -> Self {
        Self {
            route: route(1, 48000, 2, SampleFormat::F32),
            play_error: None,
            callback_error: None,
            quit_in_build: None,
            counts: Arc::default(),
        }
    }
}

struct Stream {
    counts: Arc<Counts>,
    play_error: Option<ErrorKind>,
    callback_error: Option<ErrorKind>,
    signal: Arc<Signal>,
}

impl StreamTrait for Stream {
    fn play(&self) -> Result<(), Error> {
        self.counts.plays.fetch_add(1, SeqCst);
        assert!(!self.signal.callback(), "no data before play succeeds");
        if let Some(kind) = self.callback_error {
            self.signal.failed(kind.into());
        }
        match self.play_error {
            Some(kind) => Err(kind.into()),
            None => Ok(()),
        }
    }
    fn pause(&self) -> Result<(), Error> {
        assert!(!self.signal.active());
        Ok(())
    }
    fn buffer_size(&self) -> Result<cpal::FrameCount, Error> {
        unreachable!()
    }
    fn now(&self) -> cpal::StreamInstant {
        unreachable!()
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        assert!(!self.signal.active());
        assert_eq!(self.counts.handles.fetch_sub(1, SeqCst), 1);
    }
}

impl Endpoint for Fake {
    type Device = u32;
    type Stream = Stream;
    const NAME: &'static str = "fake audio";
    const POLL_ROUTE: bool = true;

    fn route(&self) -> Result<Route<u32>, Error> {
        self.route.clone()
    }
    fn build<T: SizedSample + FromSample<f32>>(
        &self,
        route: &Route<u32>,
        signal: Arc<Signal>,
    ) -> Result<Stream, Error> {
        assert_eq!(T::FORMAT, route.format);
        assert_eq!(
            self.counts.handles.fetch_add(1, SeqCst),
            0,
            "overlapping streams"
        );
        if let Some(stop) = &self.quit_in_build {
            stop.store(true, SeqCst);
        }
        Ok(Stream {
            counts: self.counts.clone(),
            play_error: self.play_error,
            callback_error: self.callback_error,
            signal,
        })
    }
    fn opened(&self, _rate: u32) {
        self.counts.opened.fetch_add(1, SeqCst);
    }
    fn closed(&self) {
        self.counts.closed.fetch_add(1, SeqCst);
    }
}

fn monitor() -> Monitor<Fake> {
    let mut monitor = Monitor::new(Fake::default(), Arc::default());
    monitor.open().unwrap();
    monitor
}

#[cfg(feature = "mic")]
#[test]
fn mic_switch_keeps_the_channel_and_rejects_partial_late_and_post_quit_samples() {
    use crate::audio::{mic::input_callback, CHUNK_SAMPLES};

    let (tx, mut rx) = tokio::sync::mpsc::channel(1);
    let mut m = monitor();
    let live = m.live.as_ref().unwrap();
    let mut stereo = input_callback::<f32>(live.route.config, tx.clone(), live.signal.clone());
    stereo(&[0.25; 960]); // only 10 ms
    assert!(rx.try_recv().is_err());

    m.io.route = route(2, 16000, 1, SampleFormat::I16);
    assert_eq!(m.step(), Some(POLL));
    let live = m.live.as_ref().unwrap();
    let mut headset = input_callback::<i16>(live.route.config, tx, live.signal.clone());
    stereo(&[0.25; 1920]);
    headset(&[-8192; CHUNK_SAMPLES / 2]);
    assert!(rx.try_recv().is_err());
    headset(&[-8192; CHUNK_SAMPLES / 2]);
    headset(&[8192; CHUNK_SAMPLES]); // overflow must drop, never block
    assert_eq!(rx.try_recv().unwrap(), vec![-8192; CHUNK_SAMPLES]);
    assert!(rx.try_recv().is_err());
    drop(m);
    headset(&[8192; CHUNK_SAMPLES]);
    assert!(rx.try_recv().is_err());
}

#[cfg(feature = "mic")]
#[test]
fn closed_receiver_invalidates_capture_on_the_next_callback() {
    use crate::audio::mic::input_callback;

    let (tx, rx) = tokio::sync::mpsc::channel(1);
    let m = monitor();
    let live = m.live.as_ref().unwrap();
    let mut capture = input_callback::<f32>(live.route.config, tx, live.signal.clone());
    drop(rx);
    capture(&[0.5; 960]);
    assert!(!live.signal.active());
}

#[test]
fn follows_default_and_each_profile_field_without_duplicate_handles() {
    let mut m = monitor();
    let counts = m.io.counts.clone();
    for next in [
        route(2, 48000, 2, SampleFormat::F32),
        route(2, 16000, 2, SampleFormat::F32),
        route(2, 16000, 1, SampleFormat::F32),
        route(2, 16000, 1, SampleFormat::I16),
    ] {
        let old = m.live.as_ref().unwrap().signal.clone();
        assert!(old.callback());
        m.io.route = next;
        assert_eq!(m.step(), Some(POLL));
        assert!(!old.callback());
        old.failed(ErrorKind::BackendError.into());
        assert_eq!(m.step(), Some(POLL));
    }
    assert_eq!(counts.opened.load(SeqCst), 5);
    assert_eq!(counts.closed.load(SeqCst), 4);
    drop(m);
    assert_eq!(counts.handles.load(SeqCst), 0);
    assert_eq!(counts.closed.load(SeqCst), 5);
}

#[test]
fn unplug_bad_profile_failed_play_then_replug_on_same_device() {
    let mut m = monitor();
    let initial = m.io.route.clone();
    m.io.route = Err(ErrorKind::DeviceNotAvailable.into());
    assert_eq!(m.step(), Some(RETRY));
    assert_eq!(m.io.counts.handles.load(SeqCst), 0);
    m.io.route = route(1, 0, 2, SampleFormat::F32);
    assert_eq!(m.step(), Some(RETRY * 2));
    m.io.route = route(1, 48000, 0, SampleFormat::F32);
    assert_eq!(m.step(), Some(RETRY * 4));
    m.io.route = initial;
    m.io.play_error = Some(ErrorKind::DeviceBusy);
    assert_eq!(m.step(), Some(RETRY * 8));
    for _ in 0..10 {
        assert_eq!(m.step(), Some(MAX_RETRY));
    }
    assert_eq!(m.io.counts.handles.load(SeqCst), 0);
    assert_eq!(m.io.counts.opened.load(SeqCst), 1);
    m.io.play_error = None;
    assert_eq!(m.step(), Some(POLL));
    assert!(m.live.as_ref().unwrap().signal.callback());
    assert_eq!(m.step(), Some(POLL));
    assert_eq!(m.retry, RETRY);
    assert_eq!(m.io.counts.opened.load(SeqCst), 2);
}

#[test]
fn stream_failures_coalesce_and_a_live_stream_survives_an_overrun() {
    let mut m = monitor();
    for kind in [
        ErrorKind::DeviceChanged,
        ErrorKind::StreamInvalidated,
        ErrorKind::BackendError,
        ErrorKind::DeviceNotAvailable,
    ] {
        let signal = m.live.as_ref().unwrap().signal.clone();
        signal.failed(ErrorKind::Xrun.into());
        signal.failed(ErrorKind::RealtimeDenied.into());
        assert!(signal.callback());
        assert_eq!(m.step(), Some(POLL));
        signal.failed(kind.into());
        signal.failed(kind.into());
        assert!(!signal.callback());
        assert_eq!(m.step(), Some(RETRY));
        assert!(m.live.is_none());
        assert_eq!(m.step(), Some(POLL));
    }
    assert_eq!(m.io.counts.opened.load(SeqCst), 5);
}

#[test]
fn callback_error_during_play_does_not_publish_a_broken_stream() {
    let mut m = monitor();
    m.live
        .as_ref()
        .unwrap()
        .signal
        .failed(ErrorKind::StreamInvalidated.into());
    assert_eq!(m.step(), Some(RETRY));
    m.io.callback_error = Some(ErrorKind::BackendError);
    assert_eq!(m.step(), Some(RETRY * 2));
    assert_eq!(m.step(), Some(RETRY * 4));
    m.io.play_error = Some(ErrorKind::BackendError);
    m.io.callback_error = Some(ErrorKind::PermissionDenied);
    assert_eq!(m.step(), None);
    assert_eq!(m.io.counts.opened.load(SeqCst), 1);
    assert_eq!(m.io.counts.handles.load(SeqCst), 0);
}

#[test]
fn stalled_callbacks_recover_even_without_a_notification() {
    let mut m = monitor();
    assert!(m.live.as_ref().unwrap().signal.callback());
    assert_eq!(m.step(), Some(POLL));
    for _ in 1..STALL.as_millis() / POLL.as_millis() {
        assert_eq!(m.step(), Some(POLL));
    }
    assert_eq!(m.step(), Some(RETRY));
    assert_eq!(m.step(), Some(POLL));
    assert_eq!(m.io.counts.opened.load(SeqCst), 2);
}

#[test]
fn permission_denial_or_quit_cannot_restart_recording() {
    let mut m = monitor();
    let signal = &m.live.as_ref().unwrap().signal;
    signal.failed(ErrorKind::BackendError.into());
    signal.failed(ErrorKind::PermissionDenied.into());
    assert_eq!(m.step(), None);
    assert_eq!(m.step(), None);
    assert_eq!(m.io.counts.handles.load(SeqCst), 0);

    for during_build in [false, true] {
        let mut m = monitor();
        m.io.route = Err(ErrorKind::DeviceNotAvailable.into());
        assert_eq!(m.step(), Some(RETRY));
        m.io.route = route(2, 16000, 1, SampleFormat::I16);
        if during_build {
            m.io.quit_in_build = Some(m.quit.clone());
        } else {
            m.quit.store(true, SeqCst);
        }
        assert_eq!(m.step(), None);
        assert_eq!(m.io.counts.plays.load(SeqCst), 1);
        assert_eq!(m.io.counts.handles.load(SeqCst), 0);
        assert_eq!(m.step(), None);
    }
}

#[test]
fn guard_joins_on_drop_and_does_not_retry_failed_startup() {
    for play_error in [
        None,
        Some(ErrorKind::PermissionDenied),
        Some(ErrorKind::DeviceBusy),
    ] {
        let io = Fake {
            play_error,
            ..Default::default()
        };
        let counts = io.counts.clone();
        let guard = Guard::start(io);
        assert_eq!(guard.is_ok(), play_error.is_none());
        drop(guard);
        assert_eq!(counts.plays.load(SeqCst), 1);
        assert_eq!(counts.handles.load(SeqCst), 0);
    }
}
