//! One client session: the realtime loop between a desktop client and a model.
//!
//! ```text
//!  client ──video──▶ [latest-only slot] ─────────────▶ model
//!  client ──audio──▶ VAD ─┬─ speech_start/end ───────▶ model
//!                         └─ barge-in ─▶ interrupt model + cancel client queue
//!  model ──action──▶ safety ─┬ allow ──────────────▶ client
//!                            ├ confirm ─▶ client asks the human ─▶ client
//!                            └ block ──▶ result(blocked) ─▶ model
//!  client ──action_result──────────────────────────▶ model
//!  model ──request_crop──▶ client ──crop (1:1 JPEG)──▶ model
//! ```
//!
//! Everything runs in one `select!` loop, so state needs no locks and the
//! ordering of events is deterministic.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use futures_util::{SinkExt, StreamExt};
use kotodama_media::{SessionClock, Vad, VadConfig, VadEvent};
use kotodama_proto::record::{LatencySummary, Percentiles, RecordEvent, SessionMeta, Verdict};
use kotodama_proto::{
    Action, ActionResult, ActionStatus, ClientMsg, CropInfo, GatewayMsg, MediaPacket, ModelInput,
    ModelOutput, StreamGeometry, PROTOCOL_VERSION,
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

struct State {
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
    /// Actions waiting for a human yes/no, with the frame they were decided on.
    awaiting_confirm: HashMap<String, (Action, Option<u32>, Option<String>)>,
    /// Ids already answered or cancelled, to ignore late duplicates.
    closed_ids: HashSet<String>,
    /// The model has produced output since the user last finished speaking.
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
                    stream,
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
                        anyhow::bail!("client protocol mismatch");
                    }
                    break (stream, instructions);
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
            let msg = GatewayMsg::Error {
                message: format!("model backend unavailable: {e}"),
            };
            let _ = sink
                .send(Message::Text(serde_json::to_string(&msg)?.into()))
                .await;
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
        session_id: session_id.clone(),
        clock: SessionClock::start(),
        safety,
        vad: Vad::new(cfg.vad.clone()),
        barge_in: cfg.barge_in,
        echo_guard_db: cfg.echo_guard_db,
        echo_tail_us: cfg.echo_tail_ms * 1000,
        playback_until_us: 0,
        in_flight: HashMap::new(),
        awaiting_confirm: HashMap::new(),
        closed_ids: HashSet::new(),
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
    let summary = st.lat.summary();
    if let Some(r) = st.rec.take() {
        r.finish(st.clock.now_us(), summary.clone());
    }
    info!(session = %session_id, ?summary, "session closed");
    result.map(|_| summary)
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
                        let _ = out.send(Out::Json(GatewayMsg::Error { message: message.clone() })).await;
                        anyhow::bail!(message);
                    }
                    None => anyhow::bail!("model session ended"),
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

async fn to_model(st: &State, model_in: &mpsc::Sender<ModelIn>, m: ModelIn) {
    // Never block the loop on a slow model: audio is dropped if the queue is full.
    if let Err(e) = model_in.try_send(m) {
        warn!(session = %st.session_id, "model input queue full, dropping: {e}");
    }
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
                    if st.barge_in
                        && (st.model_active
                            || !st.in_flight.is_empty()
                            || !st.awaiting_confirm.is_empty())
                    {
                        interrupt(st, "barge_in", model_in, out).await;
                    }
                    to_model(
                        st,
                        model_in,
                        ModelIn::Control(ModelInput::SpeechStart { ts_us: now }),
                    )
                    .await;
                }
                Some(VadEvent::SpeechEnd { .. }) => {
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
                    st.model_active = false;
                    to_model(
                        st,
                        model_in,
                        ModelIn::Control(ModelInput::SpeechEnd { ts_us: now }),
                    )
                    .await;
                }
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

/// Stops the model and drops everything queued on the client.
async fn interrupt(
    st: &mut State,
    reason: &str,
    model_in: &mpsc::Sender<ModelIn>,
    out: &mpsc::Sender<Out>,
) {
    let now = st.clock.now_us();
    st.lat.interrupts += 1;
    st.model_active = false;
    // The client stops playback on cancel.
    st.playback_until_us = now;
    let mut ids: Vec<String> = st.in_flight.keys().cloned().collect();
    // Actions awaiting confirmation never reached the executor: answer them here.
    let awaiting: Vec<String> = st.awaiting_confirm.drain().map(|(id, _)| id).collect();
    for id in awaiting {
        st.closed_ids.insert(id.clone());
        let r = ActionResult {
            action_id: id.clone(),
            status: ActionStatus::Cancelled,
            error: Some(reason.into()),
            ts_us: now,
            after_frame_seq: st.last_frame_seq,
        };
        to_model(st, model_in, ModelIn::Control(ModelInput::ActionResult(r))).await;
        ids.push(id);
    }
    if let Some(r) = &st.rec {
        r.event(RecordEvent::Interrupt {
            gw_us: now,
            reason: reason.into(),
        });
    }
    to_model(
        st,
        model_in,
        ModelIn::Control(ModelInput::Interrupt {
            ts_us: now,
            reason: reason.into(),
        }),
    )
    .await;
    // Empty list = cancel all queued on the client, including ids we haven't seen ack'd.
    let _ = out
        .send(Out::Json(GatewayMsg::Cancel {
            action_ids: Vec::new(),
            reason: reason.into(),
        }))
        .await;
    debug!(session = %st.session_id, cancelled = ids.len(), "interrupt: {reason}");
}

async fn on_client(
    st: &mut State,
    m: ClientMsg,
    model_in: &mpsc::Sender<ModelIn>,
    out: &mpsc::Sender<Out>,
) {
    let now = st.clock.now_us();
    match m {
        ClientMsg::Hello { .. } => warn!("duplicate hello ignored"),
        ClientMsg::UserText { text, ts_us: _ } => {
            if let Some(r) = &st.rec {
                r.event(RecordEvent::UserText {
                    gw_us: now,
                    text: text.clone(),
                });
            }
            // Typed input is a complete turn: treat it like the end of speech for latency.
            if st.barge_in && (st.model_active || !st.in_flight.is_empty()) {
                interrupt(st, "new_user_text", model_in, out).await;
            }
            st.pending_speech_end = Some(now);
            st.pending_speech_end_action = Some(now);
            st.model_active = false;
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
            let Some((action, frame_seq, crop)) = st.awaiting_confirm.remove(&action_id) else {
                return;
            };
            if let Some(rec) = &st.rec {
                rec.event(RecordEvent::Confirmation {
                    gw_us: now,
                    action_id: action_id.clone(),
                    approved,
                });
            }
            if approved {
                dispatch(st, action_id, action, frame_seq, crop, out).await;
            } else {
                st.closed_ids.insert(action_id.clone());
                let r = ActionResult {
                    action_id,
                    status: ActionStatus::Blocked,
                    error: Some("declined by the user".into()),
                    ts_us: now,
                    after_frame_seq: st.last_frame_seq,
                };
                to_model(st, model_in, ModelIn::Control(ModelInput::ActionResult(r))).await;
            }
        }
        ClientMsg::Stop { reason, .. } => {
            let reason = reason.unwrap_or_else(|| "user_stop".into());
            interrupt(st, &reason, model_in, out).await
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
    mark_first_output(st);
    match o {
        ModelOutput::Action {
            action_id,
            action,
            frame_seq,
            crop,
        } => {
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
                || st.awaiting_confirm.contains_key(&action_id)
                || st.closed_ids.contains(&action_id)
            {
                warn!(session = %st.session_id, "model reused action id {action_id}; ignored");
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
                    st.closed_ids.insert(action_id.clone());
                    let r = ActionResult {
                        action_id,
                        status: ActionStatus::Blocked,
                        error: Some(why),
                        ts_us: now,
                        after_frame_seq: st.last_frame_seq,
                    };
                    to_model(st, model_in, ModelIn::Control(ModelInput::ActionResult(r))).await;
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
            match d.verdict {
                Verdict::Allow => dispatch(st, action_id, action, frame_seq, crop, out).await,
                Verdict::Confirm => {
                    let reason = d.reason.unwrap_or_default();
                    st.awaiting_confirm
                        .insert(action_id.clone(), (action, frame_seq, crop));
                    // The human sees the action in stream pixels, like every other one.
                    let _ = out
                        .send(Out::Json(GatewayMsg::ConfirmAction {
                            action_id,
                            action: checked,
                            reason,
                        }))
                        .await;
                }
                Verdict::Block => {
                    st.closed_ids.insert(action_id.clone());
                    let r = ActionResult {
                        action_id,
                        status: ActionStatus::Blocked,
                        error: d.reason,
                        ts_us: now,
                        after_frame_seq: st.last_frame_seq,
                    };
                    to_model(st, model_in, ModelIn::Control(ModelInput::ActionResult(r))).await;
                }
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
        ModelOutput::TurnDone => {
            st.model_active = false;
            if let Some(r) = &st.rec {
                r.event(RecordEvent::TurnDone { gw_us: now });
            }
            let _ = out.send(Out::Json(GatewayMsg::TurnDone)).await;
        }
        ModelOutput::Error { message } => {
            warn!(session = %st.session_id, "model error: {message}");
            let _ = out.send(Out::Json(GatewayMsg::Error { message })).await;
        }
    }
}
