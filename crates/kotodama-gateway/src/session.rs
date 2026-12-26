//! One client session: the realtime loop between a desktop client and a model.
//!
//! ```text
//!  client ──video──▶ [latest-only slot] ─────────────▶ model
//!  client ──audio──▶ VAD ─┬─ speech_start/end ───────▶ model
//!                         └─ barge-in ─▶ interrupt model + cancel client queue
//!  model ──action──▶ safety ─┬ allow ──────────────▶ client
//!                            ├ confirm ─▶ client asks the human ─▶ client
//!                            ├ block ──▶ result(blocked) ─▶ model
//!                            └ sent before an interrupt ─▶ result(cancelled) ─▶ model
//!  client ──action_result──────────────────────────▶ model
//!  model ──request_crop──▶ client ──crop (1:1 JPEG)──▶ model
//! ```
//!
//! Everything runs in one `select!` loop, so state needs no locks and the
//! ordering of events is deterministic.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use futures_util::{SinkExt, StreamExt};
use kotodama_media::{SessionClock, Vad, VadConfig, VadEvent};
use kotodama_proto::app::{Event, Events};
use kotodama_proto::record::{LatencySummary, Percentiles, RecordEvent, SessionMeta, Verdict};
use kotodama_proto::{
    Action, ActionResult, ActionStatus, ClientMsg, CropInfo, GatewayMsg, MediaPacket, ModelInput,
    ModelOutput, StreamGeometry, PROTOCOL_VERSION, STOP_MUTED,
};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::WebSocketStream;
use tracing::{debug, info, warn};

use crate::model::{BackendConfig, ModelEvent, ModelIn, ModelLink};
use crate::recorder::Recorder;
use crate::safety::{SafetyMonitor, SafetyPolicy};

#[derive(Clone, Debug)]
pub struct SessionConfig {
    pub events: Events,
    pub backend: BackendConfig,
    pub policy: SafetyPolicy,
    pub vad: VadConfig,
    /// Interrupt the model when the user starts talking while it is acting.
    pub barge_in: bool,
    /// Root directory for session recordings; `None` disables recording.
    pub record_dir: Option<PathBuf>,
    /// Extra VAD threshold (dB) while the model's speech is (probably) playing
    /// on the client, so its echo in the mic does not barge in. 0 disables.
    pub echo_guard_db: f32,
    /// How long after the model's last audio the guard stays on.
    pub echo_tail_ms: u64,
}

impl SessionConfig {
    pub fn new(backend: BackendConfig) -> Self {
        Self {
            events: Events::default(),
            backend,
            policy: SafetyPolicy::default(),
            vad: VadConfig::default(),
            barge_in: true,
            record_dir: None,
            echo_guard_db: 12.0,
            echo_tail_ms: 300,
        }
    }
}

#[derive(Default)]
struct Latency {
    speech_end_to_action: Vec<u64>,
    speech_end_to_first_output: Vec<u64>,
    action_roundtrip: Vec<u64>,
    crop_roundtrip: Vec<u64>,
    frames_in: u64,
    frames_to_model: u64,
    frames_dropped: u64,
    interrupts: u64,
}

impl Latency {
    fn summary(&self) -> LatencySummary {
        LatencySummary {
            speech_end_to_action: Percentiles::from_us(&self.speech_end_to_action),
            speech_end_to_first_output: Percentiles::from_us(&self.speech_end_to_first_output),
            action_roundtrip: Percentiles::from_us(&self.action_roundtrip),
            crop_roundtrip: Percentiles::from_us(&self.crop_roundtrip),
            frames_in: self.frames_in,
            frames_to_model: self.frames_to_model,
            frames_dropped: self.frames_dropped,
            interrupts: self.interrupts,
        }
    }
}

/// An action that waits for the human: it needs a yes itself, or it was
/// planned to run after one that does.
struct Held {
    action_id: String,
    action: Action,
    frame_seq: Option<u32>,
    crop: Option<String>,
    /// What the human is asked (the action in stream pixels, and why).
    /// `None`: it only waits for its turn.
    ask: Option<(Action, String)>,
}

struct State {
    events: Events,
    session_id: String,
    clock: SessionClock,
    safety: SafetyMonitor,
    vad: Vad,
    barge_in: bool,
    echo_guard_db: f32,
    echo_tail_us: u64,
    /// Estimated end of playback of the model speech sent so far (gateway clock).
    playback_until_us: u64,
    /// Actions sent to the client and not yet reported, with dispatch time.
    in_flight: HashMap<String, u64>,
    /// The first one waits for a yes or no, the others for the first one. Empty
    /// if the human has nothing to decide.
    held: VecDeque<Held>,
    /// Ids already answered or cancelled, to ignore late duplicates.
    closed_ids: HashSet<String>,
    workspace_tools: Vec<String>,
    workspace_pending: Option<String>,
    /// Id of the last interrupt on its way to the model, 0 before the first.
    interrupt_id: u64,
    /// It is the model's turn: from the moment the user is done talking or typing, even if the
    /// model only thinks so far, or from an output of its own accord, until `turn_done`.
    model_active: bool,
    /// Gateway time of the last speech end still waiting for a first output / action.
    pending_speech_end: Option<u64>,
    pending_speech_end_action: Option<u64>,
    last_frame_seq: Option<u32>,
    geometry: StreamGeometry,
    /// Crop requests sent to the client, with request time.
    crop_requests: HashMap<String, u64>,
    /// Crops whose metadata arrived and whose image is still expected, by `crop_seq`.
    crop_images: HashMap<u32, CropInfo>,
    /// Recent crops by arrival, for actions given in crop pixels.
    crops: VecDeque<CropInfo>,
    lat: Latency,
    rec: Option<Recorder>,
}

impl State {
    /// Something is going on that a new turn of the user cuts short. Speech
    /// that is still being played counts, even if the model is done with it.
    fn busy(&self, now: u64) -> bool {
        self.model_active
            || !self.in_flight.is_empty()
            || !self.held.is_empty()
            || now < self.playback_until_us
    }
}

/// Outbound messages to the client go through a writer task so that a slow
/// client socket never stalls the loop.
#[derive(Debug)]
enum Out {
    Json(GatewayMsg),
    Binary(Vec<u8>),
}

pub async fn run_session<S>(
    ws: WebSocketStream<S>,
    cfg: SessionConfig,
    session_id: String,
) -> anyhow::Result<LatencySummary>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let (mut sink, mut stream) = ws.split();

    // 1. Handshake: the first text message must be Hello.
    let (stream_cfg, instructions) = loop {
        match stream.next().await {
            Some(Ok(Message::Text(t))) => match serde_json::from_str::<ClientMsg>(&t)? {
                ClientMsg::Hello {
                    protocol,
                    stream: offered,
                    instructions,
                } => {
                    if protocol != PROTOCOL_VERSION {
                        let msg = GatewayMsg::Error {
                            message: format!(
                                "protocol {protocol} not supported (want {PROTOCOL_VERSION})"
                            ),
                        };
                        sink.send(Message::Text(serde_json::to_string(&msg)?.into()))
                            .await?;
                        let _ = sink.send(Message::Close(None)).await;
                        hear_out(&mut stream).await;
                        anyhow::bail!("client protocol mismatch");
                    }
                    break (offered, instructions);
                }
                other => anyhow::bail!("expected hello, got {other:?}"),
            },
            Some(Ok(Message::Ping(_) | Message::Pong(_))) => continue,
            Some(Ok(other)) => anyhow::bail!("expected hello, got {other:?}"),
            Some(Err(e)) => return Err(e.into()),
            None => anyhow::bail!("client closed before hello"),
        }
    };

    // 2. Open the model session.
    let start = ModelInput::SessionStart {
        session_id: session_id.clone(),
        protocol: PROTOCOL_VERSION,
        stream: stream_cfg.clone(),
        instructions: instructions.clone(),
    };
    let link = match cfg.backend.open(start).await {
        Ok(l) => l,
        Err(e) => {
            let message = format!("model backend unavailable: {e}");
            cfg.events.send(Event::ModelFailed {
                message: message.clone(),
            });
            let msg = GatewayMsg::Error { message };
            let _ = sink
                .send(Message::Text(serde_json::to_string(&msg)?.into()))
                .await;
            let _ = sink.send(Message::Close(None)).await;
            hear_out(&mut stream).await;
            return Err(e);
        }
    };

    let rec = match &cfg.record_dir {
        Some(root) => {
            let meta = SessionMeta {
                session_id: session_id.clone(),
                started_unix_ms: SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map(|d| d.as_millis() as u64)
                    .unwrap_or(0),
                stream: stream_cfg.clone(),
                instructions,
                model: cfg.backend.describe(),
                duration_us: None,
                latency: None,
            };
            match Recorder::create(root, meta) {
                Ok(r) => {
                    info!(session = %session_id, dir = %r.dir().display(), "recording");
                    Some(r)
                }
                Err(e) => {
                    warn!("recording disabled: {e}");
                    None
                }
            }
        }
        None => None,
    };

    // 3. Writer task.
    let (out_tx, mut out_rx) = mpsc::channel::<Out>(256);
    let writer = tokio::spawn(async move {
        while let Some(o) = out_rx.recv().await {
            let msg = match o {
                Out::Json(m) => {
                    Message::Text(serde_json::to_string(&m).expect("serializable").into())
                }
                Out::Binary(b) => Message::Binary(b.into()),
            };
            if sink.send(msg).await.is_err() {
                break;
            }
        }
        let _ = sink.send(Message::Close(None)).await;
    });
    let _ = out_tx
        .send(Out::Json(GatewayMsg::Welcome {
            session_id: session_id.clone(),
            protocol: PROTOCOL_VERSION,
        }))
        .await;

    let mut safety = SafetyMonitor::new(cfg.policy.clone());
    safety.set_geometry(stream_cfg.geometry);
    let mut st = State {
        events: cfg.events,
        session_id: session_id.clone(),
        clock: SessionClock::start(),
        safety,
        vad: Vad::new(cfg.vad.clone()),
        barge_in: cfg.barge_in,
        echo_guard_db: cfg.echo_guard_db,
        echo_tail_us: cfg.echo_tail_ms * 1000,
        playback_until_us: 0,
        in_flight: HashMap::new(),
        held: VecDeque::new(),
        closed_ids: HashSet::new(),
        workspace_tools: Vec::new(),
        workspace_pending: None,
        interrupt_id: 0,
        model_active: false,
        pending_speech_end: None,
        pending_speech_end_action: None,
        last_frame_seq: None,
        geometry: stream_cfg.geometry,
        crop_requests: HashMap::new(),
        crop_images: HashMap::new(),
        crops: VecDeque::new(),
        lat: Latency::default(),
        rec,
    };

    let ModelLink {
        input: model_in,
        video: model_video,
        events: mut model_events,
    } = link;
    let result = event_loop(
        &mut st,
        &mut stream,
        &mut model_events,
        &model_in,
        &model_video,
        &out_tx,
    )
    .await;

    // 4. Teardown.
    let _ = model_in.try_send(ModelIn::Control(ModelInput::SessionEnd));
    model_video.close();
    drop(out_tx);
    let _ = writer.await;
    if result.is_err() {
        hear_out(&mut stream).await;
    }
    let summary = st.lat.summary();
    if let Some(r) = st.rec.take() {
        r.finish(st.clock.now_us(), summary.clone());
    }
    info!(session = %session_id, ?summary, "session closed");
    result.map(|_| summary)
}

/// Reads on after our Close until the client has closed, too, so that it gets to read why.
///
/// Dropping a socket that still holds unread data resets the connection, and a reset throws away
/// what the client has not read yet: on Windows it then never saw the error message.
async fn hear_out<S>(stream: &mut futures_util::stream::SplitStream<WebSocketStream<S>>)
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let rest = async { while let Some(Ok(_)) = stream.next().await {} };
    let _ = tokio::time::timeout(Duration::from_secs(2), rest).await;
}

async fn event_loop<S>(
    st: &mut State,
    stream: &mut futures_util::stream::SplitStream<WebSocketStream<S>>,
    model_events: &mut mpsc::Receiver<ModelEvent>,
    model_in: &mpsc::Sender<ModelIn>,
    model_video: &kotodama_media::LatestSlot<kotodama_proto::VideoFrame>,
    out: &mpsc::Sender<Out>,
) -> anyhow::Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    loop {
        tokio::select! {
            msg = stream.next() => {
                let Some(msg) = msg else { return Ok(()) };
                match msg? {
                    Message::Binary(b) => match MediaPacket::decode(&b) {
                        Ok(p) => on_media(st, p, model_in, model_video, out).await,
                        Err(e) => warn!("bad media packet from client: {e}"),
                    },
                    Message::Text(t) => match serde_json::from_str::<ClientMsg>(&t) {
                        Ok(m) => on_client(st, m, model_in, out).await,
                        Err(e) => warn!("bad client message: {e}: {t}"),
                    },
                    Message::Close(_) => return Ok(()),
                    _ => {}
                }
            }
            ev = model_events.recv() => {
                match ev {
                    Some(ModelEvent::Output(o)) => on_model(st, o, model_in, out).await,
                    Some(ModelEvent::Audio(a)) => {
                        mark_first_output(st);
                        // Speech plays in real time on the client, queued after what was sent before.
                        let now = st.clock.now_us();
                        st.playback_until_us = st.playback_until_us.max(now) + a.duration_us();
                        let _ = out.send(Out::Binary(MediaPacket::AudioOut(a).encode())).await;
                    }
                    Some(ModelEvent::Closed(reason)) => {
                        let message = reason.unwrap_or_else(|| "model session ended".into());
                        st.events.send(Event::ModelFailed { message: message.clone() });
                        let _ = out.send(Out::Json(GatewayMsg::Error { message: message.clone() })).await;
                        anyhow::bail!(message);
                    }
                    None => {
                        st.events.send(Event::ModelFailed { message: "model session ended".into() });
                        anyhow::bail!("model session ended");
                    }
                }
            }
        }
    }
}

fn mark_first_output(st: &mut State) {
    st.model_active = true;
    if let Some(t) = st.pending_speech_end.take() {
        st.lat
            .speech_end_to_first_output
            .push(st.clock.now_us().saturating_sub(t));
    }
}

/// Returns whether the message is on its way.
async fn to_model(st: &State, model_in: &mpsc::Sender<ModelIn>, m: ModelIn) -> bool {
    // Never block the loop on a slow model: audio is dropped if the queue is full.
    if let Err(e) = model_in.try_send(m) {
        warn!(session = %st.session_id, "model input queue full, dropping: {e}");
        return false;
    }
    true
}

async fn on_media(
    st: &mut State,
    p: MediaPacket,
    model_in: &mpsc::Sender<ModelIn>,
    model_video: &kotodama_media::LatestSlot<kotodama_proto::VideoFrame>,
    out: &mpsc::Sender<Out>,
) {
    let now = st.clock.now_us();
    match p {
        MediaPacket::Video(f) => {
            st.lat.frames_in += 1;
            st.last_frame_seq = Some(f.seq);
            if let Some(r) = &st.rec {
                r.frame(now, &f);
            }
            if model_video.put(f) {
                st.lat.frames_dropped += 1;
            } else {
                st.lat.frames_to_model += 1;
            }
        }
        MediaPacket::AudioIn(a) => {
            if let Some(r) = &st.rec {
                r.audio(now, &a);
            }
            let echo = now < st.playback_until_us + st.echo_tail_us;
            st.vad
                .set_boost_db(if echo { st.echo_guard_db } else { 0.0 });
            let vad_ev = st.vad.push(now, a.duration_us(), &a.samples);
            to_model(st, model_in, ModelIn::Audio(a)).await;
            match vad_ev {
                Some(VadEvent::SpeechStart { .. }) => {
                    let _ = out
                        .send(Out::Json(GatewayMsg::Vad {
                            speaking: true,
                            ts_us: now,
                        }))
                        .await;
                    if let Some(r) = &st.rec {
                        r.event(RecordEvent::SpeechStart { gw_us: now });
                    }
                    if st.barge_in && st.busy(now) {
                        interrupt(st, "barge_in", model_in, out).await;
                    }
                    to_model(
                        st,
                        model_in,
                        ModelIn::Control(ModelInput::SpeechStart { ts_us: now }),
                    )
                    .await;
                }
                Some(VadEvent::SpeechEnd { .. }) => speech_ended(st, model_in, out).await,
                None => {}
            }
        }
        MediaPacket::Crop(f) => {
            let Some(info) = st.crop_images.remove(&f.seq) else {
                warn!(session = %st.session_id, "unexpected crop image {}", f.seq);
                return;
            };
            if let Some(r) = &st.rec {
                r.crop(now, &info, &f.jpeg);
            }
            to_model(st, model_in, ModelIn::Crop(f)).await;
        }
        MediaPacket::AudioOut(_) => debug!("client sent audio_out; ignored"),
    }
}

async fn speech_ended(st: &mut State, model_in: &mpsc::Sender<ModelIn>, out: &mpsc::Sender<Out>) {
    let now = st.clock.now_us();
    let _ = out
        .send(Out::Json(GatewayMsg::Vad {
            speaking: false,
            ts_us: now,
        }))
        .await;
    if let Some(r) = &st.rec {
        r.event(RecordEvent::SpeechEnd { gw_us: now });
    }
    st.pending_speech_end = Some(now);
    st.pending_speech_end_action = Some(now);
    st.model_active = true;
    to_model(
        st,
        model_in,
        ModelIn::Control(ModelInput::SpeechEnd { ts_us: now }),
    )
    .await;
}

/// Number of recent crops an action may refer to.
const KEEP_CROPS: usize = 32;

/// Maps an action given in crop pixels to stream pixels, checking every point
/// lies inside the crop.
fn crop_to_stream(st: &State, crop_id: &str, action: &Action) -> Result<Action, String> {
    let info = st
        .crops
        .iter()
        .rev()
        .find(|c| c.req_id == crop_id)
        .ok_or_else(|| format!("unknown crop {crop_id:?}"))?;
    if let Some(p) = action.points().into_iter().find(|p| !info.contains(*p)) {
        return Err(format!(
            "point ({}, {}) is outside crop {crop_id:?} ({}x{})",
            p.x, p.y, info.width, info.height
        ));
    }
    Ok(action.map_points(|p| st.geometry.to_stream(info.to_screen(p))))
}

/// Tells the model that an action never ran.
async fn refuse(
    st: &mut State,
    action_id: String,
    status: ActionStatus,
    why: &str,
    model_in: &mpsc::Sender<ModelIn>,
) {
    let now = st.clock.now_us();
    st.closed_ids.insert(action_id.clone());
    let r = ActionResult {
        action_id,
        status,
        error: Some(why.into()),
        ts_us: now,
        after_frame_seq: st.last_frame_seq,
    };
    if let Some(rec) = &st.rec {
        rec.event(RecordEvent::ActionResult {
            gw_us: now,
            result: r.clone(),
        });
    }
    to_model(st, model_in, ModelIn::Control(ModelInput::ActionResult(r))).await;
}

/// Asks the human about the first held action, if there is one.
async fn ask(st: &State, out: &mpsc::Sender<Out>) {
    let Some(h) = st.held.front() else { return };
    if let Some((action, reason)) = h.ask.clone() {
        let action_id = h.action_id.clone();
        let _ = out
            .send(Out::Json(GatewayMsg::ConfirmAction {
                action_id,
                action,
                reason,
            }))
            .await;
    }
}

/// The human said yes to the first held action: runs it and those that only
/// waited for it, then asks about the next one.
async fn release(st: &mut State, out: &mpsc::Sender<Out>) {
    if let Some(first) = st.held.front_mut() {
        first.ask = None;
    }
    while st.held.front().is_some_and(|h| h.ask.is_none()) {
        let Some(h) = st.held.pop_front() else { break };
        dispatch(st, h.action_id, h.action, h.frame_seq, h.crop, out).await;
    }
    ask(st, out).await;
}

/// Stops the model and drops everything queued on the client.
async fn interrupt(
    st: &mut State,
    reason: &str,
    model_in: &mpsc::Sender<ModelIn>,
    out: &mpsc::Sender<Out>,
) {
    let now = st.clock.now_us();
    st.lat.interrupts += 1;
    st.workspace_pending = None;
    st.model_active = false;
    // The client stops playback on cancel.
    st.playback_until_us = now;
    let cancelled = st.in_flight.len() + st.held.len();
    // Actions held back never reached the client: answer them here.
    for h in std::mem::take(&mut st.held) {
        refuse(st, h.action_id, ActionStatus::Cancelled, reason, model_in).await;
    }
    if let Some(r) = &st.rec {
        r.event(RecordEvent::Interrupt {
            gw_us: now,
            reason: reason.into(),
        });
    }
    let interrupt_id = st.interrupt_id + 1;
    let sent = to_model(
        st,
        model_in,
        ModelIn::Control(ModelInput::Interrupt {
            ts_us: now,
            reason: reason.into(),
            interrupt_id,
        }),
    )
    .await;
    // The model can never echo an id that it did not get.
    if sent {
        st.interrupt_id = interrupt_id;
    }
    // Empty list = cancel all queued on the client, including ids we haven't seen ack'd.
    let _ = out
        .send(Out::Json(GatewayMsg::Cancel {
            action_ids: Vec::new(),
            reason: reason.into(),
        }))
        .await;
    debug!(session = %st.session_id, cancelled, "interrupt: {reason}");
}

async fn on_client(
    st: &mut State,
    m: ClientMsg,
    model_in: &mpsc::Sender<ModelIn>,
    out: &mpsc::Sender<Out>,
) {
    let now = st.clock.now_us();
    match m {
        ClientMsg::WorkspaceTools { tools } => {
            if st.workspace_tools.is_empty() && tools.len() <= 8 {
                st.workspace_tools.clone_from(&tools);
                to_model(
                    st,
                    model_in,
                    ModelIn::Control(ModelInput::WorkspaceTools { tools }),
                )
                .await;
            }
        }
        ClientMsg::WorkspaceResult { req_id, result } => {
            if st.workspace_pending.as_ref() == Some(&req_id) {
                st.workspace_pending = None;
                to_model(
                    st,
                    model_in,
                    ModelIn::Control(ModelInput::WorkspaceResult { req_id, result }),
                )
                .await;
            }
        }
        ClientMsg::Hello { .. } => warn!("duplicate hello ignored"),
        ClientMsg::UserText { text, ts_us: _ } => {
            if let Some(r) = &st.rec {
                r.event(RecordEvent::UserText {
                    gw_us: now,
                    text: text.clone(),
                });
            }
            // Typed input is a complete turn: treat it like the end of speech for latency.
            if st.workspace_pending.is_some() || st.barge_in && st.busy(now) {
                interrupt(st, "new_user_text", model_in, out).await;
            }
            st.pending_speech_end = Some(now);
            st.pending_speech_end_action = Some(now);
            st.model_active = true;
            to_model(
                st,
                model_in,
                ModelIn::Control(ModelInput::UserText { text, ts_us: now }),
            )
            .await;
        }
        ClientMsg::ActionResult(mut r) => {
            if let Some(sent) = st.in_flight.remove(&r.action_id) {
                st.lat.action_roundtrip.push(now.saturating_sub(sent));
            } else if st.closed_ids.contains(&r.action_id) {
                return; // already answered (e.g. cancelled while awaiting confirmation)
            }
            st.closed_ids.insert(r.action_id.clone());
            if let Some(rec) = &st.rec {
                rec.event(RecordEvent::ActionResult {
                    gw_us: now,
                    result: r.clone(),
                });
            }
            r.ts_us = now; // model sees gateway time
            to_model(st, model_in, ModelIn::Control(ModelInput::ActionResult(r))).await;
        }
        ClientMsg::ConfirmReply {
            action_id,
            approved,
        } => {
            // Only the first one has been asked about. An answer to anything else is late.
            if st.held.front().is_none_or(|h| h.action_id != action_id) {
                return;
            }
            if let Some(rec) = &st.rec {
                rec.event(RecordEvent::Confirmation {
                    gw_us: now,
                    action_id: action_id.clone(),
                    approved,
                });
            }
            if approved {
                release(st, out).await;
                return;
            }
            st.held.pop_front();
            refuse(
                st,
                action_id,
                ActionStatus::Blocked,
                "declined by the user",
                model_in,
            )
            .await;
            // What was to follow was planned on top of it.
            for h in std::mem::take(&mut st.held) {
                refuse(
                    st,
                    h.action_id,
                    ActionStatus::Cancelled,
                    "an earlier action was declined",
                    model_in,
                )
                .await;
            }
        }
        ClientMsg::Stop { reason, .. } => {
            let reason = reason.unwrap_or_else(|| "user_stop".into());
            // What was heard of the sentence is over, but nobody waits for an answer.
            let cut_off = reason == STOP_MUTED && st.vad.close();
            if cut_off {
                speech_ended(st, model_in, out).await;
            }
            interrupt(st, &reason, model_in, out).await;
            if cut_off {
                st.pending_speech_end = None;
                st.pending_speech_end_action = None;
            }
        }
        ClientMsg::Crop(info) => {
            let Some(asked) = st.crop_requests.remove(&info.req_id) else {
                warn!(session = %st.session_id, "unsolicited crop {}", info.req_id);
                return;
            };
            st.lat.crop_roundtrip.push(now.saturating_sub(asked));
            st.crop_images.insert(info.crop_seq, info.clone());
            st.crops.push_back(info.clone());
            if st.crops.len() > KEEP_CROPS {
                st.crops.pop_front();
            }
            to_model(st, model_in, ModelIn::Control(ModelInput::Crop(info))).await;
        }
        ClientMsg::CropFailed { req_id, error } => {
            if st.crop_requests.remove(&req_id).is_some() {
                to_model(
                    st,
                    model_in,
                    ModelIn::Control(ModelInput::CropFailed { req_id, error }),
                )
                .await;
            }
        }
        ClientMsg::Ping { ts_us } => {
            let _ = out.send(Out::Json(GatewayMsg::Pong { ts_us })).await;
        }
    }
}

async fn dispatch(
    st: &mut State,
    action_id: String,
    action: Action,
    frame_seq: Option<u32>,
    crop: Option<String>,
    out: &mpsc::Sender<Out>,
) {
    let now = st.clock.now_us();
    if let Some(t) = st.pending_speech_end_action.take() {
        st.lat.speech_end_to_action.push(now.saturating_sub(t));
    }
    st.in_flight.insert(action_id.clone(), now);
    let _ = out
        .send(Out::Json(GatewayMsg::Action {
            action_id,
            action,
            frame_seq,
            crop,
        }))
        .await;
}

async fn on_model(
    st: &mut State,
    o: ModelOutput,
    model_in: &mpsc::Sender<ModelIn>,
    out: &mpsc::Sender<Out>,
) {
    let now = st.clock.now_us();
    // Sent before the model heard of the last interrupt.
    let outdated = matches!(
        &o,
        ModelOutput::Action { after_interrupt: Some(n), .. }
        | ModelOutput::TurnDone { after_interrupt: Some(n) } if *n < st.interrupt_id
    );
    if !outdated && !matches!(o, ModelOutput::WorkspaceCall { .. }) {
        mark_first_output(st);
    }
    match o {
        ModelOutput::WorkspaceCall {
            req_id,
            name,
            args,
            after_interrupt,
        } => {
            if after_interrupt != st.interrupt_id
                || !st.model_active
                || !st.workspace_tools.contains(&name)
                || req_id.len() > 128
                || !args.is_object()
                || args.to_string().len() > 65536
                || st.workspace_pending.is_some()
                || !st.held.is_empty()
                || !st.in_flight.is_empty()
                || !st.closed_ids.insert(req_id.clone())
            {
                let result = serde_json::json!({"error":"workspace request denied or busy"});
                to_model(
                    st,
                    model_in,
                    ModelIn::Control(ModelInput::WorkspaceResult { req_id, result }),
                )
                .await;
                return;
            }
            if matches!(name.as_str(), "bash" | "powershell" | "write" | "edit") {
                let text = args.to_string();
                if st.safety.check(&Action::TypeText { text }, now).verdict == Verdict::Block {
                    let result = serde_json::json!({"error":"blocked by gateway policy"});
                    to_model(
                        st,
                        model_in,
                        ModelIn::Control(ModelInput::WorkspaceResult { req_id, result }),
                    )
                    .await;
                    return;
                }
            }
            mark_first_output(st);
            st.workspace_pending = Some(req_id.clone());
            let _ = out
                .send(Out::Json(GatewayMsg::WorkspaceCall {
                    req_id,
                    name,
                    args,
                    after_interrupt,
                }))
                .await;
        }
        ModelOutput::Action {
            action_id,
            action,
            frame_seq,
            crop,
            after_interrupt: _,
        } => {
            if st.workspace_pending.is_some() {
                refuse(
                    st,
                    action_id,
                    ActionStatus::Blocked,
                    "workspace tool active",
                    model_in,
                )
                .await;
                return;
            }
            // Actions in crop pixels are checked (and recorded) in stream pixels.
            let mapped = crop.as_deref().map(|c| crop_to_stream(st, c, &action));
            if let Some(r) = &st.rec {
                r.event(RecordEvent::ModelAction {
                    gw_us: now,
                    action_id: action_id.clone(),
                    action: action.clone(),
                    frame_seq,
                    last_frame_seq: st.last_frame_seq,
                    crop: crop.clone(),
                    stream_action: mapped.clone().and_then(Result::ok),
                });
            }
            if st.in_flight.contains_key(&action_id)
                || st.held.iter().any(|h| h.action_id == action_id)
                || st.closed_ids.contains(&action_id)
            {
                warn!(session = %st.session_id, "model reused action id {action_id}; ignored");
                return;
            }
            if outdated {
                let why = "sent before the interrupt";
                refuse(st, action_id, ActionStatus::Cancelled, why, model_in).await;
                return;
            }
            let checked = match mapped {
                None => action.clone(),
                Some(Ok(a)) => a,
                Some(Err(why)) => {
                    if let Some(r) = &st.rec {
                        r.event(RecordEvent::Verdict {
                            gw_us: now,
                            action_id: action_id.clone(),
                            verdict: Verdict::Block,
                            reason: Some(why.clone()),
                        });
                    }
                    refuse(st, action_id, ActionStatus::Blocked, &why, model_in).await;
                    return;
                }
            };
            let d = st.safety.check(&checked, now);
            if let Some(r) = &st.rec {
                r.event(RecordEvent::Verdict {
                    gw_us: now,
                    action_id: action_id.clone(),
                    verdict: d.verdict,
                    reason: d.reason.clone(),
                });
            }
            let ask_for = match d.verdict {
                Verdict::Block => {
                    let why = d.reason.unwrap_or_else(|| "blocked".into());
                    refuse(st, action_id, ActionStatus::Blocked, &why, model_in).await;
                    return;
                }
                // Actions run in the order the model planned them, so while one
                // waits for the human, those after it wait as well.
                Verdict::Allow if st.held.is_empty() => {
                    dispatch(st, action_id, action, frame_seq, crop, out).await;
                    return;
                }
                Verdict::Allow => None,
                // The human sees the action in stream pixels, like every other one.
                Verdict::Confirm => Some((checked, d.reason.unwrap_or_default())),
            };
            st.held.push_back(Held {
                action_id,
                action,
                frame_seq,
                crop,
                ask: ask_for,
            });
            if st.held.len() == 1 {
                ask(st, out).await;
            }
        }
        ModelOutput::RequestCrop {
            req_id,
            rect,
            frame_seq,
        } => {
            if let Some(r) = &st.rec {
                r.event(RecordEvent::CropRequest {
                    gw_us: now,
                    req_id: req_id.clone(),
                    rect,
                    frame_seq,
                });
            }
            if st.crop_requests.contains_key(&req_id) || st.crops.iter().any(|c| c.req_id == req_id)
            {
                let r = ModelInput::CropFailed {
                    req_id,
                    error: "duplicate req_id".into(),
                };
                to_model(st, model_in, ModelIn::Control(r)).await;
                return;
            }
            st.crop_requests.insert(req_id.clone(), now);
            let _ = out
                .send(Out::Json(GatewayMsg::RequestCrop {
                    req_id,
                    rect,
                    frame_seq,
                }))
                .await;
        }
        ModelOutput::Text { text, is_final } => {
            if is_final {
                if let Some(r) = &st.rec {
                    r.event(RecordEvent::AssistantText {
                        gw_us: now,
                        text: text.clone(),
                    });
                }
            }
            let _ = out
                .send(Out::Json(GatewayMsg::AssistantText { text, is_final }))
                .await;
        }
        ModelOutput::UserTranscript { text, is_final } => {
            if is_final {
                if let Some(r) = &st.rec {
                    r.event(RecordEvent::UserTranscript {
                        gw_us: now,
                        text: text.clone(),
                    });
                }
            }
            let _ = out
                .send(Out::Json(GatewayMsg::UserTranscript { text, is_final }))
                .await;
        }
        ModelOutput::Escalate { reason, context } => {
            info!(session = %st.session_id, "model escalated: {reason}");
            if let Some(r) = &st.rec {
                r.event(RecordEvent::Escalate {
                    gw_us: now,
                    reason: reason.clone(),
                    context: context.clone(),
                });
            }
            let _ = out
                .send(Out::Json(GatewayMsg::Escalate { reason, context }))
                .await;
        }
        // The interrupt has ended that turn already, and the model may be at the next one.
        ModelOutput::TurnDone { .. } if outdated => {
            debug!(session = %st.session_id, "turn_done sent before the interrupt; ignored");
        }
        ModelOutput::TurnDone { .. } => {
            st.workspace_pending = None;
            st.model_active = false;
            if let Some(r) = &st.rec {
                r.event(RecordEvent::TurnDone { gw_us: now });
            }
            let _ = out.send(Out::Json(GatewayMsg::TurnDone)).await;
        }
        ModelOutput::Error { message } => {
            warn!(session = %st.session_id, "model error: {message}");
            st.events.send(Event::ModelFailed {
                message: message.clone(),
            });
            let _ = out.send(Out::Json(GatewayMsg::Error { message })).await;
        }
    }
}
