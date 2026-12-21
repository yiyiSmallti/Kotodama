//! The realtime client loop.
//!
//! ```text
//!  capture thread ─(latest-only)─┐
//!  mic / file audio ─────────────┼─▶ writer ─▶ gateway
//!  control (results, text, …) ───┘
//!  gateway ─▶ reader ─┬ action  ─▶ executor thread ─▶ result ─▶ control
//!                     ├ cancel  ─▶ executor.cancel_all()
//!                     ├ request_crop ─▶ 1:1 crop of the newest raw frame ─▶ control
//!                     └ confirm/text/vad ─▶ UI events
//! ```

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use futures_util::{SinkExt, StreamExt};
use kotodama_media::{
    encode_jpeg, ChangeDetector, FrameScheduler, LatestSlot, RawFrame, SessionClock,
};
use kotodama_proto::{
    fit_stream_size, ActionResult, ActionStatus, AudioChunk, AudioFormat, ClientMsg, CropInfo,
    GatewayMsg, MediaPacket, Rect, Size, StreamConfig, StreamGeometry, VideoFrame,
    PROTOCOL_VERSION,
};
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message;
use tracing::{debug, info, warn};

use crate::audio::{CHUNK_MS, SAMPLE_RATE};
use crate::capture::ScreenSource;
use crate::executor::{Executor, FrameHint};
use crate::input::InputDriver;
use crate::takeover::{spawn_poller, ProbeFactory, Takeover, TakeoverConfig, Trip};

#[derive(Clone, Debug)]
pub struct ClientConfig {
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
    /// Kill-switch tuning (used when [`ClientIo::takeover_probe`] is set).
    pub takeover: TakeoverConfig,
    pub instructions: Option<String>,
    pub platform: String,
}

impl Default for ClientConfig {
    fn default() -> Self {
        Self {
            gateway_url: "ws://127.0.0.1:7878".into(),
            max_edge: 1280,
            max_pixels: 1280 * 800,
            max_fps: 8.0,
            idle_fps: 1.0,
            jpeg_quality: 70,
            stale_change_fraction: 0.3,
            crop_max_edge: 1280,
            crop_jpeg_quality: 90,
            takeover: TakeoverConfig::default(),
            instructions: None,
            platform: std::env::consts::OS.into(),
        }
    }
}

/// Input from the local user (keyboard UI, tests).
#[derive(Clone, Debug, PartialEq)]
pub enum UserInput {
    Text(String),
    Confirm { action_id: String, approved: bool },
    Stop,
    Quit,
}

pub type DriverFactory = Box<dyn FnOnce() -> anyhow::Result<Box<dyn InputDriver>> + Send>;

pub struct ClientIo {
    pub audio: Option<mpsc::Receiver<Vec<i16>>>,
    pub user: mpsc::Receiver<UserInput>,
    /// Everything the gateway says, for the UI.
    pub events: mpsc::UnboundedSender<GatewayMsg>,
    /// Physical input probe for the local kill switch; `None` disables it.
    pub takeover_probe: Option<ProbeFactory>,
    /// Kill-switch trips (the user grabbed the mouse / pressed Esc), for the UI.
    pub takeovers: Option<mpsc::UnboundedSender<Trip>>,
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

#[allow(clippy::too_many_arguments)]
fn capture_loop(
    mut screen: Box<dyn ScreenSource>,
    geometry: StreamGeometry,
    cfg: ClientConfig,
    clock: SessionClock,
    hint: Arc<FrameHint>,
    out: LatestSlot<VideoFrame>,
    raw: LatestRaw,
    stop: Arc<AtomicBool>,
) {
    let mut sched = FrameScheduler::new(cfg.max_fps, cfg.idle_fps);
    let mut detector = ChangeDetector::new(32, 6);
    let period = sched.poll_interval();
    let mut slow_warned = false;
    while !stop.load(Ordering::Relaxed) {
        let t0 = Instant::now();
        match screen.capture() {
            Ok(frame) => {
                let change = detector.observe(&frame);
                if cfg.stale_change_fraction > 0.0 && change.fraction >= cfg.stale_change_fraction {
                    hint.mark_large_change();
                }
                let force = hint.force.swap(false, Ordering::SeqCst);
                let now = clock.now_us();
                let sent = if sched.should_send(now, !change.is_static(), force) {
                    let rgb = frame.to_rgb_scaled(geometry.stream);
                    let jpeg = encode_jpeg(&rgb, cfg.jpeg_quality);
                    let seq = hint.next_seq.fetch_add(1, Ordering::SeqCst);
                    out.put(VideoFrame {
                        seq,
                        ts_us: now,
                        width: rgb.width() as u16,
                        height: rgb.height() as u16,
                        jpeg,
                    });
                    Some(seq)
                } else {
                    None
                };
                let mut latest = raw.lock().unwrap();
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
                    ts_us: now,
                });
            }
            Err(e) => warn!("screen capture failed: {e}"),
        }
        let spent = t0.elapsed();
        if spent > period && !slow_warned {
            warn!("capture+encode takes {spent:?}, above the {period:?} frame period; lower --max-edge or --fps");
            slow_warned = true;
        }
        // While an action just ran, poll fast so its effect is streamed promptly.
        let wait = if hint.force.load(Ordering::Relaxed) {
            Duration::from_millis(5)
        } else {
            period.saturating_sub(spent)
        };
        std::thread::sleep(wait);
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
        audio,
        mut user,
        events,
        takeover_probe,
        takeovers,
    } = io;
    let screen_size = screen.size();
    let stream_size = fit_stream_size(screen_size, cfg.max_edge, cfg.max_pixels);
    let geometry = StreamGeometry::new(screen_size, stream_size);
    info!(
        "screen {}x{} -> stream {}x{}",
        screen_size.width, screen_size.height, stream_size.width, stream_size.height
    );

    let (ws, _) = tokio_tungstenite::connect_async(&cfg.gateway_url).await?;
    if let tokio_tungstenite::MaybeTlsStream::Plain(s) = ws.get_ref() {
        let _ = s.set_nodelay(true);
    }
    let (mut sink, mut stream) = ws.split();

    let hello = ClientMsg::Hello {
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

    let clock = SessionClock::start();
    let hint = Arc::new(FrameHint::default());
    let stop = Arc::new(AtomicBool::new(false));

    // Executor.
    let (res_tx, mut res_rx) = mpsc::unbounded_channel();
    let takeover = Arc::new(Takeover::default());
    let executor = Executor::spawn(
        make_driver,
        geometry,
        clock,
        hint.clone(),
        takeover.clone(),
        res_tx,
    )?;

    // Kill switch: cancels locally first, tells the gateway afterwards.
    let (trip_tx, mut trip_rx) = mpsc::unbounded_channel::<Trip>();
    if let Some(make_probe) = takeover_probe {
        spawn_poller(
            make_probe,
            cfg.takeover.clone(),
            takeover,
            executor.clone(),
            clock,
            trip_tx,
            stop.clone(),
        )?;
    } else {
        drop(trip_tx);
    }

    // Capture thread.
    let video = LatestSlot::<VideoFrame>::new();
    let raw: LatestRaw = Arc::new(Mutex::new(None));
    {
        let (video, hint, stop, cfg, raw) = (
            video.clone(),
            hint.clone(),
            stop.clone(),
            cfg.clone(),
            raw.clone(),
        );
        std::thread::Builder::new()
            .name("capture".into())
            .spawn(move || capture_loop(screen, geometry, cfg, clock, hint, video, raw, stop))?;
    }
    let crops: Arc<Mutex<VecDeque<CropInfo>>> = Arc::new(Mutex::new(VecDeque::new()));
    let crop_seq = Arc::new(AtomicU32::new(0));

    // Writer: control + audio (ordered), then newest video.
    let (ctl_tx, mut ctl_rx) = mpsc::channel::<Message>(512);
    let video_w = video.clone();
    let writer = tokio::spawn(async move {
        loop {
            let msg = tokio::select! {
                biased;
                m = ctl_rx.recv() => match m { Some(m) => m, None => break },
                v = video_w.take() => match v {
                    Some((f, _)) => Message::Binary(MediaPacket::Video(f).encode().into()),
                    None => break,
                },
            };
            let close = matches!(msg, Message::Close(_));
            if sink.send(msg).await.is_err() || close {
                break;
            }
        }
    });

    // Audio pump.
    if let Some(mut audio) = audio {
        let ctl = ctl_tx.clone();
        tokio::spawn(async move {
            let mut seq = 0u32;
            let mut ts = None::<u64>;
            while let Some(samples) = audio.recv().await {
                // Timestamps advance by sample count, anchored to the clock at the first chunk,
                // so jitter in delivery does not distort the audio timeline.
                let t = *ts.get_or_insert_with(|| clock.now_us());
                let chunk = AudioChunk {
                    seq,
                    ts_us: t,
                    sample_rate: SAMPLE_RATE,
                    channels: 1,
                    samples,
                };
                ts = Some(t + chunk.duration_us().max(CHUNK_MS as u64 * 1000));
                seq += 1;
                if ctl
                    .send(Message::Binary(MediaPacket::AudioIn(chunk).encode().into()))
                    .await
                    .is_err()
                {
                    break;
                }
            }
        });
    }

    let send_ctl = |m: ClientMsg| {
        let ctl = ctl_tx.clone();
        async move {
            ctl.send(Message::Text(
                serde_json::to_string(&m).expect("serializable").into(),
            ))
            .await
            .is_ok()
        }
    };

    let mut ping = tokio::time::interval(Duration::from_secs(5));
    let result: anyhow::Result<()> = loop {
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
                        match &m {
                            GatewayMsg::Action { action_id, action, frame_seq, crop: None } => executor.submit(action_id.clone(), action.clone(), *frame_seq),
                            GatewayMsg::Action { action_id, action, frame_seq, crop: Some(crop_id) } => {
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
                                        send_ctl(ClientMsg::ActionResult(r)).await;
                                    }
                                }
                            }
                            GatewayMsg::RequestCrop { req_id, rect, frame_seq } => {
                                let (req_id, rect, asked_frame) = (req_id.clone(), *rect, *frame_seq);
                                let (raw, crops, hint, ctl) = (raw.clone(), crops.clone(), hint.clone(), ctl_tx.clone());
                                let seq = crop_seq.fetch_add(1, Ordering::SeqCst);
                                let (max_edge, quality) = (cfg.crop_max_edge, cfg.crop_jpeg_quality);
                                tokio::spawn(async move {
                                    let cap = raw.lock().unwrap().clone();
                                    let id = req_id.clone();
                                    let made = match cap {
                                        None => Err("no frame captured yet".to_string()),
                                        Some(cap) => tokio::task::spawn_blocking(move || {
                                            make_crop(&cap, geometry, id, rect, seq, max_edge, quality)
                                        })
                                        .await
                                        .unwrap_or_else(|e| Err(format!("crop task failed: {e}"))),
                                    };
                                    let msgs = match made {
                                        Ok((mut info, jpeg)) => {
                                            info.changed_since_request = asked_frame
                                                .is_some_and(|f| hint.changed_since(f).is_some());
                                            {
                                                let mut c = crops.lock().unwrap();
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
                                        if ctl.send(m).await.is_err() { break; }
                                    }
                                });
                            }
                            GatewayMsg::Cancel { action_ids, reason } => {
                                // The executor cancels by epoch; a targeted cancel still drops the whole queue,
                                // since later actions were planned on top of the cancelled ones.
                                debug!(n = action_ids.len(), "cancel: {reason}");
                                executor.cancel_all();
                            }
                            GatewayMsg::Pong { ts_us } => debug!(rtt_ms = (clock.now_us().saturating_sub(*ts_us)) as f64 / 1000.0, "pong"),
                            _ => {}
                        }
                        let _ = events.send(m);
                    }
                    Message::Binary(b) => match MediaPacket::decode(&b) {
                        Ok(MediaPacket::AudioOut(_a)) => { /* playback is a UI concern; see README */ }
                        Ok(_) => {}
                        Err(e) => warn!("bad media from gateway: {e}"),
                    },
                    Message::Close(_) => break Ok(()),
                    _ => {}
                }
            }
            r = res_rx.recv() => {
                if let Some(r) = r {
                    if !send_ctl(ClientMsg::ActionResult(r)).await { break Ok(()); }
                }
            }
            u = user.recv() => {
                match u {
                    Some(UserInput::Text(text)) => { send_ctl(ClientMsg::UserText { text, ts_us: clock.now_us() }).await; }
                    Some(UserInput::Confirm { action_id, approved }) => { send_ctl(ClientMsg::ConfirmReply { action_id, approved }).await; }
                    Some(UserInput::Stop) => {
                        executor.cancel_all();
                        send_ctl(ClientMsg::Stop { ts_us: clock.now_us(), reason: None }).await;
                    }
                    Some(UserInput::Quit) | None => break Ok(()),
                }
            }
            Some(trip) = trip_rx.recv() => {
                warn!(?trip, "user took over: actions stopped");
                if let Some(t) = &takeovers { let _ = t.send(trip); }
                send_ctl(ClientMsg::Stop { ts_us: clock.now_us(), reason: Some("physical_takeover".into()) }).await;
            }
            _ = ping.tick() => { send_ctl(ClientMsg::Ping { ts_us: clock.now_us() }).await; }
        }
    };

    stop.store(true, Ordering::Relaxed);
    executor.cancel_all();
    video.close();
    let _ = ctl_tx.send(Message::Close(None)).await;
    drop(ctl_tx);
    let _ = tokio::time::timeout(Duration::from_secs(2), writer).await;
    result
}
