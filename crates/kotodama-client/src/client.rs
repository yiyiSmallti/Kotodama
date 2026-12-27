//! The realtime client loop.
//!
//! ```text
//!  capture thread ─(latest-only)─┐
//!  mic / file audio ─────────────┼─▶ writer ─▶ gateway
//!  control (results, text, …) ───┘
//!  gateway ─▶ reader ─┬ action  ─▶ executor thread ─▶ result ─▶ control
//!                     ├ cancel  ─▶ executor.cancel_all(), silence
//!                     ├ audio_out ─▶ loudspeaker
//!                     ├ request_crop ─▶ 1:1 crop of the newest raw frame ─▶ control
//!                     └ confirm/text/vad ─▶ UI events
//! ```

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use futures_util::{SinkExt, StreamExt};
use kotodama_media::{
    encode_jpeg, ChangeDetector, FrameScheduler, LatestSlot, RawFrame, SessionClock,
};
use kotodama_proto::{
    fit_stream_size, ActionResult, ActionStatus, AudioChunk, AudioFormat, ClientMsg, CropInfo,
    GatewayMsg, MediaPacket, Rect, Size, StreamConfig, StreamGeometry, VideoFrame,
    PROTOCOL_VERSION, STOP_MUTED,
};
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::{header::AUTHORIZATION, HeaderValue};
use tokio_tungstenite::tungstenite::Message;
use tracing::{debug, info, warn};

use crate::audio::{Meter, CHUNK_MS, SAMPLE_RATE};
use crate::capture::ScreenSource;
use crate::executor::{Executor, FrameHint, Rig};
use crate::input::InputDriver;
use crate::playback::Player;
use crate::takeover::{
    spawn_poller, ProbeFactory, Takeover, TakeoverConfig, Trip, PHYSICAL_TAKEOVER,
};
use crate::ui::Pending;
use crate::watch::{Unwatched, Watch};

#[derive(Clone, Debug)]
pub struct ClientConfig {
    pub workspace: Option<crate::workspace::Workspace>,
    pub keep_off_pid: Vec<u32>,
    pub gateway_url: String,
    /// Stream frames fit in this long edge...
    pub max_edge: u32,
    /// ...and this many pixels.
    pub max_pixels: u64,
    pub max_fps: f32,
    pub idle_fps: f32,
    pub jpeg_quality: u8,
    /// Fraction of the screen (0..=1) that must change at once for queued actions
    /// planned on older frames to be refused as `stale`. 0 disables the guard.
    pub stale_change_fraction: f32,
    /// Crops larger than this (long edge, physical pixels) are downscaled to fit.
    pub crop_max_edge: u32,
    pub crop_jpeg_quality: u8,
    /// The driver has a pointer of its own and leaves the user's alone, so
    /// moving the mouse does not stop the model.
    pub own_pointer: bool,
    /// Let the pointer glide to its target, so that the user can follow it.
    /// Costs a few tenths of a second per move.
    pub glide: bool,
    pub action_speed: kotodama_proto::ActionSpeed,
    /// What [`ClientIo::takeover_probe`] sees may stop the model. Otherwise
    /// the model only waits for the user.
    pub kill_switch: bool,
    pub takeover: TakeoverConfig,
    pub instructions: Option<String>,
    pub platform: String,
}

impl Default for ClientConfig {
    fn default() -> Self {
        Self {
            workspace: None,
            keep_off_pid: Vec::new(),
            gateway_url: "ws://127.0.0.1:7878".into(),
            max_edge: 1280,
            max_pixels: 1280 * 800,
            max_fps: 8.0,
            idle_fps: 1.0,
            jpeg_quality: 70,
            stale_change_fraction: 0.3,
            crop_max_edge: 1280,
            crop_jpeg_quality: 90,
            own_pointer: false,
            glide: false,
            action_speed: Default::default(),
            kill_switch: true,
            takeover: TakeoverConfig::default(),
            instructions: None,
            platform: std::env::consts::OS.into(),
        }
    }
}

impl ClientConfig {
    /// How the stream relates to a screen of this size.
    pub fn geometry(&self, screen: Size) -> StreamGeometry {
        let stream = fit_stream_size(screen, self.max_edge, self.max_pixels);
        StreamGeometry::new(screen, stream)
    }
}

/// Input from the local user (keyboard UI, tests).
#[derive(Clone, Debug, PartialEq)]
pub enum UserInput {
    ContinueBudget,
    Text(String),
    Submit {
        text: String,
        receipt: u64,
    },
    WorkspaceReply {
        number: u64,
        approved: bool,
    },
    Confirm {
        action_id: String,
        approved: bool,
    },
    /// Whether to listen to the microphone. Muting also silences the model.
    Listen(bool),
    /// Like Stop or Listen(false), but initiated outside the host app.
    IslandStop {
        muted: bool,
    },
    Stop,
    Quit,
}

fn cosmetic_control(text: &str) -> bool {
    kotodama_proto::clear_annotations_request(text)
        || kotodama_proto::captions::parse(text).is_some()
}

#[test]
fn only_annotation_and_caption_controls_bypass_typed_turn_handling() {
    for text in [
        " /clear\n",
        "请把屏幕上的标注清掉。",
        "Please clear the annotations!",
        "/caption reset",
        "把字幕背景改成蓝色",
        "make captions red",
    ] {
        assert!(cosmetic_control(text), "{text}");
    }
    for text in [
        "继续执行",
        "/act",
        "/clear later",
        "click clear annotations",
        "make captions red and save",
    ] {
        assert!(!cosmetic_control(text), "{text}");
    }
}

pub type DriverFactory = Box<dyn FnOnce() -> anyhow::Result<Box<dyn InputDriver>> + Send>;

pub struct ClientIo {
    /// Used only for the opening handshake, never part of the settings.
    pub token: Option<String>,
    pub audio: Option<mpsc::Receiver<Vec<i16>>>,
    /// Plays the model's voice; `None`: nobody hears it.
    pub player: Option<Player>,
    pub user: mpsc::Receiver<UserInput>,
    /// The terminal needs the id to put on a bare yes or no.
    pub pending: Arc<Pending>,
    /// Everything the gateway says, for the UI.
    pub events: mpsc::UnboundedSender<GatewayMsg>,
    /// Sees what the user does with mouse and keyboard, for the local kill
    /// switch and to keep out of their way; `None`: nobody looks.
    pub takeover_probe: Option<ProbeFactory>,
    /// Kill-switch trips (the user grabbed the mouse / pressed Esc), for the UI.
    pub takeovers: Option<mpsc::UnboundedSender<Trip>>,
    /// Sees what the model does, as it does it.
    pub watch: Arc<dyn Watch>,
}

impl ClientIo {
    /// Only the gateway and the user, without sound or a kill switch.
    pub fn new(user: mpsc::Receiver<UserInput>, events: mpsc::UnboundedSender<GatewayMsg>) -> Self {
        Self {
            token: None,
            audio: None,
            player: None,
            user,
            pending: Arc::default(),
            events,
            takeover_probe: None,
            takeovers: None,
            watch: Arc::new(Unwatched),
        }
    }
}

/// The newest full-resolution capture, kept for crops.
#[derive(Clone)]
struct RawCapture {
    frame: Arc<RawFrame>,
    /// Stream frame showing the same contents, if any was sent.
    frame_seq: Option<u32>,
    ts_us: u64,
}

type LatestRaw = Arc<Mutex<Option<RawCapture>>>;

/// The session loop alone changes the generation. Odd generations are paused.
/// A capture, crop or queued packet must belong to the same running interval
/// when it finishes, even if a pause and resume both occurred in the meantime.
#[derive(Clone, Default)]
struct MediaGate {
    epoch: Arc<AtomicU64>,
    strict_frame: Arc<AtomicBool>,
}

impl MediaGate {
    fn active(&self) -> Option<u64> {
        let n = self.epoch.load(Ordering::Acquire);
        (n & 1 == 0).then_some(n)
    }

    // The coarse transmission grid may miss a one-pixel text edit. Compare
    // against the existing crop buffer on negotiated sessions only. No
    // additional images are retained or sent because of this check.
    fn changed(&self, raw: &LatestRaw, current: &RawFrame, grid_changed: bool) -> bool {
        if !self.strict_frame.load(Ordering::Acquire) {
            return false;
        }
        if grid_changed {
            return true;
        }
        let last = raw.lock().unwrap().as_ref().map(|r| r.frame.clone());
        last.is_none_or(|prev| prev.size() != current.size() || prev.rgba != current.rgba)
    }

    fn transition(&self) {
        self.epoch.fetch_add(1, Ordering::AcqRel);
    }
}

#[test]
fn precise_comparison_catches_a_single_missed_pixel_only_when_negotiated() {
    let media = MediaGate::default();
    let mut screen = RawFrame::solid(128, 96, [255; 3]);
    let raw = Arc::new(Mutex::new(Some(RawCapture {
        frame: Arc::new(screen.clone()),
        frame_seq: Some(1),
        ts_us: 0,
    })));
    assert!(!media.changed(&raw, &screen, true));
    media.strict_frame.store(true, Ordering::Release);
    assert!(!media.changed(&raw, &screen, false));
    screen.rgba[4 * (105 + 128 * 41)] = 0;
    assert!(media.changed(&raw, &screen, false));
}

enum Outbound {
    Control(Message),
    During(u64, Message),
    Resume(u64, Message),
}

/// The session can also end by dropping its future (while the capture thread
/// is parked, for example). Stop the screen and the takeover poller in both cases.
struct CaptureThread {
    handle: std::thread::JoinHandle<()>,
    stop: Arc<AtomicBool>,
}

impl Drop for CaptureThread {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        self.handle.thread().unpark();
    }
}

#[allow(clippy::too_many_arguments)]
fn capture_loop(
    mut screen: Box<dyn ScreenSource>,
    geometry: StreamGeometry,
    cfg: ClientConfig,
    clock: SessionClock,
    hint: Arc<FrameHint>,
    out: LatestSlot<(u64, VideoFrame)>,
    raw: LatestRaw,
    stop: Arc<AtomicBool>,
    media: MediaGate,
) {
    let mut sched = FrameScheduler::new(cfg.max_fps, cfg.idle_fps);
    let mut detector = ChangeDetector::new(32, 6);
    let period = sched.poll_interval();
    let mut slow_warned = false;
    let mut refreshed_after = 0;
    while !stop.load(Ordering::Acquire) {
        let Some(epoch) = media.active() else {
            // The session loop wakes us on resume or shutdown.
            std::thread::park();
            continue;
        };
        let t0 = Instant::now();
        let started_us = clock.now_us();
        let captured = screen.capture();
        let failed = captured.is_err();
        match captured {
            Ok(frame) => {
                if stop.load(Ordering::Acquire) || media.active() != Some(epoch) {
                    continue;
                }
                // Either reserve an earlier sequence number than the action's
                // floor, or discard a capture straddling the action. In
                // particular it must not consume the forced refresh.
                let last = hint.finished_us.lock().unwrap();
                let resume_min = hint.resume_min_us.load(Ordering::Acquire);
                if started_us < resume_min || last.is_some_and(|end| started_us <= end) {
                    continue;
                }
                let change = detector.observe(&frame);
                if media.changed(&raw, &frame, !change.is_static()) {
                    hint.mark_any_change();
                }
                if cfg.stale_change_fraction > 0.0 && change.fraction >= cfg.stale_change_fraction {
                    hint.mark_large_change();
                }
                // A resume requires one new capture even on a static screen.
                // A capture already in progress must not consume this request.
                let force =
                    hint.force.swap(false, Ordering::SeqCst) || resume_min > refreshed_after;
                refreshed_after = resume_min;
                let sent = sched
                    .should_send(started_us, !change.is_static(), force)
                    .then(|| hint.next_seq.fetch_add(1, Ordering::SeqCst));
                drop(last);
                let video = sent.map(|seq| {
                    let rgb = frame.to_rgb_scaled(geometry.stream);
                    VideoFrame {
                        seq,
                        ts_us: started_us,
                        width: rgb.width() as u16,
                        height: rgb.height() as u16,
                        jpeg: encode_jpeg(&rgb, cfg.jpeg_quality),
                    }
                });
                let mut latest = raw.lock().unwrap();
                if media.active() != Some(epoch) {
                    // A late capture may have consumed the resume request.
                    hint.force.store(true, Ordering::SeqCst);
                    continue;
                }
                // A static frame still matches the last stream frame the model saw.
                let frame_seq = sent.or_else(|| {
                    change
                        .is_static()
                        .then(|| latest.as_ref().and_then(|r| r.frame_seq))
                        .flatten()
                });
                *latest = Some(RawCapture {
                    frame: Arc::new(frame),
                    frame_seq,
                    ts_us: started_us,
                });
                drop(latest);
                // A crop requested on receipt must see at least this frame.
                if let Some(video) = video {
                    out.put((epoch, video));
                }
            }
            Err(e) => {
                // We cannot vouch for the last image across a gap, even
                // when the first good image looks exactly like it.
                if media.strict_frame.load(Ordering::Acquire) && media.active() == Some(epoch) {
                    hint.invalidate_strict();
                }
                warn!("screen capture failed: {e}");
            }
        }
        let spent = t0.elapsed();
        if spent > period && !slow_warned {
            warn!("capture+encode takes {spent:?}, above the {period:?} frame period; lower --max-edge or --fps");
            slow_warned = true;
        }
        // Poll fast after input, but don't spin on persistent capture errors.
        let wait = if !failed && hint.force.load(Ordering::Relaxed) {
            Duration::from_millis(5)
        } else {
            period.saturating_sub(spent)
        };
        std::thread::park_timeout(wait);
    }
}

#[test]
fn strict_capture_gap_invalidates_immediately_and_resends_identical_pixels() {
    struct Screen {
        step: u8,
        strict: bool,
        hint: Arc<FrameHint>,
        stop: Arc<AtomicBool>,
    }

    impl ScreenSource for Screen {
        fn size(&self) -> Size {
            Size::new(64, 48)
        }

        fn capture(&mut self) -> anyhow::Result<RawFrame> {
            self.step += 1;
            match self.step {
                1 => {}
                2 => {
                    assert!(self.hint.check_frame(0, true).is_ok());
                    anyhow::bail!("first missed capture");
                }
                3 | 4 => {
                    // No new sequence has been assigned during the gap.
                    assert_eq!(self.hint.next_seq.load(Ordering::SeqCst), 1);
                    assert_eq!(self.hint.check_frame(0, true).is_err(), self.strict);
                    assert!(self.hint.check_frame(0, false).is_ok());
                    assert_eq!(self.hint.force.load(Ordering::SeqCst), self.strict);
                    if self.step == 3 {
                        anyhow::bail!("second missed capture");
                    }
                }
                _ => self.stop.store(true, Ordering::Release),
            }
            Ok(RawFrame::solid(64, 48, [255; 3]))
        }
    }

    for strict in [false, true] {
        let media = MediaGate::default();
        media.strict_frame.store(strict, Ordering::Release);
        let hint = Arc::new(FrameHint::default());
        let stop = Arc::new(AtomicBool::new(false));
        let screen = Screen {
            step: 0,
            strict,
            hint: hint.clone(),
            stop: stop.clone(),
        };
        let cfg = ClientConfig {
            max_fps: 1000.0,
            idle_fps: 0.01,
            stale_change_fraction: 0.0,
            ..Default::default()
        };
        let geometry = cfg.geometry(screen.size());
        let video = LatestSlot::new();
        capture_loop(
            Box::new(screen),
            geometry,
            cfg,
            SessionClock::start(),
            hint.clone(),
            video.clone(),
            LatestRaw::default(),
            stop,
            media,
        );
        let ((_, frame), _) = video.try_take().unwrap();
        assert_eq!(frame.seq, u32::from(strict));
        assert!(hint.check_frame(frame.seq, true).is_ok());
        assert_eq!(hint.check_frame(0, true).is_err(), strict);
        assert!(!hint.force.load(Ordering::SeqCst));
    }
}

/// Cuts a stream-pixel rectangle out of the newest capture at full resolution.
fn make_crop(
    cap: &RawCapture,
    geometry: StreamGeometry,
    req_id: String,
    rect: Rect,
    crop_seq: u32,
    max_edge: u32,
    quality: u8,
) -> Result<(CropInfo, Vec<u8>), String> {
    // Map against the captured frame's real size (it can differ from the
    // announced screen size if the display mode changed).
    let g = StreamGeometry::new(cap.frame.size(), geometry.stream);
    let sr = g.rect_to_screen(rect).ok_or_else(|| {
        format!(
            "rect {rect:?} is outside the {}x{} frame",
            geometry.stream.width, geometry.stream.height
        )
    })?;
    let region = cap.frame.crop(
        sr.x as u32,
        sr.y as u32,
        sr.x as u32 + sr.w,
        sr.y as u32 + sr.h,
    );
    let long = region.width.max(region.height);
    let scale = if long > max_edge.max(1) {
        max_edge.max(1) as f64 / long as f64
    } else {
        1.0
    };
    let target = Size::new(
        ((region.width as f64 * scale).round() as u32).max(1),
        ((region.height as f64 * scale).round() as u32).max(1),
    );
    let rgb = region.to_rgb_scaled(target);
    let jpeg = encode_jpeg(&rgb, quality);
    let info = CropInfo {
        req_id,
        crop_seq,
        rect: g.rect_to_stream(sr),
        screen_rect: sr,
        width: target.width,
        height: target.height,
        scale,
        frame_seq: cap.frame_seq,
        changed_since_request: false,
        ts_us: cap.ts_us,
    };
    Ok((info, jpeg))
}

/// The model's voice, and until when it can be heard.
struct Voice {
    player: Option<Player>,
    takeover: Arc<Takeover>,
    until_us: u64,
    warned: bool,
}

impl Voice {
    fn say(&mut self, a: &AudioChunk, now_us: u64) {
        if self.player.as_mut().is_some_and(|p| p.push(a)) {
            self.until_us = self.until_us.max(now_us) + a.duration_us();
            self.takeover.talks_until(self.until_us);
        } else if !std::mem::replace(&mut self.warned, true) {
            warn!("the model is talking, but there is no loudspeaker to play it on");
        }
    }

    fn hush(&mut self) {
        if let Some(p) = &mut self.player {
            p.flush();
        }
        self.until_us = 0;
        self.takeover.talks_until(0);
    }
}

/// Keep source consumption and listening changes on the session loop so that
/// samples cannot race a mute or survive a pause in a separate sending task.
struct Microphone {
    source: Option<mpsc::Receiver<Vec<i16>>>,
    muted: bool,
    seq: u32,
    ts: Option<u64>,
    meter: Meter,
    floats: Vec<f32>,
}

impl Microphone {
    fn new(source: Option<mpsc::Receiver<Vec<i16>>>) -> Self {
        Self {
            source,
            muted: false,
            seq: 0,
            ts: None,
            meter: Meter::mic(),
            floats: Vec::new(),
        }
    }

    async fn recv(&mut self) -> Option<Vec<i16>> {
        self.source.as_mut()?.recv().await
    }

    fn listen(&mut self, on: bool, watch: &dyn Watch) {
        if on && self.muted {
            // Never replay a backlog captured before the user opted back in.
            if let Some(source) = &mut self.source {
                for _ in 0..source.len() {
                    let _ = source.try_recv();
                }
            }
        }
        self.muted = !on;
        watch.listening(on);
    }

    fn pause(&mut self, watch: &dyn Watch) {
        if !self.muted {
            self.listen(false, watch);
        }
        self.ts = None;
        self.meter = Meter::mic();
        watch.mic(0.0);
    }

    // Ordinary muting keeps the audio timeline running with silence. During a
    // budget pause the caller discards samples without even making a packet.
    fn packet(&mut self, mut samples: Vec<i16>, clock: SessionClock, watch: &dyn Watch) -> Message {
        if self.muted {
            samples.fill(0);
        }
        self.floats.clear();
        self.floats
            .extend(samples.iter().map(|s| *s as f32 / i16::MAX as f32));
        // Timestamps advance by sample count, anchored to the clock at the first chunk,
        // so jitter in delivery does not distort the audio timeline.
        let t = *self.ts.get_or_insert_with(|| clock.now_us());
        let chunk = AudioChunk {
            seq: self.seq,
            ts_us: t,
            sample_rate: SAMPLE_RATE,
            channels: 1,
            samples,
        };
        watch.mic(
            self.meter
                .hear(&self.floats, chunk.duration_us() as f32 / 1e6),
        );
        self.ts = Some(t + chunk.duration_us().max(CHUNK_MS as u64 * 1000));
        self.seq += 1;
        Message::Binary(MediaPacket::AudioIn(chunk).encode().into())
    }
}

/// Crops the client produced, newest last; actions may refer to them.
const KEEP_CROPS: usize = 32;

/// Runs one session until the gateway closes it or the user quits.
pub async fn run(
    cfg: ClientConfig,
    screen: Box<dyn ScreenSource>,
    make_driver: DriverFactory,
    io: ClientIo,
) -> anyhow::Result<()> {
    let ClientIo {
        token,
        audio,
        player,
        mut user,
        pending,
        events,
        takeover_probe,
        takeovers,
        watch,
    } = io;
    let geometry = cfg.geometry(screen.size());
    let (from, to) = (geometry.screen, geometry.stream);
    info!(
        "screen {}x{} -> stream {}x{}",
        from.width, from.height, to.width, to.height
    );

    // For wss://. Fails if there is a provider already, which is as good.
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    let mut request = cfg.gateway_url.as_str().into_client_request()?;
    if let Some(token) = token {
        let mut value = HeaderValue::from_str(&format!("Bearer {token}"))?;
        value.set_sensitive(true);
        request.headers_mut().insert(AUTHORIZATION, value);
    }
    // No Nagle, with or without TLS: latency matters more than throughput.
    let (ws, _) = tokio_tungstenite::connect_async_with_config(request, None, true).await?;
    let (mut sink, mut stream) = ws.split();

    let hello = ClientMsg::Hello {
        strict_frame: cfg.platform.eq_ignore_ascii_case("macos"),
        protocol: PROTOCOL_VERSION,
        stream: StreamConfig {
            geometry,
            max_fps: cfg.max_fps,
            idle_fps: cfg.idle_fps,
            audio: audio.as_ref().map(|_| AudioFormat {
                sample_rate: SAMPLE_RATE,
                channels: 1,
            }),
            platform: cfg.platform.clone(),
        },
        instructions: cfg.instructions.clone(),
    };
    sink.send(Message::Text(serde_json::to_string(&hello)?.into()))
        .await?;

    if let Some(workspace) = &cfg.workspace {
        let tools = ClientMsg::WorkspaceTools {
            tools: workspace.names(),
        };
        sink.send(Message::Text(serde_json::to_string(&tools)?.into()))
            .await?;
    }
    let (tool_tx, mut tool_rx) = mpsc::unbounded_channel();
    let mut requests = crate::workspace::Requests::default();
    let clock = SessionClock::start();
    let hint = Arc::new(FrameHint::default());
    let stop = Arc::new(AtomicBool::new(false));

    // Executor.
    let (res_tx, mut res_rx) = mpsc::unbounded_channel();
    let takeover = Arc::new(Takeover::connected(cfg.own_pointer));
    let rig = Rig {
        geometry,
        clock,
        hint: hint.clone(),
        takeover: takeover.clone(),
        watch: watch.clone(),
        glide: cfg.glide,
        keep_off: crate::keep_off::KeepOff::new(cfg.keep_off_pid.clone()),
    };
    let executor = Executor::spawn_with_speed(make_driver, rig, res_tx, cfg.action_speed)?;
    let mut voice = Voice {
        player,
        takeover: takeover.clone(),
        until_us: 0,
        warned: false,
    };

    // Kill switch: cancels locally first, tells the gateway afterwards.
    let (trip_tx, mut trip_rx) = mpsc::unbounded_channel::<Trip>();
    let trip_tx = cfg.kill_switch.then_some(trip_tx);
    if let Some(make_probe) = takeover_probe {
        spawn_poller(
            make_probe,
            cfg.takeover.clone(),
            takeover.clone(),
            executor.clone(),
            clock,
            trip_tx,
            stop.clone(),
        )?;
    }

    // Capture thread.
    let media = MediaGate::default();
    let video = LatestSlot::new();
    let raw: LatestRaw = Arc::new(Mutex::new(None));
    let handle = {
        let media = media.clone();
        let (video, hint, stop, cfg, raw) = (
            video.clone(),
            hint.clone(),
            stop.clone(),
            cfg.clone(),
            raw.clone(),
        );
        std::thread::Builder::new()
            .name("capture".into())
            .spawn(move || {
                capture_loop(screen, geometry, cfg, clock, hint, video, raw, stop, media)
            })?
    };
    let capture = CaptureThread { handle, stop };
    let crops: Arc<Mutex<VecDeque<CropInfo>>> = Arc::new(Mutex::new(VecDeque::new()));
    let crop_seq = Arc::new(AtomicU32::new(0));

    // Writer: control + audio (ordered), then newest video.
    let (ctl_tx, mut ctl_rx) = mpsc::channel::<Outbound>(512);
    let video_w = video.clone();
    let writer_media = media.clone();
    let refresh_for_resume = {
        let hint = hint.clone();
        let thread = capture.handle.thread().clone();
        move || {
            hint.resume_min_us
                .fetch_max(clock.now_us().saturating_add(1), Ordering::Release);
            thread.unpark();
        }
    };
    let writer_hint = hint.clone();
    let writer_refresh = refresh_for_resume.clone();
    let writer = tokio::spawn(async move {
        loop {
            let next = tokio::select! {
                biased;
                m = ctl_rx.recv() => match m { Some(m) => m, None => break },
                v = video_w.take() => match v {
                    // Encoding or queueing may have straddled a resume.
                    Some(((_, f), _)) if f.ts_us < writer_hint.resume_min_us.load(Ordering::Acquire) => continue,
                    Some(((epoch, f), _)) => Outbound::During(epoch, Message::Binary(MediaPacket::Video(f).encode().into())),
                    None => break,
                },
            };
            let msg = match next {
                Outbound::Control(msg) => msg,
                Outbound::Resume(epoch, msg) if writer_media.active() == Some(epoch) => {
                    // The writer now owns this message. Video cannot overtake it.
                    writer_refresh();
                    msg
                }
                Outbound::During(epoch, msg) if writer_media.active() == Some(epoch) => msg,
                Outbound::During(..) | Outbound::Resume(..) => continue,
            };
            let close = matches!(msg, Message::Close(_));
            if sink.send(msg).await.is_err() || close {
                break;
            }
        }
    });

    let mut mic = Microphone::new(audio);

    let send_ctl = |m: ClientMsg| {
        let ctl = ctl_tx.clone();
        let msg = Message::Text(serde_json::to_string(&m).expect("serializable").into());
        let outgoing = match m {
            ClientMsg::Stop { .. }
            | ClientMsg::ContinueBudget
            | ClientMsg::Ping { .. }
            | ClientMsg::ActionResult(_) => Some(Outbound::Control(msg)),
            ClientMsg::UserText { ref text, .. } if kotodama_proto::resume_request(text) => {
                media.active().map(|epoch| Outbound::Resume(epoch, msg))
            }
            _ => media.active().map(|epoch| Outbound::During(epoch, msg)),
        };
        async move {
            match outgoing {
                Some(msg) => ctl.send(msg).await.is_ok(),
                None => true,
            }
        }
    };

    let dismiss = || {
        if let Some(id) = pending.take() {
            takeover.ask(false);
            watch.answered(&id);
        }
    };
    let mut resume_requested = false;
    // A user mute interrupts the current turn. Keep refusing late tool calls
    // until they address the model again. A budget pause does not set this.
    let mut muted_turn = false;
    let mut notify_after_local_stop = false;
    // Cancel clears the island's thinking/stop affordance. A follow-up
    // already sent over the wire belongs after the final stop receipt.
    let mut show_after_cancel = false;
    let mut ping = tokio::time::interval(Duration::from_secs(5));
    let result: anyhow::Result<()> = loop {
        let budget_paused = media.active().is_none();
        tokio::select! {
            msg = stream.next() => {
                let Some(msg) = msg else { break Ok(()) };
                let msg = match msg { Ok(m) => m, Err(e) => break Err(e.into()) };
                match msg {
                    Message::Text(t) => {
                        let m: GatewayMsg = match serde_json::from_str(&t) {
                            Ok(m) => m,
                            Err(e) => { warn!("bad gateway message: {e}: {t}"); continue; }
                        };
                        // A budget report can overtake the end of a reply or the
                        // gateway's confirmation of an earlier preference change.
                        // Keep those visible without admitting partial output or new work.
                        if budget_paused && !matches!(m,
                            GatewayMsg::Usage { .. } | GatewayMsg::TokenUsage { .. }
                            | GatewayMsg::Preferences { .. }
                            | GatewayMsg::AssistantText { is_final: true, .. }
                            | GatewayMsg::TurnDone
                            | GatewayMsg::Pong { .. } | GatewayMsg::Cancel { .. }
                            | GatewayMsg::Error { .. }
                        ) {
                            continue;
                        }
                        // A local stop has already cancelled the executor's old
                        // epoch. Refuse late actions here, including crop actions,
                        // so they cannot queue under the new epoch and run later.
                        if let GatewayMsg::Action { action_id, .. } = &m {
                            if muted_turn || takeover.awaiting_cancel() || takeover.held(clock.now_us()) {
                                let r = ActionResult {
                                    action_id: action_id.clone(),
                                    status: ActionStatus::Cancelled,
                                    error: Some("local stop or user takeover".into()),
                                    ts_us: clock.now_us(),
                                    after_frame_seq: None,
                                };
                                watch.told(&m);
                                watch.result(&r);
                                let _ = events.send(m);
                                if !send_ctl(ClientMsg::ActionResult(r)).await { break Ok(()); }
                                continue;
                            }
                        }
                        match &m {
                            GatewayMsg::Welcome { strict_frame: true, .. } if cfg.platform.eq_ignore_ascii_case("macos") => {
                                media.strict_frame.store(true,Ordering::Release);
                                hint.invalidate_strict();
                            }
                            GatewayMsg::Usage { paused: true, .. } if !budget_paused => {
                                show_after_cancel = false;
                                media.transition();
                                video.try_take();
                                raw.lock().unwrap().take();
                                crops.lock().unwrap().clear();
                                dismiss();
                                requests.cancel();
                                executor.cancel_all();
                                takeover.turn(false, clock.now_us());
                                voice.hush();
                                mic.pause(watch.as_ref());
                            }
                            GatewayMsg::Usage { paused: false, .. } if budget_paused => {
                                if !resume_requested {
                                    continue;
                                }
                                resume_requested = false;
                                hint.force.store(true, Ordering::SeqCst);
                                media.transition();
                                capture.handle.thread().unpark();
                            }
                            GatewayMsg::Annotation { annotation } if annotation.validate(geometry.stream).is_err() => continue,
                            GatewayMsg::Cancel { .. } | GatewayMsg::TurnDone => {
                                requests.cancel();
                                takeover.turn(false, clock.now_us());
                                takeover.ask(false);
                            }
                            GatewayMsg::ConfirmAction { action_id, .. } => {
                                if let Some(old) = pending.set(Some(action_id.clone())) {
                                    watch.answered(&old);
                                }
                                takeover.turn(true, clock.now_us());
                                takeover.ask(true);
                            }
                            // A final line received during the pause belongs to the
                            // interrupted turn. Esc should still be the user's key.
                            GatewayMsg::Action { .. }
                            | GatewayMsg::AssistantText { .. }
                            | GatewayMsg::Vad { speaking: false, .. } if !budget_paused => {
                                takeover.turn(true, clock.now_us());
                            }
                            GatewayMsg::Vad { speaking: true, .. } => takeover.addressed(false),
                            GatewayMsg::UserTranscript { text, is_final: true }
                                if !budget_paused && !muted_turn && !mic.muted
                                    && !takeover.awaiting_cancel() && kotodama_proto::resume_request(text) => {
                                refresh_for_resume();
                            }
                            _ => {}
                        }
                        // Submitting can immediately report work and a result.
                        if matches!(m, GatewayMsg::Action { .. }) {
                            watch.told(&m);
                        }
                        match &m {
                            GatewayMsg::WorkspaceCall { req_id, name, args, .. } => {
                                if muted_turn || !cfg.workspace.as_ref().is_some_and(|w|
                                    requests.start(w,req_id.clone(),name.clone(),args.clone(),tool_tx.clone())) {
                                    send_ctl(ClientMsg::WorkspaceResult {req_id:req_id.clone(),result:serde_json::json!({"error":"tool unavailable"})}).await;
                                }
                                continue;
                            }
                            GatewayMsg::Action { action_id, action, frame_seq, strict_frame: true, crop } => {
                                let seq = frame_seq.filter(|_| crop.is_none() && media.strict_frame.load(Ordering::Acquire));
                                executor.submit_strict(action_id.clone(), action.clone(), seq)
                            }
                            GatewayMsg::Action { action_id, action, frame_seq, strict_frame: false, crop: None } => executor.submit(action_id.clone(), action.clone(), *frame_seq),
                            GatewayMsg::Action { action_id, action, frame_seq, crop: Some(crop_id), .. } => {
                                let info = crops.lock().unwrap().iter().rev().find(|c| &c.req_id == crop_id).cloned();
                                match info {
                                    Some(info) => executor.submit_in_crop(action_id.clone(), action.clone(), *frame_seq, info),
                                    None => {
                                        let r = ActionResult {
                                            action_id: action_id.clone(),
                                            status: ActionStatus::Failed,
                                            error: Some(format!("unknown crop {crop_id:?}")),
                                            ts_us: clock.now_us(),
                                            after_frame_seq: None,
                                        };
                                        watch.result(&r);
                                        send_ctl(ClientMsg::ActionResult(r)).await;
                                    }
                                }
                            }
                            GatewayMsg::RequestCrop { req_id, rect, frame_seq } => {
                                let Some(epoch) = media.active() else { continue };
                                let media = media.clone();
                                let (req_id, rect, asked_frame) = (req_id.clone(), *rect, *frame_seq);
                                let (raw, crops, hint, ctl) = (raw.clone(), crops.clone(), hint.clone(), ctl_tx.clone());
                                let seq = crop_seq.fetch_add(1, Ordering::SeqCst);
                                let (max_edge, quality) = (cfg.crop_max_edge, cfg.crop_jpeg_quality);
                                tokio::spawn(async move {
                                    let cap = raw.lock().unwrap().clone();
                                    if media.active() != Some(epoch) { return; }
                                    let id = req_id.clone();
                                    let made = match cap {
                                        None => Err("no frame captured yet".to_string()),
                                        Some(cap) => tokio::task::spawn_blocking(move || {
                                            make_crop(&cap, geometry, id, rect, seq, max_edge, quality)
                                        })
                                        .await
                                        .unwrap_or_else(|e| Err(format!("crop task failed: {e}"))),
                                    }.and_then(|(info, jpeg)| {
                                        // An action may also finish while the crop is encoded.
                                        if hint.finished_us.lock().unwrap().is_some_and(|end| info.ts_us <= end) {
                                            return Err("waiting for a post-action capture".to_string());
                                        }
                                        Ok((info, jpeg))
                                    });
                                    let msgs = match made {
                                        Ok((mut info, jpeg)) => {
                                            info.changed_since_request = asked_frame
                                                .is_some_and(|f| hint.changed_since(f).is_some());
                                            {
                                                let mut c = crops.lock().unwrap();
                                                if media.active() != Some(epoch) { return; }
                                                c.push_back(info.clone());
                                                if c.len() > KEEP_CROPS { c.pop_front(); }
                                            }
                                            let bin = MediaPacket::Crop(VideoFrame {
                                                seq: info.crop_seq,
                                                ts_us: info.ts_us,
                                                width: info.width as u16,
                                                height: info.height as u16,
                                                jpeg,
                                            });
                                            vec![
                                                Message::Text(serde_json::to_string(&ClientMsg::Crop(info)).expect("serializable").into()),
                                                Message::Binary(bin.encode().into()),
                                            ]
                                        }
                                        Err(error) => vec![Message::Text(
                                            serde_json::to_string(&ClientMsg::CropFailed { req_id, error }).expect("serializable").into(),
                                        )],
                                    };
                                    for m in msgs {
                                        if ctl.send(Outbound::During(epoch, m)).await.is_err() { break; }
                                    }
                                });
                            }
                            GatewayMsg::Cancel { action_ids, reason } => {
                                // The executor cancels by epoch; a targeted cancel still drops the whole queue,
                                // since later actions were planned on top of the cancelled ones.
                                debug!(n = action_ids.len(), "cancel: {reason}");
                                executor.cancel_all();
                                if action_ids.is_empty() {
                                    takeover.acknowledged(reason);
                                }
                                voice.hush();
                                // A turn can finish with a question still open. Only a cancel drops it.
                                dismiss();
                            }
                            GatewayMsg::Pong { ts_us } => debug!(rtt_ms = (clock.now_us().saturating_sub(*ts_us)) as f64 / 1000.0, "pong"),
                            _ => {}
                        }
                        if !matches!(m, GatewayMsg::Action { .. }) {
                            watch.told(&m);
                        }
                        if let GatewayMsg::Cancel { action_ids, reason } = &m {
                            // Each typed correction cuts the previous turn and immediately
                            // starts another. A mode_change only acknowledges a preference.
                            // Let the island clear the old turn before showing the new one.
                            if action_ids.is_empty() && (show_after_cancel || reason == "new_user_text")
                                && !budget_paused && !muted_turn && !takeover.awaiting_cancel() {
                                show_after_cancel = false;
                                watch.sent();
                                takeover.turn(true, clock.now_us());
                            }
                        }
                        let _ = events.send(m);
                    }
                    Message::Binary(b) if !budget_paused && !muted_turn && !takeover.awaiting_cancel() => match MediaPacket::decode(&b) {
                        Ok(MediaPacket::AudioOut(a)) => voice.say(&a, clock.now_us()),
                        Ok(_) => {}
                        Err(e) => warn!("bad media from gateway: {e}"),
                    },
                    Message::Close(_) => break Ok(()),
                    _ => {}
                }
            }
            samples = mic.recv(), if mic.source.is_some() => {
                let Some(samples) = samples else {
                    mic.source = None;
                    watch.mic(0.0);
                    continue;
                };
                if let Some(epoch) = media.active() {
                    let msg = mic.packet(samples, clock, watch.as_ref());
                    // A backed-up socket must not stall local stop or pause handling.
                    if let Err(mpsc::error::TrySendError::Closed(_)) =
                        ctl_tx.try_send(Outbound::During(epoch, msg))
                    {
                        break Ok(());
                    }
                }
            }
            Some((req_id,result)) = tool_rx.recv() => {
                if requests.finish(&req_id) && !send_ctl(ClientMsg::WorkspaceResult{req_id,result}).await { break Ok(()); }
            }
            r = res_rx.recv() => {
                if let Some(r) = r {
                    if hint.force.load(Ordering::SeqCst) {
                        capture.handle.thread().unpark();
                    }
                    if !send_ctl(ClientMsg::ActionResult(r)).await { break Ok(()); }
                }
            }
            u = user.recv() => {
                // A tracked draft has the same input, stop and media-epoch
                // rules as ordinary text. Only the gateway can acknowledge it.
                let (u, receipt) = match u {
                    Some(UserInput::Submit { text, receipt }) =>
                        (Some(UserInput::Text(text)), Some(receipt)),
                    other => (other, None),
                };
                let u = match u {
                    Some(UserInput::Text(text)) if budget_paused && kotodama_proto::stop_request(&text) => Some(UserInput::Stop),
                    other => other,
                };
                match u {
                    Some(UserInput::ContinueBudget) => {
                        if budget_paused && !resume_requested {
                            resume_requested = send_ctl(ClientMsg::ContinueBudget).await;
                        }
                    }
                    Some(UserInput::Listen(true) | UserInput::Text(_) | UserInput::Confirm { .. }
                        | UserInput::WorkspaceReply { .. }) if budget_paused => continue,
                    Some(UserInput::WorkspaceReply{number,approved})=>requests.answer(number,approved),
                    Some(UserInput::Text(text)) => {
                        // Cosmetic controls still need delivery, but must not cancel
                        // a pending tool or rearm a stopped or muted turn.
                        if !cosmetic_control(&text) {
                            requests.cancel();
                            muted_turn = false;
                            show_after_cancel = takeover.awaiting_cancel();
                            if !show_after_cancel {
                                watch.sent();
                            }
                            if std::mem::take(&mut notify_after_local_stop) && receipt.is_none() {
                                watch.text_after_stop();
                            }
                            takeover.addressed(true);
                            takeover.turn(true, clock.now_us());
                        }
                        if !send_ctl(ClientMsg::UserText { text, ts_us: clock.now_us(), receipt }).await {
                            break Ok(());
                        }
                    }
                    Some(UserInput::Submit { .. }) => unreachable!("normalized above"),
                    Some(UserInput::Confirm { action_id, approved }) => {
                        // Both the island and stdin feed this queue.
                        if !pending.settle(&action_id) {
                            continue;
                        }
                        watch.answered(&action_id);
                        takeover.answered(clock.now_us());
                        send_ctl(ClientMsg::ConfirmReply { action_id, approved }).await;
                    }
                    Some(UserInput::Listen(true)) => {
                        muted_turn = false;
                        mic.listen(true, watch.as_ref());
                    }
                    Some(input @ (UserInput::Listen(false) | UserInput::Stop | UserInput::IslandStop { .. })) => {
                        let mute = matches!(input, UserInput::Listen(false) | UserInput::IslandStop { muted: true });
                        show_after_cancel = false;
                        if matches!(input, UserInput::IslandStop { .. }) {
                            notify_after_local_stop = true;
                            watch.island_stop(mute);
                        }
                        if mute {
                            muted_turn = true;
                            mic.listen(false, watch.as_ref());
                        }
                        let reason = mute.then_some(STOP_MUTED);
                        takeover.stopping(reason.unwrap_or("user_stop"));
                        executor.cancel_all();
                        dismiss();
                        requests.cancel();
                        takeover.turn(false, clock.now_us());
                        voice.hush();
                        if !send_ctl(ClientMsg::Stop { ts_us: clock.now_us(), reason: reason.map(String::from) }).await {
                            break Ok(());
                        }
                    }
                    Some(UserInput::Quit) | None => break Ok(()),
                }
            }
            Some(trip) = trip_rx.recv() => {
                if let Some(t) = &takeovers { let _ = t.send(trip); }
                if trip == Trip::Once {
                    watch.spared();
                    continue;
                }
                warn!(?trip, "user took over: actions stopped");
                takeover.turn(false, clock.now_us());
                requests.cancel();
                dismiss();
                watch.tripped(trip);
                notify_after_local_stop = true;
                show_after_cancel = false;
                voice.hush();
                if !send_ctl(ClientMsg::Stop { ts_us: clock.now_us(), reason: Some(PHYSICAL_TAKEOVER.into()) }).await {
                    break Ok(());
                }
            }
            _ = ping.tick() => { send_ctl(ClientMsg::Ping { ts_us: clock.now_us() }).await; }
        }
    };

    dismiss();
    requests.cancel();
    drop(capture);
    executor.cancel_all();
    voice.hush();
    video.close();
    let _ = ctl_tx.send(Outbound::Control(Message::Close(None))).await;
    drop(ctl_tx);
    let _ = tokio::time::timeout(Duration::from_secs(2), writer).await;
    // The process may end now.
    let _ = tokio::time::timeout(Duration::from_secs(2), executor.quit()).await;
    result
}
