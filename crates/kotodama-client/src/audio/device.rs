//! One owner thread per opted-in endpoint. CPAL callbacks only report failures
//! to that owner. In particular, a late callback cannot close the next stream.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use cpal::traits::StreamTrait;
use cpal::{
    Error, ErrorKind, FromSample, SampleFormat, SizedSample, StreamConfig, SupportedStreamConfig,
};

const POLL: Duration = Duration::from_millis(500);
const RETRY: Duration = Duration::from_millis(250);
const MAX_RETRY: Duration = Duration::from_secs(4);
const STALL: Duration = Duration::from_secs(2);
#[cfg(any(feature = "speaker", not(target_os = "macos")))]
pub(crate) const OPEN_TIMEOUT: Duration = Duration::from_secs(1);

// CPAL compares CoreAudio devices by AudioDeviceID. A Bluetooth device can
// keep the same ID while switching from stereo to a headset profile.
#[derive(Clone, PartialEq)]
pub(crate) struct Route<D = cpal::Device> {
    pub device: D,
    pub config: StreamConfig,
    format: SampleFormat,
}

impl<D> Route<D> {
    pub fn new(device: D, supported: SupportedStreamConfig) -> Result<Self, Error> {
        if supported.channels() == 0 || supported.sample_rate() == 0 {
            return Err(ErrorKind::UnsupportedConfig.into());
        }
        Ok(Self {
            device,
            config: supported.config(),
            format: supported.sample_format(),
        })
    }
}

// Keep native HAL input and CPAL streams under the same lifetime rules.
pub(crate) trait StreamControl {
    fn start(&self) -> Result<(), Error>;
    fn stop(&self) -> Result<(), Error>;
}

impl<S: StreamTrait> StreamControl for S {
    fn start(&self) -> Result<(), Error> {
        self.play()
    }
    fn stop(&self) -> Result<(), Error> {
        self.pause()
    }
}

pub(crate) trait Endpoint: Send + 'static {
    type Device: PartialEq;
    type Stream: StreamControl;
    const NAME: &'static str;
    #[cfg(target_os = "macos")]
    const DEFAULT_PROPERTY: Option<[u8; 4]> = None;
    // On Mac a default input stream stays pinned to the original device.
    // Avoid querying busy hardware on backends with exclusive access.
    const POLL_ROUTE: bool = cfg!(target_os = "macos");

    fn route(&self) -> Result<Route<Self::Device>, Error>;
    fn build<T: SizedSample + FromSample<f32>>(
        &self,
        route: &Route<Self::Device>,
        signal: Arc<Signal>,
    ) -> Result<Self::Stream, Error>
    where
        f32: FromSample<T>;

    fn wanted(&self) -> bool {
        true
    }
    fn opened(&self, _rate: u32) {}
    fn closed(&self) {}
}

pub(crate) struct Signal {
    owner: thread::Thread,
    quit: Arc<AtomicBool>,
    changed: Arc<AtomicBool>,
    enabled: AtomicBool,
    activity: AtomicBool,
    denied: AtomicBool,
    error: OnceLock<Error>,
}

#[cfg(all(feature = "mic", target_os = "macos"))]
pub(super) struct InputWatch {
    _rate: Option<notify::Listener>,
    _alive: Option<notify::Listener>,
}

impl Signal {
    // Specific CPAL outputs already monitor these two properties. The
    // input-only HAL unit needs its own listeners for headset mode changes.
    #[cfg(all(feature = "mic", target_os = "macos"))]
    pub(super) fn watch_input(&self, id: u32) -> InputWatch {
        InputWatch {
            _rate: notify::listen(id, *b"nsrt", &self.changed),
            _alive: notify::listen(id, *b"livn", &self.changed),
        }
    }

    #[cfg(all(feature = "mic", target_os = "macos"))]
    pub(super) fn stop_retries(&self) {
        self.quit.store(true, Ordering::Release);
    }

    #[cfg(all(test, feature = "mic"))]
    pub(super) fn test_active() -> Arc<Self> {
        let signal = Arc::new(Self::new(Arc::default(), Arc::default()));
        signal.enabled.store(true, Ordering::Release);
        signal
    }

    fn new(quit: Arc<AtomicBool>, changed: Arc<AtomicBool>) -> Self {
        Self {
            owner: thread::current(),
            quit,
            changed,
            enabled: AtomicBool::new(false),
            activity: AtomicBool::new(false),
            denied: AtomicBool::new(false),
            error: OnceLock::new(),
        }
    }

    pub fn active(&self) -> bool {
        self.enabled.load(Ordering::Acquire)
            && !self.quit.load(Ordering::Acquire)
            && !self.changed.load(Ordering::Acquire)
            && self.error.get().is_none()
    }

    pub fn callback(&self) -> bool {
        let active = self.active();
        if active {
            self.activity.store(true, Ordering::Relaxed);
        }
        active
    }

    pub fn failed(&self, error: Error) {
        // An isolated overrun or a denied priority boost leaves CPAL running.
        // DeviceChanged can mean an automatic output reroute: discard old
        // speech and renegotiate even if the new card has the same format.
        match error.kind() {
            ErrorKind::Xrun | ErrorKind::RealtimeDenied => return,
            // A permission change must win even in a burst of I/O errors.
            ErrorKind::PermissionDenied => self.denied.store(true, Ordering::Release),
            _ => {}
        }
        if self.error.set(error).is_ok() {
            self.owner.unpark();
        }
    }

    fn check(&self) -> Result<(), Error> {
        if self.denied.load(Ordering::Acquire) {
            Err(ErrorKind::PermissionDenied.into())
        } else if self.changed.load(Ordering::Acquire) {
            Err(ErrorKind::DeviceChanged.into())
        } else if let Some(error) = self.error.get() {
            Err(error.clone())
        } else {
            Ok(())
        }
    }

    // CPAL can report two different failures for the same build/start.
    // Permission denial from either path must stop subsequent attempts.
    fn checked<T>(&self, result: Result<T, Error>) -> Result<T, Error> {
        if matches!(&result, Err(e) if e.kind() == ErrorKind::PermissionDenied) {
            return result;
        }
        self.check().and(result)
    }

    // A pending render can report permission loss during stop or final
    // disposal. Keep the signal alive through both, including failed opens.
    fn drain(&self, stream: impl StreamControl) -> Result<(), Error> {
        let stopped = stream.stop();
        drop(stream);
        if self.denied.load(Ordering::Acquire)
            || matches!(stopped, Err(e) if e.kind() == ErrorKind::PermissionDenied)
        {
            return Err(ErrorKind::PermissionDenied.into());
        }
        Ok(())
    }
}

struct Live<E: Endpoint> {
    route: Route<E::Device>,
    stream: E::Stream,
    signal: Arc<Signal>,
    idle: Duration,
}

struct Monitor<E: Endpoint> {
    io: E,
    quit: Arc<AtomicBool>,
    changed: Arc<AtomicBool>,
    #[cfg(target_os = "macos")]
    _listener: Option<notify::Listener>,
    live: Option<Live<E>>,
    retry: Duration,
}

impl<E: Endpoint> Monitor<E> {
    fn new(io: E, quit: Arc<AtomicBool>) -> Self {
        let changed = Arc::new(AtomicBool::new(false));
        Self {
            io,
            quit,
            #[cfg(target_os = "macos")]
            _listener: E::DEFAULT_PROPERTY.and_then(|key| notify::listen(1, key, &changed)),
            changed,
            live: None,
            retry: RETRY,
        }
    }

    fn done(&self) -> bool {
        self.quit.load(Ordering::Acquire) || !self.io.wanted()
    }

    fn close(&mut self) -> Result<Option<Route<E::Device>>, Error> {
        let Some(live) = self.live.take() else {
            return Ok(None);
        };
        live.signal.enabled.store(false, Ordering::Release);
        // Revoke queued audio and notify the session before driver teardown,
        // which can block during Bluetooth profile negotiation.
        self.io.closed();
        live.signal.drain(live.stream)?;
        Ok(Some(live.route))
    }

    fn ensure_wanted(&self) -> Result<(), Error> {
        if self.done() {
            return Err(ErrorKind::DeviceNotAvailable.into());
        }
        Ok(())
    }

    fn open(&mut self) -> Result<(), Error> {
        // A default can change during negotiation. Give the new route one
        // immediate attempt, then back off if it keeps changing.
        match self.try_open() {
            Err(e) if e.kind() == ErrorKind::DeviceChanged => {
                let second = self.try_open();
                if second.is_err() {
                    // A notification from the failed attempt itself must not
                    // bypass the retry timer. A later event can still wake it.
                    self.changed.store(false, Ordering::Release);
                }
                second
            }
            result => result,
        }
    }

    fn validate(&self, route: &Route<E::Device>) -> Result<(), Error> {
        if E::POLL_ROUTE && self.io.route()? != *route {
            return Err(ErrorKind::DeviceChanged.into());
        }
        self.ensure_wanted()
    }

    fn try_open(&mut self) -> Result<(), Error> {
        debug_assert!(self.live.is_none());
        self.ensure_wanted()?;
        // Only clear the interrupt after disabling and dropping the old
        // stream. Any later change will disqualify this fresh probe.
        self.changed.store(false, Ordering::Release);
        let route = self.io.route()?;
        self.ensure_wanted()?;
        let signal = Arc::new(Signal::new(self.quit.clone(), self.changed.clone()));
        signal.check()?;
        let built = match route.format {
            SampleFormat::F32 => self.io.build::<f32>(&route, signal.clone()),
            SampleFormat::F64 => self.io.build::<f64>(&route, signal.clone()),
            SampleFormat::I16 => self.io.build::<i16>(&route, signal.clone()),
            SampleFormat::I24 => self.io.build::<cpal::I24>(&route, signal.clone()),
            SampleFormat::I32 => self.io.build::<i32>(&route, signal.clone()),
            SampleFormat::U8 => self.io.build::<u8>(&route, signal.clone()),
            SampleFormat::U16 => self.io.build::<u16>(&route, signal.clone()),
            _ => Err(ErrorKind::UnsupportedConfig.into()),
        };
        // A quit can race a slow device negotiation. Never start a pending
        // recording after its receiver or guard has gone away.
        let stream = match built {
            Ok(stream) => stream,
            Err(error) => return signal.checked(Err(error)),
        };
        // Callbacks are gated until the route is revalidated after play().
        let started = signal
            .checked(self.ensure_wanted())
            .and_then(|_| signal.checked(self.validate(&route)))
            .and_then(|_| signal.checked(stream.start()))
            .and_then(|_| signal.checked(self.validate(&route)));
        if let Err(error) = started {
            signal.drain(stream)?;
            return Err(error);
        }
        self.io.opened(route.config.sample_rate);
        signal.enabled.store(true, Ordering::Release);
        self.live = Some(Live {
            route,
            stream,
            signal,
            idle: Duration::ZERO,
        });
        Ok(())
    }

    fn check(&mut self) -> Result<(), Error> {
        if let Some(live) = &mut self.live {
            if let Err(error) = live.signal.check() {
                let old = self.close()?.expect("live stream");
                if E::POLL_ROUTE
                    && error.kind() != ErrorKind::PermissionDenied
                    && !self.done()
                    && (self.changed.load(Ordering::Acquire) || self.io.route()? != old)
                {
                    return self.open();
                }
                return Err(error);
            }
            if live.signal.activity.swap(false, Ordering::Relaxed) {
                live.idle = Duration::ZERO;
                self.retry = RETRY;
            } else {
                live.idle += POLL;
                if live.idle >= STALL {
                    return Err(ErrorKind::StreamInvalidated.into());
                }
            }
            if !E::POLL_ROUTE || live.signal.checked(self.io.route())? == live.route {
                return Ok(());
            }
            self.close()?;
        }
        self.open()
    }

    fn step(&mut self) -> Option<Duration> {
        if self.done() {
            return None;
        }
        match self.check() {
            Ok(()) => Some(POLL),
            Err(error) => {
                let error = self.close().err().unwrap_or(error);
                if self.done() {
                    return None;
                }
                if error.kind() == ErrorKind::PermissionDenied {
                    self.quit.store(true, Ordering::Release);
                    tracing::warn!("{} permission denied, stopping", E::NAME);
                    return None;
                }
                let delay = self.retry;
                if delay == RETRY && error.kind() != ErrorKind::DeviceChanged {
                    tracing::warn!("{} unavailable, retrying: {error}", E::NAME);
                }
                // A device can stay unplugged indefinitely. Bound the rate
                // even if play() repeatedly succeeds then immediately fails.
                self.retry = (delay * 2).min(MAX_RETRY);
                Some(delay)
            }
        }
    }

    fn run(mut self, ready: mpsc::Sender<Result<(), Error>>) {
        // Preserve synchronous startup failure. Never leave a retrying mic
        // behind when the caller got an error instead of a guard.
        let first = self.open();
        let started = first.is_ok();
        if ready.send(first).is_err() || !started {
            return;
        }
        let mut delay = POLL;
        loop {
            // Ignore spurious wakes and late errors from a retired stream.
            let until = Instant::now() + delay;
            let signal = self.live.as_ref().map(|s| &s.signal);
            while !self.done()
                && !self.changed.load(Ordering::Acquire)
                && signal.is_none_or(|s| s.error.get().is_none())
            {
                let Some(left) = until.checked_duration_since(Instant::now()) else {
                    break;
                };
                thread::park_timeout(left);
            }
            let Some(next) = self.step() else { return };
            delay = next;
        }
    }
}

impl<E: Endpoint> Drop for Monitor<E> {
    fn drop(&mut self) {
        let _ = self.close();
    }
}

pub(crate) struct Guard {
    quit: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
}

impl Guard {
    pub fn start<E: Endpoint>(io: E) -> anyhow::Result<Self> {
        let quit = Arc::new(AtomicBool::new(false));
        let stop = quit.clone();
        let (ready, rx) = mpsc::channel();
        let worker = thread::Builder::new()
            .name(E::NAME.into())
            .spawn(move || Monitor::new(io, stop).run(ready))?;
        let guard = Self {
            quit,
            worker: Some(worker),
        };
        rx.recv()??;
        Ok(guard)
    }
}

impl Drop for Guard {
    fn drop(&mut self) {
        self.quit.store(true, Ordering::Release);
        if let Some(worker) = self.worker.take() {
            worker.thread().unpark();
            let _ = worker.join();
        }
    }
}

// Pinned CoreAudio streams do not receive default-device notifications.
// Interrupt callbacks and the owner's retry timer on a change. Polling is
// still needed for missed notifications and silent format changes.
#[cfg(target_os = "macos")]
mod notify {
    use super::*;
    use std::ffi::c_void;
    use std::sync::atomic::AtomicUsize;
    use std::sync::Mutex;

    type Address = [u32; 3];
    type Handler = extern "C" fn(u32, u32, *const Address, *mut c_void) -> i32;

    #[link(name = "CoreAudio", kind = "framework")]
    unsafe extern "C" {
        fn AudioObjectAddPropertyListener(
            object: u32,
            address: *const Address,
            handler: Handler,
            token: *mut c_void,
        ) -> i32;
        fn AudioObjectRemovePropertyListener(
            object: u32,
            address: *const Address,
            handler: Handler,
            token: *mut c_void,
        ) -> i32;
    }

    // Pass an opaque token, never a borrowed Rust pointer. A notification
    // already in flight at removal can safely find no matching owner.
    static NEXT: AtomicUsize = AtomicUsize::new(1);
    static OWNERS: Mutex<Vec<(usize, thread::Thread, Arc<AtomicBool>)>> = Mutex::new(Vec::new());

    extern "C" fn interrupt(_: u32, _: u32, _: *const Address, token: *mut c_void) -> i32 {
        let owners = OWNERS.lock().unwrap_or_else(|p| p.into_inner());
        if let Some((_, owner, changed)) = owners.iter().find(|o| o.0 == token as usize) {
            changed.store(true, Ordering::Release);
            owner.unpark();
        }
        0
    }

    pub(super) struct Listener {
        object: u32,
        address: Address,
        token: usize,
    }

    fn forget(token: usize) {
        OWNERS
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .retain(|o| o.0 != token);
    }

    fn register(changed: &Arc<AtomicBool>) -> usize {
        let token = NEXT.fetch_add(1, Ordering::Relaxed);
        OWNERS.lock().unwrap_or_else(|p| p.into_inner()).push((
            token,
            thread::current(),
            changed.clone(),
        ));
        token
    }

    pub(super) fn listen(object: u32, key: [u8; 4], changed: &Arc<AtomicBool>) -> Option<Listener> {
        let token = register(changed);
        let address = [u32::from_be_bytes(key), u32::from_be_bytes(*b"glob"), 0];
        // SAFETY: address is the three UInt32 fields of AudioObjectPropertyAddress.
        // The callback never dereferences the token.
        let status =
            unsafe { AudioObjectAddPropertyListener(object, &address, interrupt, token as _) };
        if status != 0 {
            forget(token);
            return None;
        }
        Some(Listener {
            object,
            address,
            token,
        })
    }

    impl Drop for Listener {
        fn drop(&mut self) {
            forget(self.token);
            // SAFETY: exact registration tuple, removed on the registering thread.
            unsafe {
                AudioObjectRemovePropertyListener(
                    self.object,
                    &self.address,
                    interrupt,
                    self.token as _,
                )
            };
        }
    }

    #[test]
    fn already_dispatched_event_cannot_revoke_a_replacement() {
        let changed = Arc::new(AtomicBool::new(false));
        let token = register(&changed);
        interrupt(0, 0, std::ptr::null(), token as _);
        assert!(changed.swap(false, Ordering::AcqRel));
        forget(token);
        let replacement = register(&changed);
        interrupt(0, 0, std::ptr::null(), token as _);
        assert!(!changed.load(Ordering::Acquire));
        forget(replacement);
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod negotiation {
    use super::*;
    use std::sync::atomic::AtomicU32;

    #[test]
    fn permission_denial_wins_in_both_directions() {
        for (callback, operation) in [
            (ErrorKind::BackendError, ErrorKind::PermissionDenied),
            (ErrorKind::PermissionDenied, ErrorKind::BackendError),
        ] {
            let signal = Signal::new(Arc::default(), Arc::default());
            signal.failed(callback.into());
            assert_eq!(
                signal
                    .checked::<()>(Err(operation.into()))
                    .unwrap_err()
                    .kind(),
                ErrorKind::PermissionDenied
            );
        }
    }

    // Change the default while starting the very first stream. No samples
    // from this stream and no false "available" notification may escape.
    #[derive(Default)]
    struct Switching {
        device: Arc<AtomicU32>,
        opens: AtomicU32,
        closes: AtomicU32,
        flapping: bool,
        deny_on_stop: bool,
    }

    struct Stream(Arc<AtomicU32>, Arc<Signal>, bool, bool);

    impl StreamControl for Stream {
        fn start(&self) -> Result<(), Error> {
            if self.2 {
                self.0.fetch_add(1, Ordering::Relaxed);
                self.1.changed.store(true, Ordering::Release);
            } else {
                self.0.fetch_max(2, Ordering::Relaxed);
            }
            assert!(!self.1.callback());
            Ok(())
        }
        fn stop(&self) -> Result<(), Error> {
            assert!(!self.1.active());
            if self.3 {
                self.1.failed(ErrorKind::PermissionDenied.into());
            }
            Ok(())
        }
    }

    impl Endpoint for Switching {
        type Device = u32;
        type Stream = Stream;
        const NAME: &'static str = "switching";
        const POLL_ROUTE: bool = true;

        fn route(&self) -> Result<Route<u32>, Error> {
            Route::new(
                self.device.load(Ordering::Relaxed),
                SupportedStreamConfig::new(2, 48_000, Default::default(), SampleFormat::F32),
            )
        }
        fn build<T: SizedSample + FromSample<f32>>(
            &self,
            _: &Route<u32>,
            signal: Arc<Signal>,
        ) -> Result<Stream, Error> {
            Ok(Stream(
                self.device.clone(),
                signal,
                self.flapping,
                self.deny_on_stop,
            ))
        }
        fn opened(&self, _: u32) {
            self.opens.fetch_add(1, Ordering::Relaxed);
        }
        fn closed(&self) {
            self.closes.fetch_add(1, Ordering::Relaxed);
        }
    }

    #[test]
    fn permission_denied_during_stop_blocks_all_replacement_paths() {
        // A change during startup would normally get one immediate retry.
        let io = Switching {
            deny_on_stop: true,
            ..Default::default()
        };
        let mut m = Monitor::new(io, Arc::default());
        assert_eq!(m.open().unwrap_err().kind(), ErrorKind::PermissionDenied);
        assert_eq!(m.io.opens.load(Ordering::Relaxed), 0);

        // Active route loss by poll, notification or recoverable I/O error.
        for event in [
            None,
            Some(ErrorKind::DeviceChanged),
            Some(ErrorKind::BackendError),
        ] {
            let io = Switching {
                device: Arc::new(AtomicU32::new(2)),
                deny_on_stop: true,
                ..Default::default()
            };
            let mut m = Monitor::new(io, Arc::default());
            m.open().unwrap();
            m.io.device.store(3, Ordering::Relaxed);
            if let Some(kind) = event {
                m.live.as_ref().unwrap().signal.failed(kind.into());
            }
            assert_eq!(m.step(), None);
            assert_eq!(m.step(), None);
            assert!(m.live.is_none());
            assert_eq!(m.io.opens.load(Ordering::Relaxed), 1);
            assert_eq!(m.io.closes.load(Ordering::Relaxed), 1);
        }
    }

    #[test]
    fn repeated_default_changes_during_open_cannot_spin() {
        let io = Switching {
            flapping: true,
            ..Default::default()
        };
        let mut m = Monitor::new(io, Arc::default());
        assert_eq!(m.step(), Some(RETRY));
        assert_eq!(m.io.device.load(Ordering::Relaxed), 2);
        assert!(!m.changed.load(Ordering::Acquire));
        assert_eq!(m.step(), Some(RETRY * 2));
        assert_eq!(m.io.device.load(Ordering::Relaxed), 4);
        assert_eq!(m.io.opens.load(Ordering::Relaxed), 0);
        m.io.flapping = false;
        assert_eq!(m.step(), Some(POLL));
        assert_eq!(m.io.opens.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn validates_before_publish_and_immediately_opens_known_replacement_on_loss() {
        let io = Switching {
            device: Arc::new(AtomicU32::new(1)),
            ..Default::default()
        };
        let mut m = Monitor::new(io, Arc::default());
        m.open().unwrap();
        let current = m.live.as_ref().unwrap();
        assert_eq!(current.route.device, 2);
        assert_eq!(m.io.opens.load(Ordering::Relaxed), 1);
        m.io.device.store(3, Ordering::Relaxed);
        current.signal.failed(ErrorKind::DeviceNotAvailable.into());
        assert_eq!(m.step(), Some(POLL));
        assert_eq!(m.live.as_ref().unwrap().route.device, 3);
        assert_eq!(m.io.opens.load(Ordering::Relaxed), 2);
        assert_eq!(m.io.closes.load(Ordering::Relaxed), 1);

        // Even if the same device is already back by the next probe, the
        // interruption has to cut off old speech and advance the generation.
        let old = m.live.as_ref().unwrap().signal.clone();
        m.changed.store(true, Ordering::Release);
        assert!(!old.callback());
        assert_eq!(m.step(), Some(POLL));
        assert!(!old.callback());
        assert!(m.live.as_ref().unwrap().signal.callback());
        assert_eq!(m.io.opens.load(Ordering::Relaxed), 3);
    }
}
