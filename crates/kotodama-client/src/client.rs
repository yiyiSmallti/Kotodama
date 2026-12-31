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
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use futures_util::{Sink, SinkExt, Stream, StreamExt};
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
use crate::capture::{MicEvent, MicFrame, MicGate, MicReceiver, MicStatusHandler, ScreenSource};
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
    /// Opt in only when both capture and input are native and live.
    pub inspect_focus: bool,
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
            inspect_focus: false,
            keep_off_pid: Vec::new(),
            gateway_url: "ws://127.0.0.1:7878".into(),
            max_edge: 1280,
            max_pixels: 1280 * 800,
            max_fps: 24.0,
            idle_fps: 2.0,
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
    /// Change capture. Only legacy gateways need a Stop to discard a partial utterance.
    Listen(bool),
    /// Change playback without interrupting capture or the task.
    Speaker(bool),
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
    /// File or synthetic input. Live devices use `live_mic` instead.
    pub audio: Option<mpsc::Receiver<Vec<i16>>>,
    /// A live device can revoke queued frames even while the writer is busy.
    pub live_mic: Option<MicReceiver>,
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
            live_mic: None,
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
    Audio {
        media_epoch: u64,
        mic_epoch: u64,
        msg: Message,
    },
    Resume(u64, Message),
}

// SplitSink can keep one packet in its own slot while waiting for the
// websocket. Put the revocation check *inside* split, at the last point
// before handing the message to the transport, with no intervening await.
struct SessionSocket<S, F> {
    socket: S,
    media: MediaGate,
    mic: MicGate,
    refresh: F,
}

impl<S: Stream + Unpin, F: Unpin> Stream for SessionSocket<S, F> {
    type Item = S::Item;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.socket.poll_next_unpin(cx)
    }
}

impl<S: Sink<Message> + Unpin, F: Fn() + Unpin> Sink<Outbound> for SessionSocket<S, F> {
    type Error = S::Error;

    fn poll_ready(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), S::Error>> {
        self.socket.poll_ready_unpin(cx)
    }

    fn start_send(mut self: Pin<&mut Self>, packet: Outbound) -> Result<(), S::Error> {
        let msg = match packet {
            Outbound::Control(msg) => msg,
            Outbound::Audio {
                media_epoch,
                mic_epoch,
                msg,
            } if self.media.active() == Some(media_epoch) && self.mic.accepts(mic_epoch) => msg,
            Outbound::During(epoch, msg) if self.media.active() == Some(epoch) => msg,
            Outbound::Resume(epoch, msg) if self.media.active() == Some(epoch) => {
                // Video cannot overtake the resume that requests a fresh frame.
                (self.refresh)();
                msg
            }
            _ => return Ok(()),
        };
        self.socket.start_send_unpin(msg)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), S::Error>> {
        self.socket.poll_flush_unpin(cx)
    }

    fn poll_close(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), S::Error>> {
        self.socket.poll_close_unpin(cx)
    }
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
    takeover: Arc<Takeover>,
) {
    let mut sched = FrameScheduler::new(cfg.max_fps, cfg.idle_fps);
    let mut detector = ChangeDetector::new(32, 6);
    let period = sched.poll_interval();
    let mut slow_warned = false;
    let mut slow_frames = 0u32;
    // Always perform the capture, native layout observation and freshness
    // checks. Only reuse encoding after exact RGBA equality in this epoch.
    let mut encoded: Option<(u64, Vec<u8>)> = None;
    let mut refreshed_after = 0;
    let mut active_until = 0;
    while !stop.load(Ordering::Acquire) {
        let Some(epoch) = media.active() else {
            encoded = None;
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
                let changed = media.changed(&raw, &frame, !change.is_static());
                if changed || !media.strict_frame.load(Ordering::Acquire) {
                    encoded = None;
                }
                if changed {
                    hint.mark_any_change();
                }
                if cfg.stale_change_fraction > 0.0 && change.fraction >= cfg.stale_change_fraction {
                    hint.mark_large_change();
                }
                // A resume requires one new capture even on a static screen.
                // A capture already in progress must not consume this request.
                let force =
                    hint.force.swap(false, Ordering::SeqCst) || resume_min > refreshed_after;
                // Stay at the configured rate during work, including model
                // latency and human review. Back off only on a quiet desktop.
                if changed || !change.is_static() || force || takeover.engaged(started_us, false) {
                    active_until = started_us.saturating_add(1_000_000);
                }
                refreshed_after = resume_min;
                let sent = sched
                    .should_send(started_us, !change.is_static(), force)
                    .then(|| hint.reserve(started_us));
                drop(last);
                let video = sent.map(|seq| {
                    // The action boundary must never wait on the window
                    // server. Only a live virtual hand installs this observer.
                    if let Some(observe) = hint.observe_windows.get() {
                        observe(seq);
                    }
                    let size = geometry.stream;
                    let jpeg =
                        if let Some((_, data)) = encoded.as_ref().filter(|(e, _)| *e == epoch) {
                            data.clone()
                        } else {
                            let rgb = frame.to_rgb_scaled(size);
                            let data = {
                                #[cfg(all(target_os = "macos", feature = "native"))]
                                let native = crate::jpeg::encode(
                                    rgb.as_raw(),
                                    size.width,
                                    size.height,
                                    cfg.jpeg_quality,
                                );
                                #[cfg(all(target_os = "macos", feature = "native"))]
                                {
                                    native.unwrap_or_else(|| encode_jpeg(&rgb, cfg.jpeg_quality))
                                }
                                #[cfg(not(all(target_os = "macos", feature = "native")))]
                                {
                                    encode_jpeg(&rgb, cfg.jpeg_quality)
                                }
                            };
                            if media.strict_frame.load(Ordering::Acquire) {
                                encoded = Some((epoch, data.clone()));
                            }
                            data
                        };
                    VideoFrame {
                        seq,
                        ts_us: started_us,
                        width: size.width as u16,
                        height: size.height as u16,
                        jpeg,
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
                encoded = None;
                // We cannot vouch for the last image across a gap, even
                // when the first good image looks exactly like it.
                if media.strict_frame.load(Ordering::Acquire) && media.active() == Some(epoch) {
                    hint.invalidate_strict();
                }
                warn!("screen capture failed: {e}");
            }
        }
        let spent = t0.elapsed();
        // Ignore a startup spike when creating the capture and encoder.
        slow_frames = if spent > period {
            slow_frames.saturating_add(1)
        } else {
            slow_frames.saturating_sub(1)
        };
        if slow_frames >= 3 && !slow_warned {
            warn!("capture+encode takes {spent:?}, above the {period:?} frame period; lower --max-edge or --fps");
            slow_warned = true;
        }
        // Poll fast after input, but don't spin on persistent capture errors.
        let wait = if !failed && hint.force.load(Ordering::Relaxed) {
            Duration::from_millis(5)
        } else if !failed && started_us >= active_until {
            sched.resting_interval(started_us).saturating_sub(spent)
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
        let observed = Arc::new(Mutex::new(Vec::new()));
        let seen = observed.clone();
        let boundary = Arc::downgrade(&hint);
        let _ = hint.observe_windows.set(Box::new(move |seq| {
            assert!(boundary.upgrade().unwrap().finished_us.try_lock().is_ok());
            seen.lock().unwrap().push(seq);
        }));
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
            Arc::new(Takeover::connected(false)),
        );
        let ((_, frame), _) = video.try_take().unwrap();
        assert_eq!(frame.seq, u32::from(strict));
        assert_eq!(
            *observed.lock().unwrap(),
            (0..=frame.seq).collect::<Vec<_>>()
        );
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

// AudioOut has no turn id. Once a reply is cut, late packets from it
// must not be played on the replacement (possibly public) speaker.
#[derive(Clone, Copy, PartialEq)]
enum Speech {
    Idle,
    Receiving,
    Interrupted,
}

/// The model's voice, and until when it can be heard.
struct Voice {
    player: Option<Player>,
    routes: Option<tokio::sync::watch::Receiver<bool>>,
    /// User preference survives device loss and replacement.
    enabled: bool,
    generation: u64,
    speech: Speech,
    takeover: Arc<Takeover>,
    until_us: u64,
    warned: bool,
}

impl Voice {
    fn new(player: Option<Player>, takeover: Arc<Takeover>) -> Self {
        let routes = player.as_ref().map(Player::route_changes);
        let generation = player.as_ref().map_or(0, Player::generation);
        Self {
            player,
            routes,
            enabled: true,
            generation,
            speech: Speech::Idle,
            takeover,
            until_us: 0,
            warned: false,
        }
    }

    fn available(&self) -> bool {
        self.routes.as_ref().is_some_and(|rx| *rx.borrow())
    }

    fn report(&self, available: bool, watch: &dyn Watch) -> bool {
        let on = self.enabled && available;
        watch.speaker(available, on);
        on
    }

    fn speaker(&mut self, on: bool, welcomed: bool, watch: &dyn Watch) -> Option<bool> {
        if self.enabled == on || self.player.is_none() || (on && !self.available()) {
            self.report(self.available(), watch);
            return None;
        }
        self.enabled = on;
        if !on {
            if let Some(player) = &mut self.player {
                player.silence();
            }
            self.speech = Speech::Interrupted;
            self.clear_deadline();
            watch.voice(0.0, false);
        } else {
            // Loss was already fenced at switch-off. A device replacement
            // during that interval must not cut the first new reply twice.
            self.pending_route(welcomed);
        }
        Some(self.report(self.available(), watch))
    }

    fn sync_route(&mut self) {
        let generation = self.player.as_ref().map_or(0, Player::generation);
        if generation != self.generation {
            // Outlet already discarded old speech. Flushing here could erase
            // the first syllable queued on the replacement before this wake.
            self.generation = generation;
            if self.speech == Speech::Receiving {
                self.speech = Speech::Interrupted;
            }
            self.clear_deadline();
            self.warned = false;
        }
    }

    async fn route_changed(&mut self) -> bool {
        let Some(routes) = &mut self.routes else {
            return std::future::pending().await;
        };
        let available = if routes.changed().await.is_ok() {
            *routes.borrow_and_update()
        } else {
            self.routes = None;
            false
        };
        self.sync_route();
        available
    }

    fn pending_route(&mut self, welcomed: bool) -> Option<bool> {
        // A typed request can arrive before Welcome. Leave the loss pending
        // so the gateway can fence that request's audio after negotiation.
        if !welcomed {
            return None;
        }
        let routes = self.routes.as_mut()?;
        if !routes.has_changed().unwrap_or(false) {
            return None;
        }
        let available = *routes.borrow_and_update();
        self.sync_route();
        Some(available)
    }

    fn begin_turn(&mut self) {
        self.speech = if self.enabled {
            Speech::Receiving
        } else {
            Speech::Interrupted
        };
    }

    fn say(&mut self, routes: &AudioRoutes, a: &AudioChunk, now_us: u64) {
        // Only a consumed device notification advances self.generation.
        // Before that wake, push_on rejects the replacement. Afterwards
        // every outstanding loss must be acknowledged in wire order.
        if !self.enabled || !routes.can_play() || self.speech == Speech::Interrupted {
            return;
        }
        self.speech = Speech::Receiving;
        if self
            .player
            .as_mut()
            .is_some_and(|p| p.push_on(a, self.generation))
        {
            self.until_us = self.until_us.max(now_us).saturating_add(a.duration_us());
            self.takeover.talks_until(self.until_us);
        } else if !std::mem::replace(&mut self.warned, true) {
            warn!("the model is talking, but there is no loudspeaker to play it on");
        }
        if self
            .player
            .as_ref()
            .is_some_and(|p| p.generation() != self.generation)
        {
            self.clear_deadline();
        }
    }

    fn turn_ended(&mut self) {
        // A normal completion may still have audible queued samples.
        self.speech = Speech::Idle;
    }

    fn hush(&mut self) {
        if let Some(p) = &mut self.player {
            p.flush();
        }
        self.clear_deadline();
    }

    fn clear_deadline(&mut self) {
        self.until_us = 0;
        self.takeover.talks_until(0);
    }
}

/// Keep source consumption and listening changes on the session loop so that
/// samples cannot race a mute or survive a pause in a separate sending task.
struct Microphone {
    source: Option<mpsc::Receiver<Vec<i16>>>,
    live: Option<MicReceiver>,
    status: Option<MicStatusHandler>,
    gate: MicGate,
    muted: bool,
    seq: u32,
    ts: Option<u64>,
    meter: Meter,
    floats: Vec<f32>,
}

impl Microphone {
    fn new(source: Option<mpsc::Receiver<Vec<i16>>>, mut live: Option<MicReceiver>) -> Self {
        let gate = live.as_ref().map(|rx| rx.gate.clone()).unwrap_or_default();
        let status = live.as_mut().and_then(|rx| rx.status.take());
        Self {
            source,
            live,
            status,
            gate,
            muted: false,
            seq: 0,
            ts: None,
            meter: Meter::mic(),
            floats: Vec::new(),
        }
    }

    async fn recv(&mut self, welcomed: bool) -> Option<MicEvent> {
        if let Some(rx) = &mut self.live {
            // Keep both the channel and its unseen route notifications until
            // negotiation completes. On entry rx.recv polls route before PCM
            // and rejects frames from retired devices or a previous mute.
            if !welcomed {
                return std::future::pending().await;
            }
            return rx.recv().await;
        }
        let samples = self.source.as_mut()?.recv().await?;
        Some(MicEvent::Frame(MicFrame {
            epoch: self.gate.epoch(),
            samples,
        }))
    }

    fn listen(&mut self, on: bool, watch: &dyn Watch) -> bool {
        if !self.gate.mute(!on) {
            return false;
        }
        if on && self.muted {
            // Never replay a backlog captured before the user opted back in.
            if let Some(source) = &mut self.source {
                for _ in 0..source.len() {
                    let _ = source.try_recv();
                }
            }
        }
        self.muted = !on;
        self.report(watch);
        true
    }

    fn available(&self) -> bool {
        self.source.is_some() || (self.live.is_some() && self.gate.available())
    }

    fn snapshot_route(&mut self) -> Option<bool> {
        self.live
            .as_mut()
            .map(MicReceiver::initial_route)
            .or_else(|| self.source.is_some().then_some(true))
    }

    fn report(&self, watch: &dyn Watch) {
        let available = self.available();
        let on = available && !self.muted;
        if let Some(report) = &self.status {
            report(available, on);
        } else {
            watch.microphone(available, on);
        }
    }

    fn reset_timeline(&mut self, watch: &dyn Watch) {
        self.ts = None;
        self.meter = Meter::mic();
        watch.mic(0.0);
    }

    fn pause(&mut self, watch: &dyn Watch) {
        if !self.muted {
            self.listen(false, watch);
        }
        self.reset_timeline(watch);
    }

    fn changed_route(&mut self, voice: &mut Voice, watch: &dyn Watch) {
        self.reset_timeline(watch);
        if let Some(player) = &mut voice.player {
            player.reset_echo();
        }
        self.report(watch);
    }

    // Only legacy gateways need the muted timeline padded with silence.
    // Negotiated mute and budget pause discard samples before encoding.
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
        self.seq = self.seq.wrapping_add(1);
        Message::Binary(MediaPacket::AudioIn(chunk).encode().into())
    }
}

// A device change never requests a session-wide Stop. Send the loss before
// recovery even if watch coalesced a close/open into a single wakeup.
#[derive(Default)]
struct AudioRoutes {
    welcomed: bool,
    negotiated: bool,
    output_acks: usize,
    input: Option<bool>,
    output: Option<bool>,
}

impl AudioRoutes {
    fn welcome(&mut self, accepted: bool) -> Option<ClientMsg> {
        if self.welcomed {
            return None;
        }
        self.welcomed = true;
        self.negotiated = accepted && (self.input.is_some() || self.output.is_some());
        let input = self.input.filter(|up| !up);
        let output = self.output.filter(|up| !up);
        if self.negotiated && (input.is_some() || output.is_some()) {
            self.output_acks += usize::from(output.is_some());
            Some(ClientMsg::AudioRoute { input, output })
        } else {
            None
        }
    }

    fn acknowledge_output(&mut self) {
        // Unsolicited or duplicate acknowledgements never buy future credit.
        self.output_acks = self.output_acks.saturating_sub(1);
    }

    fn can_play(&self) -> bool {
        self.welcomed && self.output_acks == 0 && self.output != Some(false)
    }

    // A repeated user command is idempotent. Only a device wake can mean
    // that true -> true actually represents a replacement.
    fn set_input(&mut self, up: bool) -> Option<ClientMsg> {
        if self.input? == up {
            return None;
        }
        self.input(up).next()
    }

    fn input(&mut self, up: bool) -> impl Iterator<Item = ClientMsg> {
        let was_up = self.input.replace(up) == Some(true);
        Self::edges(self.negotiated, was_up, up).map(|state| ClientMsg::AudioRoute {
            input: Some(state),
            output: None,
        })
    }

    fn output(&mut self, up: bool) -> impl Iterator<Item = ClientMsg> {
        let was_up = self.output.replace(up) == Some(true);
        if self.negotiated && was_up {
            self.output_acks += 1;
        }
        Self::edges(self.negotiated, was_up, up).map(|state| ClientMsg::AudioRoute {
            input: None,
            output: Some(state),
        })
    }

    fn edges(enabled: bool, was_up: bool, up: bool) -> impl Iterator<Item = bool> {
        [
            (enabled && was_up).then_some(false),
            (enabled && up).then_some(true),
        ]
        .into_iter()
        .flatten()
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
        live_mic,
        player,
        mut user,
        pending,
        events,
        takeover_probe,
        takeovers,
        watch,
    } = io;
    anyhow::ensure!(
        audio.is_none() || live_mic.is_none(),
        "choose one audio source"
    );
    let has_audio = audio.is_some() || live_mic.is_some();
    let mut mic = Microphone::new(audio, live_mic);
    let takeover = Arc::new(Takeover::connected(cfg.own_pointer));
    let mut voice = Voice::new(player, takeover.clone());
    // Snapshot before any connection await. A replacement while opening
    // the socket must stay pending until the reader receives Welcome.
    let mut routes = AudioRoutes {
        input: mic.snapshot_route(),
        output: voice.routes.as_ref().map(|rx| *rx.borrow()),
        ..Default::default()
    };
    mic.report(watch.as_ref());
    voice.report(routes.output.unwrap_or(false), watch.as_ref());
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
    let inspect_focus = cfg!(all(feature = "native", target_os = "macos"))
        && cfg.inspect_focus
        && cfg.platform.eq_ignore_ascii_case("macos")
        && matches!(request.uri().host(), Some("127.0.0.1" | "[::1]"));
    // No Nagle, with or without TLS: latency matters more than throughput.
    let (mut ws, _) = tokio_tungstenite::connect_async_with_config(request, None, true).await?;

    let hello = ClientMsg::Hello {
        app_lookup: cfg.platform.eq_ignore_ascii_case("macos"),
        audio_routes: has_audio || voice.player.is_some(),
        voice_replies: has_audio && voice.player.is_some(),
        strict_frame: cfg.platform.eq_ignore_ascii_case("macos"),
        protocol: PROTOCOL_VERSION,
        stream: StreamConfig {
            geometry,
            max_fps: cfg.max_fps,
            idle_fps: cfg.idle_fps,
            audio: has_audio.then_some(AudioFormat {
                sample_rate: SAMPLE_RATE,
                channels: 1,
            }),
            platform: cfg.platform.clone(),
        },
        instructions: cfg.instructions.clone(),
    };
    ws.send(Message::Text(serde_json::to_string(&hello)?.into()))
        .await?;

    let mut names = cfg
        .workspace
        .as_ref()
        .map(|w| w.names())
        .unwrap_or_default();
    if inspect_focus {
        names.push("inspect_focus".into());
        names.push("inspect_document".into());
    }
    if !names.is_empty() {
        let tools = ClientMsg::WorkspaceTools { tools: names };
        ws.send(Message::Text(serde_json::to_string(&tools)?.into()))
            .await?;
    }
    let (tool_tx, mut tool_rx) = mpsc::unbounded_channel();
    let mut requests = crate::workspace::Requests::default();
    let clock = SessionClock::start();
    let hint = Arc::new(FrameHint::default());
    let stop = Arc::new(AtomicBool::new(false));

    // Executor.
    let (res_tx, mut res_rx) = mpsc::unbounded_channel();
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
        let takeover = takeover.clone();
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
                capture_loop(
                    screen, geometry, cfg, clock, hint, video, raw, stop, media, takeover,
                )
            })?
    };
    let capture = CaptureThread { handle, stop };
    let crops: Arc<Mutex<VecDeque<CropInfo>>> = Arc::new(Mutex::new(VecDeque::new()));
    let crop_seq = Arc::new(AtomicU32::new(0));

    // Writer: control + audio (ordered), then newest video.
    let (ctl_tx, mut ctl_rx) = mpsc::channel::<Outbound>(512);
    let video_w = video.clone();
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
    let (mut sink, mut stream) = SessionSocket {
        socket: ws,
        media: media.clone(),
        mic: mic.gate.clone(),
        refresh: refresh_for_resume.clone(),
    }
    .split();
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
            let close = matches!(next, Outbound::Control(Message::Close(_)));
            if sink.send(next).await.is_err() || close {
                break;
            }
        }
    });

    let send_ctl = |m: ClientMsg| {
        let ctl = ctl_tx.clone();
        let msg = Message::Text(serde_json::to_string(&m).expect("serializable").into());
        let outgoing = match m {
            ClientMsg::Stop { .. }
            | ClientMsg::AudioRoute { .. }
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
    // Only legacy gateways require a mute to interrupt the current turn.
    // Refuse late tool calls for that Stop until the user addresses us again.
    let mut muted_turn = false;
    let mut notify_after_local_stop = false;
    // Cancel clears the island's thinking/stop affordance. A follow-up
    // already sent over the wire belongs after the final stop receipt.
    let mut show_after_cancel = false;
    let mut ping = tokio::time::interval(Duration::from_secs(5));
    let result: anyhow::Result<()> = 'session: loop {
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
                        if matches!(m, GatewayMsg::AudioRouteAck) {
                            // Always consume this fence, even while paused, muted
                            // or waiting for a completely separate Stop receipt.
                            routes.acknowledge_output();
                            continue;
                        }
                        if let GatewayMsg::Welcome { audio_routes, .. } = &m {
                            if let Some(initial) = routes.welcome(*audio_routes) {
                                if !send_ctl(initial).await { break Ok(()); }
                            }
                            if let Some(available) = voice.pending_route(routes.welcomed) {
                                for notice in routes.output(voice.report(available, watch.as_ref())) {
                                    if !send_ctl(notice).await { break 'session Ok(()); }
                                }
                            }
                        }
                        // A visible target moved while its location was being
                        // spoken. Discard only the old sound, preserving the
                        // overlay, takeover state, and any independent work.
                        if matches!(&m, GatewayMsg::Cancel { action_ids, reason }
                            if action_ids.is_empty() && reason == kotodama_proto::collaboration::STALE_NARRATION) {
                            voice.hush();
                            continue;
                        }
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
                                requests.cancel(); hint.forget_document();
                                executor.cancel_all();
                                takeover.turn(false, clock.now_us());
                                voice.hush();
                                mic.pause(watch.as_ref());
                                if let Some(notice) = routes.set_input(false) {
                                    if !send_ctl(notice).await { break Ok(()); }
                                }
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
                                voice.turn_ended();
                                requests.cancel(); hint.forget_document();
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
                                if matches!(m, GatewayMsg::Vad { speaking: false, .. }) {
                                    voice.begin_turn();
                                }
                                takeover.turn(true, clock.now_us());
                            }
                            GatewayMsg::Vad { speaking: true, .. } => {
                                takeover.addressed(false);
                                capture.handle.thread().unpark();
                            }
                            GatewayMsg::UserTranscript { text, is_final: true }
                                if !budget_paused && !muted_turn && (routes.negotiated || !mic.muted)
                                    && !takeover.awaiting_cancel() && kotodama_proto::resume_request(text) => {
                                refresh_for_resume();
                            }
                            _ => {}
                        }
                        // Submitting can immediately report work and a result.
                        let mut stop_acknowledged = false;
                        if matches!(m, GatewayMsg::Action { .. }) {
                            watch.told(&m);
                        }
                        match &m {
                            GatewayMsg::WorkspaceCall { req_id, name, args, .. } => {
                                if !muted_turn && inspect_focus && name == "inspect_document"
                                    && media.strict_frame.load(Ordering::Acquire)
                                    && args.as_object().is_some_and(|obj|obj.is_empty() || obj.len()==1 && args["name"].as_str().is_some_and(|n|!n.is_empty() && n.len()<=255 && !n.contains(['/', ':']) && !n.contains(char::is_control)))
                                    && requests.document(req_id.clone(), cfg.keep_off_pid.clone(), hint.clone(),args["name"].as_str().map(str::to_owned), tool_tx.clone()) {
                                    continue;
                                }
                                if !muted_turn && inspect_focus && name == "inspect_focus"
                                    && media.strict_frame.load(Ordering::Acquire)
                                    && args.as_object().is_some_and(|obj|obj.is_empty())
                                    && requests.inspect(req_id.clone(),cfg.keep_off_pid.clone(),tool_tx.clone()) {
                                    continue;
                                }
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
                                    stop_acknowledged = takeover.acknowledged(reason);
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
                            if action_ids.is_empty() && (show_after_cancel && stop_acknowledged || reason == "new_user_text")
                                && !budget_paused && !muted_turn && !takeover.awaiting_cancel() {
                                show_after_cancel = false;
                                watch.sent();
                                takeover.turn(true, clock.now_us());
                            }
                        }
                        let _ = events.send(m);
                    }
                    Message::Binary(b) if routes.can_play() && !budget_paused && (routes.negotiated || !mic.muted) && !muted_turn && !takeover.awaiting_cancel() => match MediaPacket::decode(&b) {
                        Ok(MediaPacket::AudioOut(a)) => voice.say(&routes, &a, clock.now_us()),
                        Ok(_) => {}
                        Err(e) => warn!("bad media from gateway: {e}"),
                    },
                    Message::Close(_) => break Ok(()),
                    _ => {}
                }
            }
            available = voice.route_changed(), if routes.welcomed => {
                for notice in routes.output(voice.report(available, watch.as_ref())) {
                    if !send_ctl(notice).await { break 'session Ok(()); }
                }
            }
            event = mic.recv(routes.welcomed), if mic.source.is_some() || mic.live.is_some() => {
                let MicFrame { epoch: mic_epoch, mut samples } = match event {
                    Some(MicEvent::Frame(frame)) => frame,
                    transition if mic.live.is_some() => {
                        let available = matches!(transition, Some(MicEvent::Route(true)));
                        mic.changed_route(&mut voice, watch.as_ref());
                        if transition.is_none() {
                            mic.live = None;
                        }
                        for notice in routes.input(available && !mic.muted) {
                            if !send_ctl(notice).await { break 'session Ok(()); }
                        }
                        continue;
                    }
                    _ => {
                        // EOF is an input boundary too. Deliver it after the
                        // final valid file packet, without stopping the task.
                        mic.source = None;
                        watch.mic(0.0);
                        mic.report(watch.as_ref());
                        if let Some(notice) = routes.set_input(false) {
                            if !send_ctl(notice).await { break Ok(()); }
                        }
                        continue;
                    }
                };
                if !mic.gate.accepts(mic_epoch) || (routes.negotiated && mic.muted) { continue; }
                if let Some(epoch) = media.active() {
                    if !mic.muted {
                        if let Some(player) = &mut voice.player {
                            player.remove_echo(&mut samples);
                        }
                    }
                    let msg = mic.packet(samples, clock, watch.as_ref());
                    // A backed-up socket must not stall local stop or pause handling.
                    if let Err(mpsc::error::TrySendError::Closed(_)) =
                        ctl_tx.try_send(Outbound::Audio { media_epoch: epoch, mic_epoch, msg })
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
                            // A replacement and a new request may be ready together.
                            // Tell the gateway about the outlet before the next turn.
                            if let Some(available) = voice.pending_route(routes.welcomed) {
                                for notice in routes.output(voice.report(available, watch.as_ref())) {
                                    if !send_ctl(notice).await { break 'session Ok(()); }
                                }
                            }
                            voice.begin_turn();
                            requests.cancel(); hint.forget_document();
                            muted_turn = false;
                            show_after_cancel = takeover.awaiting_cancel();
                            if !show_after_cancel {
                                watch.sent();
                            }
                            if std::mem::take(&mut notify_after_local_stop) && receipt.is_none() {
                                watch.text_after_stop();
                            }
                            takeover.submitted(clock.now_us());
                            takeover.turn(true, clock.now_us());
                            // A capture begun while entering the command cannot
                            // establish a post-submission handoff.
                            if media.strict_frame.load(Ordering::Acquire) {
                                refresh_for_resume();
                            } else {
                                capture.handle.thread().unpark();
                            }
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
                    Some(UserInput::Speaker(on)) => {
                        if let Some(up) = voice.speaker(on, routes.welcomed, watch.as_ref()) {
                            for notice in routes.output(up) {
                                if !send_ctl(notice).await { break 'session Ok(()); }
                            }
                        }
                    }
                    Some(UserInput::Listen(true)) => {
                        let was_muted = mic.muted;
                        if !mic.listen(true, watch.as_ref()) {
                            mic.report(watch.as_ref());
                            continue;
                        }
                        if was_muted {
                            if let Some(player) = &mut voice.player {
                                player.reset_echo();
                            }
                            if let Some(notice) = routes.set_input(mic.snapshot_route() == Some(true)) {
                                if !send_ctl(notice).await { break Ok(()); }
                            }
                        }
                        muted_turn = false;
                    }
                    Some(input @ (UserInput::Listen(false) | UserInput::Stop | UserInput::IslandStop { .. })) => {
                        let mute = matches!(input, UserInput::Listen(false) | UserInput::IslandStop { muted: true });
                        if mute {
                            // Revoke capture and queued PCM before any await.
                            mic.listen(false, watch.as_ref());
                            let notice = routes.set_input(false);
                            if routes.negotiated {
                                mic.reset_timeline(watch.as_ref());
                                if let Some(notice) = notice {
                                    if !send_ctl(notice).await { break Ok(()); }
                                }
                                continue;
                            }
                            muted_turn = true;
                        }
                        show_after_cancel = false;
                        let reason = mute.then_some(STOP_MUTED);
                        takeover.stopping(reason.unwrap_or("user_stop"));
                        executor.cancel_all();
                        dismiss();
                        requests.cancel(); hint.forget_document();
                        takeover.turn(false, clock.now_us());
                        voice.hush();
                        if !send_ctl(ClientMsg::Stop { ts_us: clock.now_us(), reason: reason.map(String::from) }).await {
                            break Ok(());
                        }
                        if mute || matches!(input, UserInput::IslandStop { .. }) {
                            notify_after_local_stop = true;
                            watch.island_stop(mute);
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
                requests.cancel(); hint.forget_document();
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

    mic.gate.mute(true);
    dismiss();
    requests.cancel();
    hint.forget_document();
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

#[cfg(test)]
mod audio_tests {
    use super::*;
    use crate::audio::CHUNK_SAMPLES;
    use crate::capture::microphone_channel;
    use crate::playback::pair;
    use futures_util::FutureExt;
    use std::future::Future;
    use std::task::Waker;

    // The first readiness check stalls. A test can revoke the frame before
    // polling again without involving a runtime, network or sleep.
    #[derive(Default)]
    struct SlowSink {
        ready: bool,
        sent: usize,
    }

    impl Stream for SlowSink {
        type Item = Message;

        fn poll_next(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Option<Message>> {
            Poll::Pending
        }
    }

    impl Sink<Message> for SlowSink {
        type Error = ();

        fn poll_ready(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), ()>> {
            if self.ready {
                Poll::Ready(Ok(()))
            } else {
                self.ready = true;
                cx.waker().wake_by_ref();
                Poll::Pending
            }
        }

        fn start_send(mut self: Pin<&mut Self>, _: Message) -> Result<(), ()> {
            self.sent += 1;
            Ok(())
        }

        fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Result<(), ()>> {
            Poll::Ready(Ok(()))
        }

        fn poll_close(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), ()>> {
            self.poll_flush(cx)
        }
    }

    #[test]
    fn writer_rechecks_mute_replacement_and_budget_after_a_blocked_sink() {
        let mut cx = Context::from_waker(Waker::noop());
        for change in ["mute", "replacement", "pause", "unchanged"] {
            let media = MediaGate::default();
            let (tx, rx) = microphone_channel(1);
            tx.opened();
            let epoch = tx.epoch();
            let (mut sink, stream) = SessionSocket {
                socket: SlowSink::default(),
                media: media.clone(),
                mic: rx.gate.clone(),
                refresh: || {},
            }
            .split();
            {
                let mut send = std::pin::pin!(sink.send(Outbound::Audio {
                    media_epoch: 0,
                    mic_epoch: epoch,
                    msg: Message::Binary(vec![7].into()),
                }));
                assert!(send.as_mut().poll(&mut cx).is_pending());
                match change {
                    "mute" => {
                        rx.gate.mute(true);
                        rx.gate.mute(false);
                        assert_eq!(media.active(), Some(0));
                    }
                    "replacement" => {
                        tx.closed();
                        tx.opened();
                    }
                    "pause" => {
                        media.transition();
                        media.transition();
                    }
                    _ => {}
                }
                assert_eq!(send.as_mut().poll(&mut cx), Poll::Ready(Ok(())));
            }
            let socket = sink.reunite(stream).ok().unwrap().socket;
            assert_eq!(socket.sent, usize::from(change == "unchanged"), "{change}");
        }
    }

    #[test]
    fn route_negotiation_and_coalesced_replacements_preserve_both_boundaries() {
        let mut legacy = AudioRoutes {
            input: Some(true),
            output: Some(true),
            ..Default::default()
        };
        assert_eq!(legacy.welcome(false), None);
        assert_eq!(legacy.input(false).count(), 0);
        assert_eq!(legacy.output(true).count(), 0);
        assert!(legacy.can_play());
        assert_eq!(legacy.welcome(true), None);
        assert!(!legacy.negotiated);

        let mut routes = AudioRoutes {
            input: Some(true),
            output: Some(true),
            ..Default::default()
        };
        assert_eq!(routes.input(false).count(), 0);
        assert_eq!(routes.output(false).count(), 0);
        assert_eq!(
            routes.welcome(true),
            Some(ClientMsg::AudioRoute {
                input: Some(false),
                output: Some(false)
            })
        );
        let input = |up| ClientMsg::AudioRoute {
            input: Some(up),
            output: None,
        };
        let output = |up| ClientMsg::AudioRoute {
            input: None,
            output: Some(up),
        };
        assert!(routes.input(true).eq([input(true)]));
        assert!(routes.output(true).eq([output(true)]));
        assert!(!routes.can_play());
        routes.acknowledge_output();
        assert!(routes.can_play());
        assert!(routes.input(true).eq([input(false), input(true)]));
        assert!(routes.output(true).eq([output(false), output(true)]));
        assert!(routes.input(false).eq([input(false)]));
        assert_eq!(routes.input(false).count(), 0);
        assert!(routes.output(false).eq([output(false)]));
        let mut absent = AudioRoutes::default();
        assert_eq!(absent.welcome(true), None);
        assert!(!absent.negotiated);
    }

    #[test]
    fn only_live_input_waits_for_welcome_and_keeps_the_pending_route_boundary() {
        let (raw, file) = mpsc::channel(1);
        raw.try_send(vec![1]).unwrap();
        let mut file = Microphone::new(Some(file), None);
        assert!(matches!(
            file.recv(false).now_or_never(),
            Some(Some(MicEvent::Frame(_)))
        ));

        let (tx, mut rx) = microphone_channel(4);
        tx.opened();
        let mut routes = AudioRoutes {
            input: Some(rx.initial_route()),
            ..Default::default()
        };
        let mut mic = Microphone::new(None, Some(rx));
        let first = tx.epoch();
        tx.send(first, vec![111]);
        assert!(mic.recv(routes.welcomed).now_or_never().is_none());
        tx.closed();
        tx.opened();
        tx.send(first, vec![222]);
        tx.send(tx.epoch(), vec![333]);
        assert!(mic.recv(routes.welcomed).now_or_never().is_none());
        assert!(routes.welcome(true).is_none());
        let Some(Some(MicEvent::Route(up))) = mic.recv(routes.welcomed).now_or_never() else {
            panic!("route lost before welcome");
        };
        assert!(routes.input(up).eq([
            ClientMsg::AudioRoute {
                input: Some(false),
                output: None
            },
            ClientMsg::AudioRoute {
                input: Some(true),
                output: None
            },
        ]));
        let Some(Some(MicEvent::Frame(frame))) = mic.recv(routes.welcomed).now_or_never() else {
            panic!("missing first valid frame");
        };
        assert_eq!(frame.samples, [333]);
        assert_eq!(frame.epoch, tx.epoch());
        assert!(mic.recv(routes.welcomed).now_or_never().is_none());
    }

    fn ready_output() -> AudioRoutes {
        let mut routes = AudioRoutes {
            output: Some(true),
            ..Default::default()
        };
        assert!(routes.welcome(true).is_none());
        routes
    }

    #[test]
    fn text_during_handshake_cannot_consume_a_pending_speaker_replacement() {
        let (player, mut outlet) = pair();
        outlet.open(SAMPLE_RATE);
        let mut voice = Voice::new(Some(player), Arc::default());
        let mut routes = AudioRoutes {
            output: voice.routes.as_ref().map(|rx| *rx.borrow()),
            ..Default::default()
        };
        outlet.close();
        outlet.open(SAMPLE_RATE);
        assert!(voice.pending_route(routes.welcomed).is_none());
        voice.begin_turn();
        assert!(routes.welcome(true).is_none());
        let up = voice.pending_route(routes.welcomed).unwrap();
        assert!(routes.output(up).eq([false, true].map(|connected| {
            ClientMsg::AudioRoute {
                input: None,
                output: Some(connected),
            }
        })));
        assert!(!routes.can_play());
        voice.begin_turn();
        voice.say(&routes, &speech(), 400);
        assert_eq!(voice.until_us, 0);
        routes.acknowledge_output();
        assert!(routes.can_play());
    }

    #[test]
    fn lost_input_resets_meter_clock_and_echo_without_hushing_or_unmuting() {
        let (tx, mut rx) = microphone_channel(4);
        let status = Arc::new(Mutex::new(Vec::new()));
        let received = status.clone();
        tx.opened();
        rx.on_status(move |there, on| received.lock().unwrap().push((there, on)));
        assert!(rx.initial_route());
        let mut mic = Microphone::new(None, Some(rx));
        let (player, mut outlet) = pair();
        outlet.open(SAMPLE_RATE);
        let mut voice = Voice::new(Some(player), Arc::default());
        voice.say(&ready_output(), &speech(), 123);
        let mut out = vec![0.; CHUNK_SAMPLES];
        assert!(outlet.pull(&mut out).1);
        let mut echo: Vec<_> = out.iter().map(|s| (s * 16000.).round() as i16).collect();
        let original = echo.clone();
        voice.player.as_mut().unwrap().remove_echo(&mut echo);
        assert_ne!(echo, original);
        let _ = mic.packet(vec![123; CHUNK_SAMPLES], SessionClock::start(), &Unwatched);
        assert!(mic.ts.is_some());
        tx.closed();
        mic.changed_route(&mut voice, &Unwatched);
        assert!(mic.ts.is_none());
        assert!(voice.until_us > 123);
        let mut fresh = original.clone();
        voice.player.as_mut().unwrap().remove_echo(&mut fresh);
        assert_eq!(fresh, original);
        assert!(outlet.pull(&mut out).1);
        mic.pause(&Unwatched);
        assert!(!mic.listen(true, &Unwatched));
        assert!(mic.muted);
        tx.opened();
        mic.changed_route(&mut voice, &Unwatched);
        assert_eq!(tx.epoch() & 1, 1);
        mic.listen(true, &Unwatched);
        assert_eq!(
            *status.lock().unwrap(),
            [
                (true, true),
                (false, false),
                (false, false),
                (true, false),
                (true, true)
            ]
        );
    }

    fn speech() -> AudioChunk {
        AudioChunk {
            seq: 0,
            ts_us: 0,
            sample_rate: SAMPLE_RATE,
            channels: 1,
            samples: (0..CHUNK_SAMPLES * 8)
                .map(|i| ((i as f32 * 0.127).sin() * 16000.).round() as i16)
                .collect(),
        }
    }

    #[test]
    fn speaker_change_blocks_the_old_reply_and_only_releases_its_deadline() {
        let (player, mut outlet) = pair();
        outlet.open(SAMPLE_RATE);
        let takeover = Arc::new(Takeover::connected(false));
        let mut voice = Voice::new(Some(player), takeover.clone());
        let a = speech();
        let mut routes = ready_output();
        voice.say(&routes, &a, 100);
        assert!(takeover.engaged(200, false));
        outlet.close();
        assert_eq!(voice.route_changed().now_or_never(), Some(false));
        assert_eq!(routes.output(false).count(), 1);
        assert!(!takeover.engaged(200, false));
        takeover.turn(true, 250);
        outlet.open(SAMPLE_RATE);
        // An in-flight packet arrives before the session handles recovery.
        voice.say(&routes, &a, 300);
        let mut output = [1.; CHUNK_SAMPLES];
        assert_eq!(outlet.pull(&mut output), (0., false));
        assert!(output.iter().all(|&s| s == 0.));
        assert!(takeover.engaged(350, false));
        takeover.turn(false, 400);
        assert!(!takeover.engaged(450, false));
        assert_eq!(voice.route_changed().now_or_never(), Some(true));
        assert_eq!(routes.output(true).count(), 1);
        routes.acknowledge_output();
        voice.say(&routes, &a, 480);
        assert_eq!(voice.until_us, 0, "interrupted answer cannot restart");
        voice.turn_ended();
        voice.say(&routes, &a, 500);
        assert_eq!(voice.until_us, 500 + a.duration_us());
        assert!(takeover.engaged(600, false));
        assert!(outlet.pull(&mut output).1);
        assert!(output.iter().any(|&s| s.abs() > 0.1));
        voice.hush();
        assert!(!takeover.engaged(700, false));
    }

    #[test]
    fn each_loss_needs_an_ack_even_after_a_typed_turn_or_delayed_vad() {
        let (player, mut outlet) = pair();
        outlet.open(SAMPLE_RATE);
        let mut voice = Voice::new(Some(player), Arc::default());
        let mut routes = ready_output();
        routes.acknowledge_output();
        let a = speech();
        let mut out = [0.; CHUNK_SAMPLES];
        for _ in 0..2 {
            outlet.close();
            outlet.open(SAMPLE_RATE);
            // Old audio may race ahead of the device notification itself.
            voice.begin_turn();
            voice.say(&routes, &a, 100);
            assert_eq!(outlet.pull(&mut out), (0., false));
            let up = voice.pending_route(routes.welcomed).unwrap();
            assert_eq!(routes.output(up).count(), 2);
            voice.begin_turn();
            voice.say(&routes, &a, 200);
            assert_eq!(outlet.pull(&mut out), (0., false));
        }
        assert_eq!(routes.output_acks, 2);
        routes.acknowledge_output();
        voice.turn_ended();
        voice.begin_turn();
        voice.say(&routes, &a, 300);
        assert_eq!(outlet.pull(&mut out), (0., false));
        assert_eq!(voice.until_us, 0);
        routes.acknowledge_output();
        voice.say(&routes, &a, 400);
        assert!(outlet.pull(&mut out).1);
        assert_eq!(voice.until_us, 400 + a.duration_us());
    }
}
