//! The realtime client loop.
//!
//! ```text
//!  capture thread ─(latest-only)─┐
//!  mic / file audio ─────────────┼─▶ writer ─▶ gateway
//!  control (results, text, …) ───┘
//!  gateway ─▶ reader ─┬ action  ─▶ executor thread ─▶ result ─▶ control
//!                     ├ cancel  ─▶ executor.cancel_all()
//!                     └ confirm/text/vad ─▶ UI events
//! ```

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures_util::{SinkExt, StreamExt};
use kotodama_media::{encode_jpeg, ChangeDetector, FrameScheduler, LatestSlot, SessionClock};
use kotodama_proto::{
    fit_stream_size, AudioChunk, AudioFormat, ClientMsg, GatewayMsg, MediaPacket, StreamConfig,
    StreamGeometry, VideoFrame, PROTOCOL_VERSION,
};
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message;
use tracing::{debug, info, warn};

use crate::audio::{CHUNK_MS, SAMPLE_RATE};
use crate::capture::ScreenSource;
use crate::executor::{Executor, FrameHint};
use crate::input::InputDriver;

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
}

fn capture_loop(
    mut screen: Box<dyn ScreenSource>,
    geometry: StreamGeometry,
    cfg: ClientConfig,
    clock: SessionClock,
    hint: Arc<FrameHint>,
    out: LatestSlot<VideoFrame>,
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
                if sched.should_send(now, !change.is_static(), force) {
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
                }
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
    let executor = Executor::spawn(make_driver, geometry, clock, hint.clone(), res_tx)?;

    // Capture thread.
    let video = LatestSlot::<VideoFrame>::new();
    {
        let (video, hint, stop, cfg) = (video.clone(), hint.clone(), stop.clone(), cfg.clone());
        std::thread::Builder::new()
            .name("capture".into())
            .spawn(move || capture_loop(screen, geometry, cfg, clock, hint, video, stop))?;
    }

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
                            GatewayMsg::Action { action_id, action, frame_seq } => executor.submit(action_id.clone(), action.clone(), *frame_seq),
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
                        send_ctl(ClientMsg::Stop { ts_us: clock.now_us() }).await;
                    }
                    Some(UserInput::Quit) | None => break Ok(()),
                }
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
