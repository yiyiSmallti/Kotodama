//! Audio sources. Every source yields mono s16 chunks of `CHUNK_MS` at
//! `SAMPLE_RATE`, the format announced to the gateway.

use std::path::Path;
use std::time::Duration;

use tokio::sync::mpsc;

#[cfg(any(feature = "mic", feature = "speaker"))]
pub(crate) mod device;

pub const SAMPLE_RATE: u32 = 16_000;
pub const CHUNK_MS: u32 = 20;
pub const CHUNK_SAMPLES: usize = (SAMPLE_RATE * CHUNK_MS / 1000) as usize;

/// How loud a sound is to the eye, 0 to 1: quick to rise and slower to fall.
pub struct Meter {
    /// Level of the quiet between words, in dBFS.
    floor: f32,
    /// A room has noise of its own, which has to be learned.
    learns: bool,
    level: f32,
}

impl Meter {
    /// For a microphone.
    pub fn mic() -> Self {
        Self {
            floor: -60.0,
            learns: true,
            level: 0.0,
        }
    }

    /// For the model's voice, which has no noise.
    pub fn voice() -> Self {
        Self {
            floor: -52.0,
            learns: false,
            level: 0.0,
        }
    }

    /// Hears samples in [-1, 1] that last `secs` seconds.
    pub fn hear(&mut self, samples: &[f32], secs: f32) -> f32 {
        let power = samples.iter().map(|v| v * v).sum::<f32>() / samples.len().max(1) as f32;
        // Nothing at all: muted, or a gap.
        let to = if power < 1e-10 {
            0.0
        } else {
            let db = 10.0 * power.log10();
            if self.learns {
                let rate = match db - self.floor {
                    d if d < 0.0 => 15.0,
                    d if d < 10.0 => 1.0,
                    _ => 0.1,
                };
                self.floor += (db - self.floor) * (1.0 - (-rate * secs).exp());
            }
            ((db - self.floor - 6.0) / 30.0).clamp(0.0, 1.0)
        };
        let slow = if to > self.level { 0.015 } else { 0.12 };
        self.level = to + (self.level - to) * (-secs / slow).exp();
        if self.level < 1e-3 {
            self.level = 0.0;
        }
        self.level
    }
}

/// Linear-interpolation resampler + mono downmix, streaming.
pub struct Resampler {
    in_rate: u32,
    channels: usize,
    phase: u64,
    last: f32,
    out: [i16; CHUNK_SAMPLES],
    used: usize,
}

impl Resampler {
    pub fn new(in_rate: u32, channels: u16) -> Self {
        Self {
            in_rate,
            channels: channels.max(1) as usize,
            phase: SAMPLE_RATE as u64,
            last: 0.0,
            out: [0; CHUNK_SAMPLES],
            used: 0,
        }
    }

    /// Pushes interleaved f32 samples in [-1, 1]; returns complete 20 ms chunks.
    pub fn push(&mut self, interleaved: &[f32]) -> Vec<Vec<i16>> {
        let mut chunks = Vec::new();
        self.push_with(interleaved, |&s| s, |chunk| chunks.push(chunk.to_vec()));
        chunks
    }

    // The next output point is phase/SAMPLE_RATE input frames past last.
    // Integral phase keeps non-integer ratios consistent across callbacks.
    fn push_with<T>(
        &mut self,
        interleaved: &[T],
        sample: impl Fn(&T) -> f32,
        mut emit: impl FnMut(&[i16; CHUNK_SAMPLES]),
    ) {
        if self.in_rate == 0 {
            return;
        }
        for frame in interleaved.chunks(self.channels) {
            let next = frame.iter().map(&sample).sum::<f32>() / frame.len() as f32;
            while self.phase <= SAMPLE_RATE as u64 {
                let value = if self.phase == SAMPLE_RATE as u64 {
                    next
                } else {
                    self.last + (next - self.last) * (self.phase as f32 / SAMPLE_RATE as f32)
                };
                self.out[self.used] = (value.clamp(-1.0, 1.0) * i16::MAX as f32).round() as i16;
                self.used += 1;
                if self.used == CHUNK_SAMPLES {
                    self.used = 0;
                    emit(&self.out);
                }
                self.phase += self.in_rate as u64;
            }
            self.phase -= SAMPLE_RATE as u64;
            self.last = next;
        }
    }
}

/// Reads a PCM16 WAV file (any rate/channels), converted to 16 kHz mono.
pub fn read_wav(path: &Path) -> anyhow::Result<Vec<i16>> {
    let data = std::fs::read(path)?;
    anyhow::ensure!(
        data.len() > 12 && &data[0..4] == b"RIFF" && &data[8..12] == b"WAVE",
        "not a RIFF/WAVE file"
    );
    let mut i = 12;
    let (mut rate, mut channels, mut bits, mut pcm) = (0u32, 0u16, 0u16, None);
    while i + 8 <= data.len() {
        let id = &data[i..i + 4];
        let len = u32::from_le_bytes(data[i + 4..i + 8].try_into()?) as usize;
        let body = &data[i + 8..(i + 8 + len).min(data.len())];
        match id {
            b"fmt " => {
                anyhow::ensure!(body.len() >= 16, "short fmt chunk");
                let format = u16::from_le_bytes([body[0], body[1]]);
                anyhow::ensure!(format == 1 || format == 0xFFFE, "only PCM WAV is supported");
                channels = u16::from_le_bytes([body[2], body[3]]);
                rate = u32::from_le_bytes(body[4..8].try_into()?);
                bits = u16::from_le_bytes([body[14], body[15]]);
            }
            b"data" => pcm = Some(body),
            _ => {}
        }
        i += 8 + len + (len & 1);
    }
    anyhow::ensure!(bits == 16, "only 16-bit WAV is supported (got {bits})");
    let pcm = pcm.ok_or_else(|| anyhow::anyhow!("no data chunk"))?;
    let floats: Vec<f32> = pcm
        .as_chunks::<2>()
        .0
        .iter()
        .map(|c| i16::from_le_bytes(*c) as f32 / i16::MAX as f32)
        .collect();
    let mut r = Resampler::new(rate, channels);
    Ok(r.push(&floats).into_iter().flatten().collect())
}

/// Streams samples in real time as 20 ms chunks (for testing VAD/barge-in with a file).
pub fn spawn_file_source(samples: Vec<i16>, tx: mpsc::Sender<Vec<i16>>) {
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_millis(CHUNK_MS as u64));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Burst);
        for chunk in samples.chunks(CHUNK_SAMPLES) {
            tick.tick().await;
            let mut c = chunk.to_vec();
            c.resize(CHUNK_SAMPLES, 0);
            if tx.send(c).await.is_err() {
                return;
            }
        }
    });
}

#[cfg(feature = "mic")]
pub use mic::MicSource;

#[cfg(feature = "mic")]
mod mic {
    use super::device::{Endpoint, Guard, Route, Signal};
    use super::*;
    use crate::capture::MicSender;
    #[cfg(not(target_os = "macos"))]
    use cpal::traits::{DeviceTrait, HostTrait};
    use cpal::{Error, ErrorKind, FromSample, SizedSample, StreamConfig};
    use std::sync::mpsc as pipe;
    use std::sync::Arc;

    /// Captures only for the lifetime of this explicit opt-in.
    pub struct MicSource {
        _guard: Guard,
    }

    impl MicSource {
        /// Compatibility API for callers without a live session or mute control.
        pub fn start(tx: mpsc::Sender<Vec<i16>>) -> anyhow::Result<Self> {
            Ok(Self {
                _guard: Guard::start(Input::Legacy(tx))?,
            })
        }

        /// A single revocable sender follows the user's default microphone.
        pub fn start_live(tx: MicSender) -> anyhow::Result<Self> {
            Ok(Self {
                _guard: Guard::start(Input::Live(tx))?,
            })
        }
    }

    #[derive(Clone)]
    enum Input {
        Legacy(mpsc::Sender<Vec<i16>>),
        Live(MicSender),
    }

    impl Input {
        fn epoch(&self) -> u64 {
            match self {
                Self::Legacy(_) => 0,
                Self::Live(tx) => tx.epoch(),
            }
        }

        fn deliver(&self, epoch: u64, chunk: &[i16; CHUNK_SAMPLES]) {
            match self {
                Self::Live(tx) => tx.send(epoch, chunk.to_vec()),
                Self::Legacy(tx) => {
                    let _ = tx.try_send(chunk.to_vec());
                }
            }
        }
    }

    impl Endpoint for Input {
        #[cfg(target_os = "macos")]
        type Device = hal::Device;
        #[cfg(target_os = "macos")]
        type Stream = hal::Stream;
        #[cfg(not(target_os = "macos"))]
        type Device = cpal::Device;
        #[cfg(not(target_os = "macos"))]
        type Stream = cpal::Stream;
        const NAME: &'static str = "microphone";
        #[cfg(target_os = "macos")]
        const DEFAULT_PROPERTY: Option<[u8; 4]> = Some(*b"dIn ");

        fn wanted(&self) -> bool {
            match self {
                Self::Legacy(tx) => !tx.is_closed(),
                Self::Live(tx) => !tx.is_closed(),
            }
        }

        fn opened(&self, _: u32) {
            if let Self::Live(tx) = self {
                tx.opened();
            }
        }

        fn closed(&self) {
            if let Self::Live(tx) = self {
                tx.closed();
            }
        }

        fn route(&self) -> Result<Route<Self::Device>, Error> {
            #[cfg(target_os = "macos")]
            {
                hal::route()
            }
            #[cfg(not(target_os = "macos"))]
            {
                let device = cpal::default_host()
                    .default_input_device()
                    .ok_or(ErrorKind::DeviceNotAvailable)?;
                let config = device.default_input_config()?;
                Route::new(device, config)
            }
        }

        fn build<T: SizedSample + FromSample<f32>>(
            &self,
            route: &Route<Self::Device>,
            signal: Arc<Signal>,
        ) -> Result<Self::Stream, Error>
        where
            f32: FromSample<T>,
        {
            let delivery = Delivery::new(self.clone(), signal.clone())?;
            let capture = Capture::new(
                route.config,
                self.clone(),
                signal.clone(),
                Dispatch::Queued(delivery),
            );
            #[cfg(target_os = "macos")]
            {
                hal::Stream::open(route, capture)
            }
            #[cfg(not(target_os = "macos"))]
            {
                let mut capture = capture;
                route.device.build_input_stream(
                    route.config,
                    move |data: &[T], _: &_| capture.receive(data),
                    move |e| signal.failed(e),
                    Some(device::OPEN_TIMEOUT),
                )
            }
        }
    }

    type Packet = (u64, [i16; CHUNK_SAMPLES]);

    // The real-time side only writes fixed-size packets to a preallocated
    // queue. Allocate the session's Vec and wake Tokio on a separate thread.
    struct Delivery {
        tx: Option<pipe::SyncSender<Packet>>,
        worker: Option<std::thread::JoinHandle<()>>,
    }

    impl Delivery {
        fn new(input: Input, signal: Arc<Signal>) -> Result<Self, Error> {
            let (tx, rx) = pipe::sync_channel::<Packet>(4);
            let worker = std::thread::Builder::new()
                .name("microphone delivery".into())
                .spawn(move || {
                    while let Ok((epoch, chunk)) = rx.recv() {
                        if signal.active() && input.epoch() == epoch && input.wanted() {
                            input.deliver(epoch, &chunk);
                        }
                    }
                })
                .map_err(|_| ErrorKind::ResourceExhausted)?;
            Ok(Self {
                tx: Some(tx),
                worker: Some(worker),
            })
        }

        fn send(&self, epoch: u64, chunk: &[i16; CHUNK_SAMPLES]) {
            if let Some(tx) = &self.tx {
                let _ = tx.try_send((epoch, *chunk));
            }
        }
    }

    impl Drop for Delivery {
        fn drop(&mut self) {
            self.tx.take();
            if let Some(worker) = self.worker.take() {
                let _ = worker.join();
            }
        }
    }

    enum Dispatch {
        Queued(Delivery),
        #[cfg(test)]
        Inline,
    }

    struct Capture {
        input: Input,
        signal: Arc<Signal>,
        epoch: u64,
        rs: Resampler,
        dispatch: Dispatch,
    }

    impl Capture {
        fn new(
            config: StreamConfig,
            input: Input,
            signal: Arc<Signal>,
            dispatch: Dispatch,
        ) -> Self {
            Self {
                epoch: input.epoch(),
                input,
                signal,
                rs: Resampler::new(config.sample_rate, config.channels),
                dispatch,
            }
        }

        // Take the epoch before even asking HAL to render. A mute, unmute
        // or route change during render must invalidate the entire buffer.
        fn begin(&mut self) -> Option<u64> {
            let epoch = self.input.epoch();
            if !self.signal.callback() {
                return None;
            }
            if !self.input.wanted() {
                self.signal.failed(ErrorKind::DeviceNotAvailable.into());
                return None;
            }
            if self.epoch != epoch {
                // Also discard the interpolation sample and fractional phase.
                self.rs = Resampler::new(self.rs.in_rate, self.rs.channels as u16);
                self.epoch = epoch;
            }
            Some(epoch)
        }

        #[cfg(any(test, not(target_os = "macos")))]
        fn receive<T: SizedSample>(&mut self, data: &[T])
        where
            f32: FromSample<T>,
        {
            if let Some(epoch) = self.begin() {
                self.submit(epoch, data);
            }
        }

        fn submit<T: SizedSample>(&mut self, epoch: u64, data: &[T])
        where
            f32: FromSample<T>,
        {
            if !self.signal.active() || self.input.epoch() != epoch {
                return;
            }
            self.rs.push_with(
                data,
                |&s| {
                    if epoch & 1 == 0 {
                        s.to_sample::<f32>()
                    } else {
                        0.0
                    }
                },
                |chunk| {
                    if !self.signal.active() {
                        return;
                    }
                    match &self.dispatch {
                        Dispatch::Queued(delivery) => delivery.send(epoch, chunk),
                        #[cfg(test)]
                        Dispatch::Inline => self.input.deliver(epoch, chunk),
                    }
                },
            );
        }
    }

    #[cfg(test)]
    pub(super) fn input_callback<T: SizedSample>(
        config: StreamConfig,
        tx: mpsc::Sender<Vec<i16>>,
        signal: Arc<Signal>,
    ) -> impl FnMut(&[T]) + 'static
    where
        f32: FromSample<T>,
    {
        let mut capture = Capture::new(config, Input::Legacy(tx), signal, Dispatch::Inline);
        move |data| capture.receive(data)
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use crate::capture::{microphone_channel, MicEvent, MicReceiver};
        use std::future::Future;
        use std::task::{Context, Poll, Waker};

        // Poll once so a missing event fails immediately, without timers.
        fn next(rx: &mut MicReceiver) -> Option<MicEvent> {
            let mut cx = Context::from_waker(Waker::noop());
            match std::pin::pin!(rx.recv()).poll(&mut cx) {
                Poll::Ready(event) => event,
                Poll::Pending => None,
            }
        }

        pub(super) fn setup() -> (Capture, MicReceiver) {
            let (tx, mut rx) = microphone_channel(8);
            let config = StreamConfig {
                sample_rate: SAMPLE_RATE,
                channels: 1,
                buffer_size: Default::default(),
            };
            let capture = Capture::new(
                config,
                Input::Live(tx),
                Signal::test_active(),
                Dispatch::Inline,
            );
            capture.input.opened(SAMPLE_RATE);
            assert!(matches!(next(&mut rx), Some(MicEvent::Route(true))));
            (capture, rx)
        }

        pub(super) fn check_frame(rx: &mut MicReceiver, value: i16) {
            let Some(MicEvent::Frame(frame)) = next(rx) else {
                panic!("missing live frame")
            };
            assert_eq!(frame.epoch, rx.gate.epoch());
            assert_eq!(frame.samples, vec![value; CHUNK_SAMPLES]);
        }

        #[test]
        fn mute_edges_discard_ten_ms_and_revoke_in_flight_render() {
            let (mut capture, mut rx) = setup();
            let half = [0.25f32; CHUNK_SAMPLES / 2];
            capture.receive(&half);
            rx.gate.mute(true);
            capture.receive(&half);
            assert!(next(&mut rx).is_none());
            capture.receive(&half);
            check_frame(&mut rx, 0);
            capture.receive(&half);
            rx.gate.mute(false);
            capture.receive(&half);
            assert!(next(&mut rx).is_none());
            capture.receive(&half);
            check_frame(&mut rx, 8192);

            // No callback at all during a short mute. Even though the final
            // state is unmuted, the old epoch and its partial PCM are stale.
            capture.receive(&half);
            let before = capture.begin().unwrap();
            rx.gate.mute(true);
            rx.gate.mute(false);
            capture.submit(before, &[1.0f32; CHUNK_SAMPLES]);
            capture.receive(&[-0.25f32; CHUNK_SAMPLES / 2]);
            assert!(next(&mut rx).is_none());
            capture.receive(&[-0.25f32; CHUNK_SAMPLES / 2]);
            check_frame(&mut rx, -8192);
        }

        #[test]
        fn loss_revokes_queued_frames_and_recovery_does_not_unmute() {
            let (mut capture, mut rx) = setup();
            let wave = [0.25f32; CHUNK_SAMPLES];
            capture.receive(&wave);
            let before = rx.gate.epoch();
            capture.input.closed();
            assert!(!rx.gate.accepts(before));
            assert!(matches!(next(&mut rx), Some(MicEvent::Route(false))));
            assert!(next(&mut rx).is_none());
            rx.gate.mute(true);
            capture.input.opened(SAMPLE_RATE);
            assert!(matches!(next(&mut rx), Some(MicEvent::Route(true))));
            assert_eq!(rx.gate.epoch() & 1, 1);
            capture.receive(&wave);
            check_frame(&mut rx, 0);
        }
    }

    // CPAL 0.18 may build a process tap when its second input-capability
    // probe fails. Use an input-only HAL unit pinned to a physical device.
    // No writes to the device's format, clock or the system default.
    #[cfg(target_os = "macos")]
    mod hal {
        use super::*;
        use crate::audio::device::StreamControl;
        use cpal::{SampleFormat, SupportedStreamConfig};
        use std::cell::Cell;
        use std::ffi::c_void;
        use std::mem::{size_of, size_of_val};
        use std::panic::{catch_unwind, AssertUnwindSafe};
        use std::ptr;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Mutex;

        const GLOBAL: u32 = 0;
        const INPUT: u32 = 1;
        const OUTPUT: u32 = 2;
        const INPUT_BUS: u32 = 1;
        const ENABLE_IO: u32 = 2003;
        const CURRENT_DEVICE: u32 = 2000;
        const INPUT_CALLBACK: u32 = 2005;
        const HAS_IO: u32 = 2006;
        const STREAM_FORMAT: u32 = 8;
        const MAX_FRAMES: u32 = 14;
        const PCM: u32 = u32::from_be_bytes(*b"lpcm");
        const FLOAT: u32 = 1;
        const SIGNED: u32 = 4;
        const PACKED: u32 = 8;

        // CoreAudio AudioStreamBasicDescription and a one-buffer
        // AudioBufferList. The client side of the AUHAL is interleaved f32.
        #[repr(C)]
        #[derive(Default, Clone, Copy, PartialEq)]
        struct Format {
            rate: f64,
            kind: u32,
            flags: u32,
            packet_bytes: u32,
            packet_frames: u32,
            frame_bytes: u32,
            channels: u32,
            bits: u32,
            reserved: u32,
        }

        #[repr(C)]
        struct Buffer {
            channels: u32,
            bytes: u32,
            data: *mut c_void,
        }

        #[repr(C)]
        struct BufferList {
            count: u32,
            buffer: Buffer,
        }

        type Unit = *mut c_void;
        #[repr(C)]
        struct Callback {
            function: unsafe extern "C" fn(
                *mut c_void,
                *mut u32,
                *const c_void,
                u32,
                u32,
                *mut BufferList,
            ) -> i32,
            context: *mut c_void,
        }

        #[link(name = "CoreAudio", kind = "framework")]
        unsafe extern "C" {
            fn AudioObjectGetPropertyDataSize(
                device: u32,
                address: *const [u32; 3],
                qualifier_size: u32,
                qualifier: *const c_void,
                size: *mut u32,
            ) -> i32;

            fn AudioObjectGetPropertyData(
                device: u32,
                address: *const [u32; 3],
                qualifier_size: u32,
                qualifier: *const c_void,
                size: *mut u32,
                data: *mut c_void,
            ) -> i32;
        }

        #[link(name = "AudioToolbox", kind = "framework")]
        unsafe extern "C" {
            fn AudioComponentFindNext(previous: Unit, description: *const [u32; 5]) -> Unit;
            fn AudioComponentInstanceNew(component: Unit, out: *mut Unit) -> i32;
            fn AudioComponentInstanceDispose(unit: Unit) -> i32;
            fn AudioUnitSetProperty(
                unit: Unit,
                property: u32,
                scope: u32,
                element: u32,
                data: *const c_void,
                size: u32,
            ) -> i32;
            fn AudioUnitGetProperty(
                unit: Unit,
                property: u32,
                scope: u32,
                element: u32,
                data: *mut c_void,
                size: *mut u32,
            ) -> i32;
            fn AudioUnitInitialize(unit: Unit) -> i32;
            fn AudioUnitUninitialize(unit: Unit) -> i32;
            fn AudioOutputUnitStart(unit: Unit) -> i32;
            fn AudioOutputUnitStop(unit: Unit) -> i32;
            fn AudioUnitRender(
                unit: Unit,
                flags: *mut u32,
                timestamp: *const c_void,
                bus: u32,
                frames: u32,
                buffers: *mut BufferList,
            ) -> i32;
        }

        fn check(status: i32) -> Result<(), Error> {
            if status == 0 {
                return Ok(());
            }
            let kind = match &status.to_be_bytes() {
                b"!hog" | b"perm" => ErrorKind::PermissionDenied,
                b"!obj" | b"!dev" | b"!str" | b"stop" => ErrorKind::DeviceNotAvailable,
                b"!dat" => ErrorKind::UnsupportedConfig,
                _ if matches!(status, -10847 | -54) => ErrorKind::PermissionDenied,
                _ => ErrorKind::BackendError,
            };
            Err(Error::with_message(
                kind,
                format!("CoreAudio input OSStatus {status}"),
            ))
        }

        // Only u32 and Format are read, both plain C data. Never accept a
        // short property read as an initialized device or format.
        trait Property: Default + Copy {}
        impl Property for u32 {}
        impl Property for Format {}

        fn read<T: Property>(get: impl FnOnce(*mut c_void, *mut u32) -> i32) -> Result<T, Error> {
            let mut value = T::default();
            let mut size = size_of::<T>() as u32;
            check(get(ptr::from_mut(&mut value).cast(), &mut size))?;
            if size as usize != size_of::<T>() {
                return Err(ErrorKind::StreamInvalidated.into());
            }
            Ok(value)
        }

        fn property<T: Property>(device: u32, key: &[u8; 4], scope: &[u8; 4]) -> Result<T, Error> {
            let address = [u32::from_be_bytes(*key), u32::from_be_bytes(*scope), 0];
            // SAFETY: AudioObjectPropertyAddress is three consecutive UInt32s.
            read(|data, size| unsafe {
                AudioObjectGetPropertyData(device, &address, 0, ptr::null(), size, data)
            })
        }

        fn physical(transport: u32) -> bool {
            matches!(
                &transport.to_be_bytes(),
                b"bltn"
                    | b"usb "
                    | b"blue"
                    | b"blea"
                    | b"pci "
                    | b"1394"
                    | b"thun"
                    | b"ccwd"
                    | b"ccwl"
                    | b"ccap"
                    | b"eavb"
                    | b"hdmi"
                    | b"dprt"
            )
        }

        // Keep the entire layout in the route, not just its total channels.
        // Two mono streams can replace one stereo stream on the same device.
        #[derive(PartialEq)]
        pub(super) struct Device {
            id: u32,
            streams: Vec<(u32, Format)>,
        }

        fn validate_format(f: Format) -> Result<(), Error> {
            if f.kind != PCM
                || !(8000.0..=384000.0).contains(&f.rate)
                || f.rate.fract() != 0.0
                || !(1..=64).contains(&f.channels)
                || f.packet_frames != 1
            {
                return Err(ErrorKind::UnsupportedConfig.into());
            }
            match (f.flags & (FLOAT | SIGNED), f.bits) {
                (FLOAT, 32) | (SIGNED, 16) => Ok(()),
                _ => Err(ErrorKind::UnsupportedConfig.into()),
            }
        }

        fn profile(
            id: u32,
            ids: &[u32],
            mut describe: impl FnMut(u32) -> Result<(u32, Format), Error>,
        ) -> Result<Route<Device>, Error> {
            if ids.is_empty() || ids.len() > 64 {
                return Err(ErrorKind::DeviceNotAvailable.into());
            }
            let mut streams = Vec::with_capacity(ids.len());
            let mut channels = 0;
            let mut rate = 0;
            for (i, &stream) in ids.iter().enumerate() {
                if stream == 0 || ids[..i].contains(&stream) {
                    return Err(ErrorKind::StreamInvalidated.into());
                }
                let (direction, format) = describe(stream)?;
                if direction != 1 {
                    return Err(ErrorKind::DeviceNotAvailable.into());
                }
                validate_format(format)?;
                channels += format.channels;
                if channels > 64 || (rate != 0 && rate != format.rate as u32) {
                    return Err(ErrorKind::UnsupportedConfig.into());
                }
                rate = format.rate as u32;
                streams.push((stream, format));
            }
            // HAL converts supported hardware streams to one interleaved
            // Float32 buffer at their common rate. Never change the clock.
            Route::new(
                Device { id, streams },
                SupportedStreamConfig::new(
                    channels as u16,
                    rate,
                    Default::default(),
                    SampleFormat::F32,
                ),
            )
        }

        fn require_input(has_io: u32) -> Result<(), Error> {
            match has_io {
                1 => Ok(()),
                _ => Err(ErrorKind::DeviceNotAvailable.into()),
            }
        }

        pub(super) fn route() -> Result<Route<Device>, Error> {
            let id: u32 = property(1, b"dIn ", b"glob")?;
            if id == 0
                || property::<u32>(id, b"livn", b"glob")? == 0
                || property::<u32>(id, b"clas", b"glob")? != u32::from_be_bytes(*b"adev")
                || !physical(property(id, b"tran", b"glob")?)
            {
                return Err(ErrorKind::DeviceNotAvailable.into());
            }
            let address = [
                u32::from_be_bytes(*b"stm#"),
                u32::from_be_bytes(*b"inpt"),
                0,
            ];
            let mut bytes = 0;
            // SAFETY: kAudioDevicePropertyStreams reports an array of UInt32 IDs.
            check(unsafe {
                AudioObjectGetPropertyDataSize(id, &address, 0, ptr::null(), &mut bytes)
            })?;
            let mut ids = [0u32; 64];
            if bytes == 0 || bytes as usize > size_of_val(&ids) || !bytes.is_multiple_of(4) {
                return Err(ErrorKind::DeviceNotAvailable.into());
            }
            let mut actual = bytes;
            // SAFETY: the checked byte count fits the fixed array. A layout
            // change between the two reads requires an entirely new probe.
            check(unsafe {
                AudioObjectGetPropertyData(
                    id,
                    &address,
                    0,
                    ptr::null(),
                    &mut actual,
                    ids.as_mut_ptr().cast(),
                )
            })?;
            if actual != bytes {
                return Err(ErrorKind::StreamInvalidated.into());
            }
            profile(id, &ids[..bytes as usize / 4], |stream| {
                Ok((
                    property(stream, b"sdir", b"glob")?,
                    property(stream, b"sfmt", b"glob")?,
                ))
            })
        }

        struct Render {
            capture: Capture,
            samples: Vec<f32>,
        }

        struct Context {
            unit: Unit,
            render: Render,
        }

        // SAFETY: HAL permits rendering from its callback thread. Context is
        // only accessed under the slot mutex and is removed before disposing
        // the unit. The owner alone starts, stops and disposes the unit.
        unsafe impl Send for Context {}

        type Slot = Arc<Mutex<Option<Context>>>;
        static NEXT: AtomicUsize = AtomicUsize::new(1);
        static CALLBACKS: Mutex<Vec<(usize, Slot)>> = Mutex::new(Vec::new());

        fn register(context: Context) -> usize {
            let token = NEXT.fetch_add(1, Ordering::Relaxed);
            let slot = Arc::new(Mutex::new(Some(context)));
            CALLBACKS
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push((token, slot));
            token
        }

        fn lookup(token: usize) -> Option<Slot> {
            let registry = CALLBACKS.try_lock().ok()?;
            registry
                .iter()
                .find(|(id, _)| *id == token)
                .map(|(_, slot)| slot.clone())
        }

        fn retire(token: usize) -> Option<Context> {
            let slot = {
                let mut registry = CALLBACKS.lock().unwrap_or_else(|e| e.into_inner());
                let index = registry.iter().position(|(id, _)| *id == token)?;
                registry.swap_remove(index).1
            };
            // Only the owner waits. A callback that acquired its Arc but
            // hasn't entered yet will find None, even after disposal.
            let mut entry = slot.lock().unwrap_or_else(|e| e.into_inner());
            entry.take()
        }

        impl Render {
            fn run(
                &mut self,
                frames: u32,
                pull: impl FnOnce(&mut BufferList) -> Result<bool, Error>,
            ) -> Result<(), Error> {
                let Some(epoch) = self.capture.begin() else {
                    return Ok(());
                };
                let channels = self.capture.rs.channels;
                let samples = self
                    .samples
                    .get_mut(..frames as usize * channels)
                    .ok_or(ErrorKind::StreamInvalidated)?;
                samples.fill(0.0);
                if epoch & 1 == 0 && frames != 0 {
                    let bytes = size_of_val(samples) as u32;
                    let data = samples.as_mut_ptr().cast();
                    let mut list = BufferList {
                        count: 1,
                        buffer: Buffer {
                            channels: channels as u32,
                            bytes,
                            data,
                        },
                    };
                    let silent = pull(&mut list)?;
                    if list.count != 1
                        || list.buffer.channels != channels as u32
                        || list.buffer.bytes != bytes
                        || list.buffer.data != data
                    {
                        return Err(ErrorKind::StreamInvalidated.into());
                    }
                    if silent {
                        samples.fill(0.0);
                    }
                }
                self.capture.submit(epoch, samples);
                Ok(())
            }
        }

        unsafe extern "C" fn input(
            context: *mut c_void,
            flags: *mut u32,
            time: *const c_void,
            _: u32,
            frames: u32,
            _: *mut BufferList,
        ) -> i32 {
            // The refcon is an opaque number. A queued callback cannot
            // dereference memory released by a retired or replaced stream.
            let Some(slot) = lookup(context as usize) else {
                return 0;
            };
            let Ok(mut entry) = slot.try_lock() else {
                return 0;
            };
            if let Some(Context { unit, render }) = entry.as_mut() {
                let result = catch_unwind(AssertUnwindSafe(|| {
                    render.run(frames, |list| {
                        if time.is_null() {
                            return Err(ErrorKind::StreamInvalidated.into());
                        }
                        // SAFETY: the callback supplies flags and timestamp for this unit.
                        // The only buffer holds exactly frames * channels native floats.
                        check(unsafe {
                            AudioUnitRender(*unit, flags, time, INPUT_BUS, frames, list)
                        })?;
                        // kAudioUnitRenderAction_OutputIsSilence, from this callback.
                        Ok(!flags.is_null() && unsafe { *flags } & (1 << 4) != 0)
                    })
                }))
                .unwrap_or_else(|_| Err(ErrorKind::BackendError.into()));
                if let Err(e) = result {
                    render.capture.signal.failed(e);
                }
            }
            0
        }

        pub(super) struct Stream {
            unit: Unit,
            token: Option<usize>,
            running: Cell<bool>,
            _watch: device::InputWatch,
        }

        impl Stream {
            fn set<T>(&self, key: u32, scope: u32, bus: u32, data: &T) -> Result<(), Error> {
                // SAFETY: AU properties are copied synchronously from typed values.
                check(unsafe {
                    AudioUnitSetProperty(
                        self.unit,
                        key,
                        scope,
                        bus,
                        ptr::from_ref(data).cast(),
                        size_of::<T>() as u32,
                    )
                })
            }

            fn get<T: Property>(&self, key: u32, scope: u32, bus: u32) -> Result<T, Error> {
                // SAFETY: read provides correctly sized storage for UInt32 or ASBD.
                read(|data, size| unsafe {
                    AudioUnitGetProperty(self.unit, key, scope, bus, data, size)
                })
            }

            pub(super) fn open(route: &Route<Device>, capture: Capture) -> Result<Self, Error> {
                let description = [
                    u32::from_be_bytes(*b"auou"),
                    u32::from_be_bytes(*b"ahal"),
                    u32::from_be_bytes(*b"appl"),
                    0,
                    0,
                ];
                // SAFETY: AudioComponentDescription consists of five UInt32s.
                let component = unsafe { AudioComponentFindNext(ptr::null_mut(), &description) };
                if component.is_null() {
                    return Err(ErrorKind::HostUnavailable.into());
                }
                let mut unit = ptr::null_mut();
                // SAFETY: component is nonnull, and Stream owns the resulting unit.
                check(unsafe { AudioComponentInstanceNew(component, &mut unit) })?;
                if unit.is_null() {
                    return Err(ErrorKind::HostUnavailable.into());
                }
                let mut stream = Self {
                    unit,
                    token: None,
                    running: Cell::new(false),
                    _watch: capture.signal.watch_input(route.device.id),
                };
                stream.set(ENABLE_IO, INPUT, INPUT_BUS, &1u32)?;
                stream.set(ENABLE_IO, OUTPUT, 0, &0u32)?;
                stream.set(CURRENT_DEVICE, GLOBAL, 0, &route.device.id)?;
                require_input(stream.get(HAS_IO, INPUT, INPUT_BUS)?)?;
                let channels = route.config.channels as u32;
                let format = Format {
                    rate: route.config.sample_rate as f64,
                    kind: PCM,
                    flags: FLOAT | PACKED,
                    packet_bytes: channels * 4,
                    packet_frames: 1,
                    frame_bytes: channels * 4,
                    channels,
                    bits: 32,
                    reserved: 0,
                };
                stream.set(STREAM_FORMAT, OUTPUT, INPUT_BUS, &format)?;
                let frames: u32 = stream.get(MAX_FRAMES, GLOBAL, 0)?;
                if !(1..=65536).contains(&frames) {
                    return Err(ErrorKind::UnsupportedConfig.into());
                }
                let samples = vec![0.0; frames as usize * channels as usize];
                let token = register(Context {
                    unit,
                    render: Render { capture, samples },
                });
                stream.token = Some(token);
                stream.set(
                    INPUT_CALLBACK,
                    GLOBAL,
                    0,
                    &Callback {
                        function: input,
                        context: token as *mut c_void,
                    },
                )?;
                // SAFETY: unit is configured and its callback storage is stable.
                check(unsafe { AudioUnitInitialize(unit) })?;
                let actual: Format = stream.get(STREAM_FORMAT, OUTPUT, INPUT_BUS)?;
                require_input(stream.get(HAS_IO, INPUT, INPUT_BUS)?)?;
                if stream.get::<u32>(CURRENT_DEVICE, GLOBAL, 0)? != route.device.id
                    || stream.get::<u32>(ENABLE_IO, INPUT, INPUT_BUS)? != 1
                    || stream.get::<u32>(ENABLE_IO, OUTPUT, 0)? != 0
                    || actual.rate != format.rate
                    || actual.channels != channels
                    || actual.kind != PCM
                    || actual.flags != format.flags
                    || actual.bits != 32
                    || actual.frame_bytes != channels * 4
                    || actual.packet_frames != 1
                    || actual.packet_bytes != actual.frame_bytes
                {
                    return Err(ErrorKind::StreamInvalidated.into());
                }
                Ok(stream)
            }
        }

        impl StreamControl for Stream {
            fn start(&self) -> Result<(), Error> {
                // SAFETY: open returned an initialized unit with a valid callback.
                check(unsafe { AudioOutputUnitStart(self.unit) })?;
                self.running.set(true);
                Ok(())
            }
            fn stop(&self) -> Result<(), Error> {
                if self.running.get() {
                    // SAFETY: called only by the owner, before disposal.
                    check(unsafe { AudioOutputUnitStop(self.unit) })?;
                    self.running.set(false);
                }
                Ok(())
            }
        }

        impl Drop for Stream {
            fn drop(&mut self) {
                let _ = self.stop();
                let context = self.token.take().and_then(retire);
                // SAFETY: the registry is drained. No pending or future
                // callback can use this unit, regardless of disposal status.
                unsafe {
                    let uninitialized = AudioUnitUninitialize(self.unit) == 0;
                    let disposed = AudioComponentInstanceDispose(self.unit) == 0;
                    if !disposed && self.running.get() && !uninitialized {
                        // Stop, uninitialize and dispose all failed. We cannot
                        // prove the hardware stopped, so never open a duplicate.
                        if let Some(context) = context {
                            context.render.capture.signal.stop_retries();
                        }
                    }
                }
            }
        }

        #[cfg(test)]
        mod tests {
            use super::*;
            use crate::audio::mic::tests::{check_frame, setup};

            #[test]
            fn physical_input_only_and_known_profiles() {
                for transport in [b"bltn", b"usb ", b"blue", b"blea", b"ccwl"] {
                    assert!(physical(u32::from_be_bytes(*transport)));
                }
                for transport in [b"virt", b"grup", b"fgrp", b"rscr", b"rstr", b"????"] {
                    assert!(!physical(u32::from_be_bytes(*transport)));
                }
                let mut format = Format {
                    rate: 48000.,
                    kind: PCM,
                    flags: FLOAT | PACKED,
                    packet_bytes: 8,
                    packet_frames: 1,
                    frame_bytes: 8,
                    channels: 2,
                    bits: 32,
                    reserved: 0,
                };
                let stereo = profile(1, &[10], |_| Ok((1, format))).unwrap();
                assert!(require_input(0).is_err());
                assert!(require_input(1).is_ok());
                assert!(profile(1, &[], |_| unreachable!()).is_err());
                assert!(profile(1, &[10], |_| Ok((0, format))).is_err());
                let mono = Format {
                    channels: 1,
                    frame_bytes: 4,
                    packet_bytes: 4,
                    ..format
                };
                let split = profile(1, &[10, 11], |_| Ok((1, mono))).unwrap();
                assert_eq!(split.config.channels, 2);
                assert_eq!(split.config.sample_rate, 48_000);
                assert!(stereo != split);
                assert!(profile(1, &[10, 10], |_| Ok((1, mono))).is_err());
                assert!(profile(1, &[10, 11], |id| {
                    Ok((
                        1,
                        Format {
                            rate: if id == 10 { 48000. } else { 16000. },
                            ..mono
                        },
                    ))
                })
                .is_err());
                format.rate = 16000.;
                format.channels = 1;
                format.packet_bytes = 2;
                format.frame_bytes = 2;
                format.flags = SIGNED | PACKED;
                format.bits = 16;
                assert!(stereo != profile(1, &[10], |_| Ok((1, format))).unwrap());
                for bad in [
                    Format { rate: 0., ..format },
                    Format {
                        rate: f64::NAN,
                        ..format
                    },
                    Format {
                        channels: 0,
                        ..format
                    },
                    Format { kind: 0, ..format },
                    Format { bits: 0, ..format },
                ] {
                    assert!(profile(1, &[10], |_| Ok((1, bad))).is_err());
                }
                for code in [-10847, -54, i32::from_be_bytes(*b"!hog")] {
                    assert_eq!(check(code).unwrap_err().kind(), ErrorKind::PermissionDenied);
                }
            }

            #[test]
            fn delayed_callback_before_or_after_lookup_cannot_use_a_retired_unit() {
                fn fake_context() -> Context {
                    let (capture, _rx) = setup();
                    Context {
                        unit: ptr::null_mut(),
                        render: Render {
                            capture,
                            samples: vec![0.; CHUNK_SAMPLES],
                        },
                    }
                }
                let token = register(fake_context());
                let (release, wait) = std::sync::mpsc::channel();
                let delayed = std::thread::spawn(move || {
                    // Simulate suspension after HAL queued the token but before
                    // the callback's first instruction. No hardware is opened.
                    wait.recv().unwrap();
                    unsafe {
                        input(
                            token as _,
                            ptr::null_mut(),
                            ptr::null(),
                            1,
                            0,
                            ptr::null_mut(),
                        )
                    }
                });
                let already_looked_up = lookup(token).unwrap();
                drop(retire(token).unwrap());
                let replacement = register(fake_context());
                assert_ne!(replacement, token);
                assert!(already_looked_up.lock().unwrap().is_none());
                release.send(()).unwrap();
                assert_eq!(delayed.join().unwrap(), 0);
                assert!(lookup(token).is_none());
                assert!(retire(replacement).is_some());
            }

            #[test]
            fn fake_hal_does_not_pull_muted_audio_or_accept_wrong_buffer_shapes() {
                let (capture, mut rx) = setup();
                let mut render = Render {
                    capture,
                    samples: vec![1.0; CHUNK_SAMPLES],
                };
                let frames = CHUNK_SAMPLES as u32;
                rx.gate.mute(true);
                render
                    .run(frames, |_| panic!("HAL was asked for muted input"))
                    .unwrap();
                check_frame(&mut rx, 0);
                rx.gate.mute(false);
                assert!(render
                    .run(frames + 1, |_| panic!("oversized render"))
                    .is_err());
                let bad = render.run(frames, |list| {
                    list.buffer.bytes -= 1;
                    Ok(false)
                });
                assert_eq!(bad.unwrap_err().kind(), ErrorKind::StreamInvalidated);
                render
                    .run(frames, |_| Err(ErrorKind::PermissionDenied.into()))
                    .unwrap_err();
                render
                    .run(frames, |list| {
                        assert_eq!(list.count, 1);
                        assert_eq!(list.buffer.channels, 1);
                        assert_eq!(list.buffer.bytes as usize, CHUNK_SAMPLES * size_of::<f32>());
                        // SAFETY: this is the owned f32 test buffer described above.
                        unsafe {
                            std::slice::from_raw_parts_mut(
                                list.buffer.data.cast::<f32>(),
                                CHUNK_SAMPLES,
                            )
                        }
                        .fill(0.25);
                        Ok(false)
                    })
                    .unwrap();
                check_frame(&mut rx, 8192);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resample_48k_stereo() {
        let mut r = Resampler::new(48_000, 2);
        // 60 ms of 48 kHz stereo = 2880 frames -> 960 output samples = 3 chunks
        let input = vec![0.5f32; 2880 * 2];
        let chunks = r.push(&input);
        assert_eq!(chunks.len(), 3);
        assert!(chunks.iter().all(|c| c.len() == CHUNK_SAMPLES));
        assert!((chunks[2][100] as f32 / i16::MAX as f32 - 0.5).abs() < 0.01);
    }

    #[test]
    fn resample_is_streaming_consistent() {
        // Feeding in pieces yields the same count as one go.
        let mut a = Resampler::new(44_100, 1);
        let mut b = Resampler::new(44_100, 1);
        let input: Vec<f32> = (0..44_100).map(|i| ((i as f32) * 0.01).sin()).collect();
        let one: usize = a.push(&input).iter().map(Vec::len).sum();
        let many: usize = input
            .chunks(441)
            .map(|c| b.push(c).iter().map(Vec::len).sum::<usize>())
            .sum();
        assert_eq!(one, many);
        assert!((one as i64 - 16_000).abs() <= CHUNK_SAMPLES as i64);
    }

    #[test]
    fn meter_follows_a_voice_over_the_noise_of_the_room() {
        let tone = |db: f32| -> Vec<f32> {
            let a = 10f32.powf(db / 20.0);
            (0..320)
                .map(|i| if (i / 8) % 2 == 0 { a } else { -a })
                .collect()
        };
        let mut m = Meter::mic();
        let mut hear = |db: f32, secs: f32| {
            let mut last = 0.0;
            for _ in 0..(secs / 0.02) as usize {
                last = m.hear(&tone(db), 0.02);
            }
            last
        };
        assert!(hear(-48.0, 5.0) < 0.01, "the room is quiet");
        let loud = hear(-20.0, 0.1);
        assert!((0.6..0.95).contains(&loud), "{loud}");
        let end = hear(-48.0, 0.1);
        assert!((0.2..0.6).contains(&end), "falls slowly: {end}");
        assert_eq!(hear(-48.0, 1.5), 0.0);
        // Muted for a while: the room's noise is still known.
        assert_eq!(m.hear(&[0.0; 320], 20.0), 0.0);
        assert!(m.hear(&tone(-48.0), 0.02) < 0.01);

        let mut m = Meter::voice();
        assert!(m.hear(&tone(-18.0), 0.1) > 0.9);
        assert_eq!(m.hear(&[0.0; 320], 2.0), 0.0);
    }

    #[test]
    fn wav_roundtrip() {
        let dir = std::env::temp_dir().join(format!("kotodama-wav-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("t.wav");
        let samples: Vec<i16> = (0..1600).map(|i| (i * 10) as i16).collect();
        let mut wav = Vec::new();
        let data_len = (samples.len() * 2) as u32;
        wav.extend_from_slice(b"RIFF");
        wav.extend_from_slice(&(36 + data_len).to_le_bytes());
        wav.extend_from_slice(b"WAVEfmt ");
        wav.extend_from_slice(&16u32.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes());
        wav.extend_from_slice(&16_000u32.to_le_bytes());
        wav.extend_from_slice(&32_000u32.to_le_bytes());
        wav.extend_from_slice(&2u16.to_le_bytes());
        wav.extend_from_slice(&16u16.to_le_bytes());
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&data_len.to_le_bytes());
        for s in &samples {
            wav.extend_from_slice(&s.to_le_bytes());
        }
        std::fs::write(&path, wav).unwrap();
        let back = read_wav(&path).unwrap();
        assert_eq!(back.len(), 1600);
        assert!((back[800] as i32 - 8000).abs() < 5);
        std::fs::remove_dir_all(dir).ok();
    }
}
