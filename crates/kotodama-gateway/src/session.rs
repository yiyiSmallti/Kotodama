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

mod audio_routes;
mod reading;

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
use tokio::sync::{mpsc, oneshot};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::WebSocketStream;
use tracing::{debug, info, warn};

use crate::captions;
use crate::model::direct::{
    voice::{Narration, Prepared},
    DIRECT_CHECK_PREFIX,
};
use crate::model::{BackendConfig, ModelEvent, ModelIn, ModelLink};
use crate::recorder::Recorder;
use crate::safety::{SafetyMonitor, SafetyPolicy, SemanticGuard};
use crate::usage::Usage;
use kotodama_proto::{Annotation, ModelSpeed};
use tokio::time::Instant;

// Direct mode issues just one action at a time. Include time for the
// executor's user-takeover delay, and for deliberate per-character typing.
// The timer starts on dispatch, never while a human is reviewing a proposal.
fn receipt_timeout(action: &Action) -> Duration {
    let characters = match action {
        Action::TypeText { text } => text.chars().take(4_000).count() as u64,
        _ => 0,
    };
    Duration::from_secs(30) + Duration::from_millis(30 * characters)
}

#[derive(Clone, Debug)]
pub struct SessionConfig {
    pub events: Events,
    pub backend: BackendConfig,
    pub policy: SafetyPolicy,
    /// Only the built-in profile may adapt shortcuts at the client handshake.
    pub(crate) platform_keys: bool,
    pub teaching: bool,
    pub semantic_safety: bool,
    pub model_speed: ModelSpeed,
    pub budget_seconds: u64,
    pub budget_tokens: u64,
    pub budget_checkpoints: bool,
    pub vad: VadConfig,
    /// Interrupt the model when the user starts talking while it is acting.
    pub barge_in: bool,
    /// Explicit opt-in to one provisional request during local dictation.
    pub speech_prefetch: bool,
    /// Opt in separately to a single reversible scroll before end of speech.
    pub early_scroll: bool,
    /// Low-risk, locally resolved navigation on stable partial speech.
    pub early_navigation: bool,
    /// Permit a single earlier frame on explicit read-only recall requests.
    pub visual_recall: bool,
    /// Root directory for session recordings; `None` disables recording.
    pub record_dir: Option<PathBuf>,
    /// Extra VAD threshold (dB) while the model's speech is (probably) playing
    /// on the client, so its echo in the mic does not barge in. 0 disables.
    pub echo_guard_db: f32,
    /// How long after the model's last audio the guard stays on.
    pub echo_tail_ms: u64,
}

impl SessionConfig {
    pub(crate) fn adapt_shortcuts(&mut self, platform: &str) {
        // The client can be on a different OS than the gateway. Command-L
        // focuses the location bar on Mac. Win-L locks a Windows desktop.
        if self.platform_keys
            && platform.eq_ignore_ascii_case("macos")
            && self.policy == SafetyPolicy::default()
        {
            for combo in &mut self.policy.confirm_keys {
                if combo == "super+l" {
                    *combo = "ctrl+super+q".into();
                }
            }
        }
    }

    pub fn new(backend: BackendConfig) -> Self {
        Self {
            events: Events::default(),
            backend,
            policy: SafetyPolicy::default(),
            platform_keys: false,
            teaching: false,
            semantic_safety: true,
            model_speed: Default::default(),
            budget_seconds: 0,
            budget_tokens: 0,
            budget_checkpoints: false,
            vad: VadConfig::default(),
            barge_in: true,
            speech_prefetch: false,
            early_scroll: false,
            early_navigation: false,
            visual_recall: false,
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

impl Held {
    fn message(self, strict_frame: bool) -> GatewayMsg {
        GatewayMsg::Action {
            strict_frame,
            action_id: self.action_id,
            action: self.action,
            frame_seq: self.frame_seq,
            crop: self.crop,
        }
    }
}

struct FinishingTurn {
    generation: u64,
    text_pending: bool,
}

// Direct allows only one outstanding proposal. Closing this receiver races
// atomically with the writer claiming it, even when the output queue is full.
struct QueuedCheck {
    id: String,
    claimed: oneshot::Receiver<Instant>,
    queued_at: Instant,
    timeout: Duration,
}

struct State {
    review: Option<crate::model::local::Review>,
    events: Events,
    session_id: String,
    clock: SessionClock,
    safety: SafetyMonitor,
    semantic: Option<SemanticGuard>,
    usage: Usage,
    teaching: bool,
    guidance: bool,
    spoken_follow_up: bool,
    /// A temporary answer must not change the suspended task’s read-only mode.
    aside_guidance: Option<bool>,
    // Keep the prior risk categories until the final words establish whether
    // this is a new request, an in-flight correction or an explicit retry.
    spoken_correction: bool,
    captions: captions::Style,
    /// Direct uses our VAD. External v1 peers may segment speech independently.
    direct: bool,
    reading: reading::Reading,
    app_lookup: bool,
    requested_app: Option<crate::model::direct::apps::Command>,
    app_receipt: Option<(String, u32, crate::model::direct::apps::Command)>,
    strict_frame: bool,
    awaiting_transcript: bool,
    /// An interrupt closed the previous reply. Do not reopen it with untagged
    /// output while waiting for a new request (including during barge-in).
    waiting_for_input: bool,
    // Discard the remainder of a stopped utterance through actual silence.
    discard_speech: bool,
    model_speed: ModelSpeed,
    // Do not accept a legacy unversioned action after an explicit mode/budget boundary.
    require_generation: bool,
    /// Lost control traffic is fatal. Never continue in a different mode than the backend.
    link_failed: bool,
    /// The previous generation can finish sending its final text when a usage report wins the race.
    finishing: Option<FinishingTurn>,
    marks: VecDeque<u64>,
    marks_cleared: bool,
    vad: Vad,
    barge_in: bool,
    echo_guard_db: f32,
    echo_tail_us: u64,
    /// Estimated end of playback (gateway clock). No echo tail before the first audio.
    playback_until_us: Option<u64>,
    routes: audio_routes::Routes,
    voice_language: Option<String>,
    prepared: Option<Prepared>,
    narration: Option<Narration>,
    spoken_prefix: String,
    voice_seq: u32,
    /// None for in-process backends. The WS model must echo this token
    /// from the request, not stamp each audio chunk at delivery time.
    ws_audio_epoch: Option<u64>,
    /// Actions sent to the client and not yet reported, with dispatch time.
    in_flight: HashMap<String, u64>,
    queued_check: Option<QueuedCheck>,
    /// The current direct action only. Old actions can still report latency.
    direct_receipt: Option<(String, Instant)>,
    /// The one result read across a budget deadline, before the pause tick.
    budget_receipt: Option<ActionResult>,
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
    /// First sequence of the current unchanged image. Direct checkbox
    /// proposals are invalidated even by a small change during approval.
    direct_screen: Option<(u32, u64)>,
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
    fn dispatched(&mut self, id: String, now: u64, deadline: Option<Instant>) {
        if let Some(t) = self.pending_speech_end_action.take() {
            self.lat.speech_end_to_action.push(now.saturating_sub(t));
        }
        self.usage.actions += 1;
        if let Some(until) = deadline {
            self.direct_receipt = Some((id.clone(), until));
        }
        self.in_flight.insert(id, now);
    }

    // Also collect a claim synchronously before handling a fast receipt.
    // After close, try_recv still returns a claim that won the race.
    fn sync_check(&mut self, close: bool) {
        let Some(q) = &mut self.queued_check else {
            return;
        };
        if close {
            q.claimed.close();
        }
        if let Ok(at) = q.claimed.try_recv() {
            let q = self.queued_check.take().unwrap();
            let sent = self
                .clock
                .now_us()
                .saturating_sub(at.elapsed().as_micros() as u64);
            self.dispatched(q.id, sent, Some(at + q.timeout));
        }
    }

    fn stale_checkbox(&self, id: &str, frame: Option<u32>) -> bool {
        if !self.direct || !id.starts_with(DIRECT_CHECK_PREFIX) {
            return false;
        }
        let (Some((since, _)), Some(last), Some(seq)) =
            (self.direct_screen, self.last_frame_seq, frame)
        else {
            return true;
        };
        seq.wrapping_sub(since) >= 1 << 31 || last.wrapping_sub(seq) >= 1 << 31
    }

    fn ready_check(&self) -> bool {
        self.direct
            && self.strict_frame
            && self
                .held
                .front()
                .is_some_and(|h| h.ask.is_none() && h.action_id.starts_with(DIRECT_CHECK_PREFIX))
    }

    fn queue_check(&mut self, slot: mpsc::Permit<'_, Out>) {
        if self.usage.expired(Instant::now()) {
            return;
        }
        let h = self.held.pop_front().unwrap();
        let (tx, claimed) = oneshot::channel();
        let queued_at = Instant::now();
        let timeout = receipt_timeout(&h.action);
        let until = queued_at + timeout;
        let expiry = self
            .usage
            .time_pause_at()
            .map_or(until, |pause| pause.min(until));
        self.queued_check = Some(QueuedCheck {
            id: h.action_id.clone(),
            claimed,
            queued_at,
            timeout,
        });
        slot.send(Out::Check(h.message(true), tx, expiry));
    }

    // With barge-in off, a dispatched input is allowed to finish. A
    // proposal still in the backend queue has no such right. Retire its
    // generation before a correction so a stale click or refusal cannot
    // overtake the new utterance.
    fn pending_direct_decision(&self) -> bool {
        self.direct
            && (!self.held.is_empty()
                || self.queued_check.is_some()
                || self.model_active && self.direct_receipt.is_none())
    }

    fn speak_prefix(&mut self, prefix: String) {
        if !self.direct
            || !self.routes.output()
            || !(self.guidance || self.teaching)
            || self.waiting_for_input
            || self.hearing()
            || !self.model_active
        {
            return;
        }
        let Some(language) = self.voice_language.as_deref() else {
            return;
        };
        let Some(tail) = prefix
            .strip_prefix(&self.spoken_prefix)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            return;
        };
        if self.spoken_prefix.is_empty() {
            self.narration = Some(Narration::open(language, self.prepared.take()));
        }
        if self
            .narration
            .as_mut()
            .is_some_and(|n| n.append(tail.to_owned()))
        {
            self.spoken_prefix = prefix;
            mark_first_output(self);
        }
    }

    fn hearing(&self) -> bool {
        self.vad.is_speaking() && !self.discard_speech
    }

    fn accepts_transcript(&self, is_final: bool) -> bool {
        if self.discard_speech {
            return false;
        }
        if self.vad.is_speaking() && !is_final {
            return true;
        }
        self.awaiting_transcript || (!self.direct && !self.waiting_for_input)
    }

    fn bind_app(&mut self, text: &str) {
        self.app_receipt = None;
        self.requested_app = (self.app_lookup
            && self.direct
            && self.strict_frame
            && !self.teaching
            && !self.guidance)
            .then(|| crate::model::direct::apps::parse(text))
            .flatten();
    }

    fn accept_app(&mut self, action: &Action, id: &str, frame: u32) -> bool {
        let Some(requested) = self.requested_app.take() else {
            return false;
        };
        let accepted = self.app_lookup
            && self.direct
            && self.strict_frame
            && !self.hearing()
            && !self.teaching
            && !self.guidance
            && !self.usage.paused()
            && self.held.is_empty()
            && self.in_flight.is_empty()
            && self.queued_check.is_none()
            && requested.accepts(frame)
            && matches!(action, Action::LaunchApp{app} if app==&requested.app);
        if accepted {
            self.app_receipt = Some((id.to_owned(), frame, requested));
        }
        accepted
    }

    fn begin_turn(&mut self, now: u64) {
        self.requested_app = None;
        self.app_receipt = None;
        self.routes.begin_turn();
        if !self.spoken_prefix.is_empty() {
            if let Some(voice) = &mut self.narration {
                voice.seal();
            }
            self.spoken_prefix.clear();
        }
        if let Some(voice) = &mut self.narration {
            voice.finish_turn = false;
        }
        self.waiting_for_input = false;
        self.pending_speech_end = Some(now);
        self.pending_speech_end_action = Some(now);
        self.model_active = true;
    }

    /// Something is going on that a new turn of the user cuts short. Speech
    /// that is still being played counts, even if the model is done with it.
    fn busy(&self, now: u64) -> bool {
        self.model_active
            || self.queued_check.is_some()
            || self.direct_receipt.is_some()
            || !self.direct && !self.in_flight.is_empty()
            || !self.held.is_empty()
            || self.narration.is_some()
            || self.playback_until_us.is_some_and(|end| now < end)
    }
}

/// Outbound messages to the client go through a writer task so that a slow
/// client socket never stalls the loop.
#[derive(Debug)]
enum Out {
    Json(GatewayMsg),
    Check(GatewayMsg, oneshot::Sender<Instant>, Instant),
    Binary(Vec<u8>),
}

async fn write_out(
    mut sink: impl futures_util::Sink<Message> + Unpin,
    mut rx: mpsc::Receiver<Out>,
) {
    let json =
        |m: GatewayMsg| Message::Text(serde_json::to_string(&m).expect("serializable").into());
    while let Some(o) = rx.recv().await {
        let result = match o {
            Out::Json(m) => sink.send(json(m)).await,
            Out::Binary(b) => sink.send(Message::Binary(b.into())).await,
            Out::Check(m, claim, expiry) => {
                let msg = json(m);
                // Keep the check revocable until the sink is ready. No await
                // between claiming the check and handing it to the transport.
                if std::future::poll_fn(|cx| sink.poll_ready_unpin(cx))
                    .await
                    .is_err()
                {
                    break;
                }
                let now = Instant::now();
                if now >= expiry || claim.send(now).is_err() {
                    continue;
                }
                if sink.start_send_unpin(msg).is_err() {
                    break;
                }
                sink.flush().await
            }
        };
        if result.is_err() {
            break;
        }
    }
    let _ = sink.send(Message::Close(None)).await;
}

pub async fn run_session<S>(
    ws: WebSocketStream<S>,
    mut cfg: SessionConfig,
    session_id: String,
) -> anyhow::Result<LatencySummary>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let (mut sink, mut stream) = ws.split();

    // 1. Handshake: the first text message must be Hello.
    let (stream_cfg, instructions, strict_frame, voice_replies, audio_routes, app_lookup) = loop {
        match stream.next().await {
            Some(Ok(Message::Text(t))) => match serde_json::from_str::<ClientMsg>(&t)? {
                ClientMsg::Hello {
                    protocol,
                    stream: offered,
                    app_lookup,
                    audio_routes,
                    voice_replies,
                    instructions,
                    strict_frame,
                } => {
                    if protocol != PROTOCOL_VERSION {
                        let msg = GatewayMsg::Error {
                            note: None,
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
                    let voice_replies =
                        voice_replies && offered.audio.is_some() && cfg!(target_os = "macos");
                    break (
                        offered,
                        instructions,
                        strict_frame,
                        voice_replies,
                        audio_routes,
                        app_lookup,
                    );
                }
                other => anyhow::bail!("expected hello, got {other:?}"),
            },
            Some(Ok(Message::Ping(_) | Message::Pong(_))) => continue,
            Some(Ok(other)) => anyhow::bail!("expected hello, got {other:?}"),
            Some(Err(e)) => return Err(e.into()),
            None => anyhow::bail!("client closed before hello"),
        }
    };

    cfg.adapt_shortcuts(&stream_cfg.platform);

    // 2. Open the model session.
    let start = ModelInput::SessionStart {
        session_id: session_id.clone(),
        protocol: PROTOCOL_VERSION,
        stream: stream_cfg.clone(),
        instructions: instructions.clone(),
    };
    // Fresh-frame validation is a client capability. Model-specific planners
    // decide separately whether to offer multi-step or provisional actions.
    let strict_frame = strict_frame
        && cfg.semantic_safety
        && stream_cfg.platform.eq_ignore_ascii_case("macos")
        && instructions.as_deref().is_none_or(|s| s.trim().is_empty())
        && matches!(&cfg.backend, BackendConfig::Direct(_));
    let language = match &cfg.backend {
        BackendConfig::Direct(direct) if voice_replies && direct.speech_language != "off" => {
            Some(direct.speech_language.clone())
        }
        _ => None,
    };
    let app_lookup = app_lookup && strict_frame;
    let temporary = cfg.barge_in && strict_frame && stream_cfg.audio.is_some();
    let early_scroll = cfg.early_scroll && temporary;
    let early_navigation = cfg.early_navigation && temporary;
    let link = match cfg
        .backend
        .open_for_client(
            start,
            crate::model::DirectOptions {
                app_lookup,
                strict_frame,
                voice_replies: language.is_some(),
                speech_prefetch: cfg.speech_prefetch,
                early_scroll,
                early_navigation,
                visual_recall: cfg.visual_recall && strict_frame,
            },
        )
        .await
    {
        Ok(l) => l,
        Err(e) => {
            let message = format!("model backend unavailable: {e}");
            cfg.events.send(Event::ModelFailed {
                message: message.clone(),
                turn: false,
            });
            let msg = GatewayMsg::Error {
                note: None,
                message,
            };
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
    let (out_tx, out_rx) = mpsc::channel::<Out>(256);
    let writer = tokio::spawn(write_out(sink, out_rx));
    let _ = out_tx
        .send(Out::Json(GatewayMsg::Welcome {
            audio_routes,
            strict_frame,
            session_id: session_id.clone(),
            protocol: PROTOCOL_VERSION,
        }))
        .await;

    let mut st = session_state(cfg, &session_id, stream_cfg.geometry, link.review, rec);
    st.strict_frame = strict_frame;
    st.app_lookup = app_lookup;
    st.reading.allowed = early_scroll;
    st.reading.navigation = early_navigation;
    st.routes.negotiated = audio_routes;
    st.voice_language = language;

    let ModelLink {
        input: model_in,
        video: model_video,
        events: mut model_events,
        ..
    } = link;
    // Stay compatible with v1 peers when all optional preferences are off.
    if st.teaching || st.model_speed != ModelSpeed::Balanced {
        send_preferences(&mut st, &model_in).await;
    }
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
    st.narration = None;
    st.prepared = None;
    st.sync_check(true);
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

fn session_state(
    cfg: SessionConfig,
    session_id: &str,
    geometry: StreamGeometry,
    review: Option<crate::model::local::Review>,
    rec: Option<Recorder>,
) -> State {
    let mut safety = SafetyMonitor::new(cfg.policy.clone());
    safety.set_geometry(geometry);
    State {
        review,
        events: cfg.events,
        session_id: session_id.to_owned(),
        clock: SessionClock::start(),
        safety,
        semantic: cfg.semantic_safety.then(SemanticGuard::default),
        usage: Usage::new(cfg.budget_seconds, cfg.budget_tokens)
            .checkpoints(cfg.budget_checkpoints),
        teaching: cfg.teaching,
        guidance: false,
        spoken_follow_up: false,
        aside_guidance: None,
        spoken_correction: false,
        captions: captions::Style::default(),
        direct: matches!(cfg.backend, BackendConfig::Direct(_)),
        reading: reading::Reading::default(),
        app_lookup: false,
        requested_app: None,
        app_receipt: None,
        strict_frame: false,
        awaiting_transcript: false,
        waiting_for_input: false,
        discard_speech: false,
        model_speed: cfg.model_speed,
        require_generation: false,
        link_failed: false,
        finishing: None,
        marks: VecDeque::new(),
        marks_cleared: false,
        vad: Vad::new(cfg.vad.clone()),
        barge_in: cfg.barge_in,
        echo_guard_db: cfg.echo_guard_db,
        echo_tail_us: cfg.echo_tail_ms.saturating_mul(1000),
        playback_until_us: None,
        routes: audio_routes::Routes::default(),
        voice_language: None,
        prepared: None,
        narration: None,
        spoken_prefix: String::new(),
        voice_seq: 0,
        ws_audio_epoch: matches!(cfg.backend, BackendConfig::Ws { .. }).then_some(0),
        in_flight: HashMap::new(),
        queued_check: None,
        direct_receipt: None,
        budget_receipt: None,
        held: VecDeque::new(),
        closed_ids: HashSet::new(),
        workspace_tools: Vec::new(),
        workspace_pending: None,
        interrupt_id: 0,
        model_active: false,
        pending_speech_end: None,
        pending_speech_end_action: None,
        last_frame_seq: None,
        direct_screen: None,
        geometry,
        crop_requests: HashMap::new(),
        crop_images: HashMap::new(),
        crops: VecDeque::new(),
        lat: Latency::default(),
        rec,
    }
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
    let reporting = st.events.enabled() || st.usage.limited();
    let mut before_interrupt = 0;
    if let Some(report) = st.usage.token_message() {
        let _ = out.send(Out::Json(report)).await;
    }
    loop {
        let now = Instant::now();
        let queue_expired = st
            .queued_check
            .as_ref()
            .is_some_and(|q| now >= q.queued_at + q.timeout || st.usage.expired(now));
        st.sync_check(queue_expired || st.link_failed);
        if st.link_failed {
            let message =
                "Model control queue unavailable. Reconnect before continuing.".to_string();
            st.events.send(Event::ModelFailed {
                message: message.clone(),
                turn: false,
            });
            let _ = out
                .send(Out::Json(GatewayMsg::Cancel {
                    action_ids: Vec::new(),
                    reason: "model_unavailable".into(),
                }))
                .await;
            let _ = out
                .send(Out::Json(GatewayMsg::Error {
                    note: None,
                    message: message.clone(),
                }))
                .await;
            anyhow::bail!(message);
        }
        let deadline = st
            .direct_receipt
            .as_ref()
            .map(|(_, until)| *until)
            .or_else(|| st.queued_check.as_ref().map(|q| q.queued_at + q.timeout));
        if deadline.is_some_and(|until| now >= until) {
            // Do not guess whether the action ran. Discard the deferred
            // correction, reject late results, and never replay on resume.
            if let Some((id, _)) = st.direct_receipt.take() {
                st.in_flight.remove(&id);
                st.closed_ids.insert(id);
            }
            before_interrupt = model_events.len();
            st.usage.resume_work = false;
            st.finishing = None;
            interrupt(st, "action_timeout", model_in, out).await;
            let _ = out
                .send(Out::Json(GatewayMsg::Error {
                    note: None,
                    message: "操作回执超时，已停手。操作结果未知，请核对画面后重新说明任务。"
                        .into(),
                }))
                .await;
            continue;
        }
        if reporting {
            let token_pause_due = st.usage.token_pause_due();
            if let Some(report) = st.usage.tick(now) {
                if st.usage.paused() {
                    // Never auto-resume an utterance whose final transcript
                    // was not accepted by the gateway before the deadline.
                    let incomplete = st.direct && (st.hearing() || st.awaiting_transcript);
                    st.usage.resume_work = st.model_active && !incomplete;
                    st.finishing = st.usage.resume_work.then_some(FinishingTurn {
                        generation: st.interrupt_id,
                        text_pending: token_pause_due,
                    });
                    st.require_generation = true;
                    st.vad.close();
                    st.discard_speech = false;
                    model_video.try_take();
                    if let Some(review) = &mut st.review {
                        review.forget();
                    }
                    let reason = if incomplete {
                        "incomplete_speech"
                    } else {
                        "budget"
                    };
                    interrupt(st, reason, model_in, out).await;
                    // A successful result can trigger another request while acting.
                    // Enqueue the interrupt first, then settle the dispatched ID.
                    if let Some(result) = st.budget_receipt.take() {
                        on_client(st, ClientMsg::ActionResult(result), model_in, out).await;
                    }
                    if incomplete {
                        assistant_text(
                            st,
                            "暂停时还没听完。恢复额度后请再说一次。".into(),
                            true,
                            out,
                        )
                        .await;
                    }
                    st.crop_requests.clear();
                    st.crop_images.clear();
                    st.crops.clear();
                }
                let _ = out.send(Out::Json(report)).await;
                for notice in st.usage.notices() {
                    let _ = out.send(Out::Json(notice)).await;
                }
                continue;
            }
        }
        tokio::select! {
            slot = out.reserve(), if st.ready_check() => {
                let Ok(slot) = slot else { return Ok(()) };
                let h = st.held.front().unwrap();
                if st.stale_checkbox(&h.action_id, h.frame_seq) {
                    drop(slot);
                    let h = st.held.pop_front().unwrap();
                    refuse(st, h.action_id, ActionStatus::Stale, "checkbox screen changed", model_in).await;
                } else {
                    st.queue_check(slot);
                }
            }
            _ = tokio::time::sleep_until(deadline.unwrap_or_else(Instant::now)), if deadline.is_some() => {}
            _ = tokio::time::sleep_until(st.usage.wake_at()), if reporting && !st.usage.paused() => {}
            msg = stream.next() => {
                let Some(msg) = msg else { return Ok(()) };
                // Input can win a select on the exact deadline. Drop media here;
                // on_client also checks the deadline after decoding a control.
                if !st.usage.paused() && st.usage.expired(Instant::now()) {
                    if let Message::Text(t) = msg? {
                        if let Ok(m) = serde_json::from_str::<ClientMsg>(&t) {
                            on_client(st, m, model_in, out).await;
                        }
                    }
                    continue;
                }
                // A correction can close and start a turn in the same select
                // branch. The FIFO prefix already queued cannot be its reply.
                let queued = model_events.len();
                let generation = st.interrupt_id;
                let waiting = st.waiting_for_input;
                let hearing = st.hearing();
                match msg? {
                    Message::Binary(_) if st.usage.paused() => {},
                    Message::Binary(b) => match MediaPacket::decode(&b) {
                        Ok(p) => on_media(st, p, model_in, model_video, out).await,
                        Err(e) => warn!("bad media packet from client: {e}"),
                    },
                    Message::Text(t) => match serde_json::from_str::<ClientMsg>(&t) {
                        Ok(m) => on_client(st, m, model_in, out).await,
                        Err(e) => warn!("bad client message at line {} column {}", e.line(), e.column()),
                    },
                    Message::Close(_) => return Ok(()),
                    _ => {}
                }
                if generation != st.interrupt_id
                    || waiting && (!st.waiting_for_input || !hearing && st.hearing())
                {
                    before_interrupt = queued;
                }
            }
            // The voice helper owns only a private, bounded PCM channel. A
            // stop drops its receiver and child together, even during startup.
            chunk = async { st.narration.as_mut().unwrap().next().await }, if st.narration.is_some() => {
                if st.usage.paused() || st.usage.expired(Instant::now()) || st.waiting_for_input {
                    st.narration = None;
                    continue;
                }
                if let Some(mut audio) = chunk {
                    audio.seq = st.voice_seq;
                    audio.ts_us = st.clock.now_us();
                    st.voice_seq = st.voice_seq.wrapping_add(1);
                    play(st, audio, out).await;
                } else if st.narration.take().is_some_and(|voice| voice.finish_turn) {
                    turn_done(st, out).await;
                }
            }
            ev = model_events.recv() => {
                if before_interrupt > 0 {
                    before_interrupt -= 1;
                    // Tagged work follows the normal cancellation path. Never
                    // drop usage reports, backend failures or required receipts.
                    if matches!(ev, Some(ModelEvent::Audio { .. } | ModelEvent::Output(
                        ModelOutput::Text { .. } | ModelOutput::UserTranscript { .. }
                        | ModelOutput::TurnDone { after_interrupt: None }
                    ))) {
                        continue;
                    }
                }
                // Token reports may precede the final text of the same response.
                // Keep that text available, never its actions, tools or audio.
                let paused = st.usage.paused() || st.usage.expired(Instant::now());
                match ev {
                    Some(ModelEvent::CheckBudget { revision, after_interrupt }) => {
                        if st.direct && !paused && after_interrupt == st.interrupt_id {
                            to_model(st, model_in, ModelIn::ContinueDecision(revision)).await;
                        }
                    }
                    Some(ModelEvent::DirectSketch { after_interrupt, annotations, english }) => {
                        // Check the charge and cancellation once for the entire figure.
                        // Never forward a success caption on its own after a pause.
                        if st.direct && !paused && !st.waiting_for_input && after_interrupt == st.interrupt_id {
                            show_sketch(st, annotations, english, out).await;
                        }
                    }
                    Some(ModelEvent::DirectError { after_interrupt, message, note }) => {
                        let finishing = paused && st.finishing.as_mut().is_some_and(|turn| {
                            turn.generation == after_interrupt && std::mem::take(&mut turn.text_pending)
                        });
                        if finishing || after_interrupt == st.interrupt_id && !st.usage.paused() {
                            if st.direct && !paused && st.strict_frame && !st.waiting_for_input &&
                                !st.teaching && !st.usage.paused() && st.in_flight.is_empty() &&
                                st.held.is_empty() && st.workspace_pending.is_none() &&
                                kotodama_proto::direct_pause_summary(&message).is_some() && note.is_some() {
                                mark_first_output(st);
                                let _=out.send(Out::Json(GatewayMsg::Error{message, note})).await;
                            } else {
                                on_model(st, ModelOutput::Error { message }, model_in, out).await;
                            }
                        }
                    }
                    // Account for billed requests that finished while paused.
                    Some(ModelEvent::Output(o @ ModelOutput::TokenUsage { .. })) =>
                        on_model(st, o, model_in, out).await,
                    Some(ModelEvent::Output(ModelOutput::Text {text, is_final: true})) if paused => {
                        if let Some(turn) = &mut st.finishing {
                            // v1 text is unversioned. Bound the exception to the
                            // last answer following a charge and close it on stop.
                            if std::mem::take(&mut turn.text_pending) {
                                assistant_text(st, text, true, out).await;
                            }
                        }
                    }
                    Some(ModelEvent::Output(ModelOutput::TurnDone {after_interrupt:Some(id)})
                        | ModelEvent::DirectVoice { after_interrupt: id, .. })
                        if paused && (st.finishing.as_ref().is_some_and(|t| t.generation == id)
                            || !st.usage.paused() && st.interrupt_id == id) => {
                        st.finishing = None;
                        st.model_active = false;
                        st.usage.resume_work = false;
                        if let Some(r) = &st.rec {
                            r.event(RecordEvent::TurnDone { gw_us: st.clock.now_us() });
                        }
                        let _ = out.send(Out::Json(GatewayMsg::TurnDone)).await;
                    }
                    Some(ModelEvent::Output(_) | ModelEvent::Audio { .. } | ModelEvent::DirectVoice { .. }) if paused => {},
                    Some(ModelEvent::DirectVoiceExpired { after_interrupt }) => {
                        if !paused && after_interrupt == st.interrupt_id && st.direct {
                            expire_narration(st, out).await;
                        }
                    }
                    Some(ModelEvent::DirectProgressVoice { after_interrupt, text }) => {
                        if !paused && st.direct && st.model_active && !st.waiting_for_input
                            && after_interrupt == st.interrupt_id && !st.hearing()
                            && st.routes.output() && st.narration.is_none() {
                            if let Some(language)=st.voice_language.as_deref() {
                                let mut status=Narration::start(text,language,st.prepared.take());
                                // The next decision may already be in flight.
                                // Finishing this short clip must not end it.
                                status.finish_turn=false;
                                st.narration=Some(status);
                            }
                        }
                    }
                    Some(ModelEvent::DirectSentence {after_interrupt, prefix}) => {
                        if !paused && after_interrupt == st.interrupt_id {
                            st.speak_prefix(prefix);
                        }
                    }
                    Some(ModelEvent::DirectVoice { after_interrupt, text }) => {
                        if st.waiting_for_input || after_interrupt != st.interrupt_id {
                            continue;
                        }
                        if let Some(language) = st.voice_language.as_ref().filter(|_|st.routes.output()) {
                            st.model_active = false;
                            st.awaiting_transcript = false;
                            if st.spoken_prefix.is_empty() {
                                st.narration = Some(Narration::start(text, language, st.prepared.take()));
                            } else if let Some(n) = &mut st.narration {
                                // The final answer includes any sentences already in the pipe.
                                if let Some(tail) = text.strip_prefix(&st.spoken_prefix).map(str::trim) {
                                    if !tail.is_empty() { n.append(tail.to_owned()); }
                                }
                                n.seal();
                                st.spoken_prefix.clear();
                            } else {
                                turn_done(st,out).await;
                            }
                        } else {
                            turn_done(st, out).await;
                        }
                    }
                    Some(ModelEvent::Output(o)) => on_model(st, o, model_in, out).await,
                    Some(ModelEvent::Audio { .. }) if st.waiting_for_input || !st.routes.output() => {},
                    Some(ModelEvent::Audio { audio_epoch, chunk: a }) => {
                        // Check before touching latency, playback, VAD or turn
                        // state. Legacy PCM cannot prove its origin after a cut.
                        let current = st.ws_audio_epoch.unwrap_or(st.interrupt_id);
                        if audio_epoch.map_or(st.interrupt_id != 0, |epoch| epoch != current) {
                            continue;
                        }
                        if a.duration_us() == 0 { continue; }
                        mark_first_output(st);
                        play(st, a, out).await;
                    }
                    Some(ModelEvent::Closed(reason)) => {
                        let message = reason.unwrap_or_else(|| "model session ended".into());
                        st.events.send(Event::ModelFailed { message: message.clone(), turn: false });
                        let _ = out.send(Out::Json(GatewayMsg::Error { note: None, message: message.clone() })).await;
                        anyhow::bail!(message);
                    }
                    None => {
                        st.events.send(Event::ModelFailed { message: "model session ended".into(), turn: false });
                        anyhow::bail!("model session ended");
                    }
                }
            }
        }
    }
}

async fn play(st: &mut State, a: kotodama_proto::AudioChunk, out: &mpsc::Sender<Out>) {
    // Echo protection and barge-in include speech already queued on the client.
    let now = st.clock.now_us();
    let start = st.playback_until_us.unwrap_or(now).max(now);
    st.playback_until_us = Some(start.saturating_add(a.duration_us()));
    let _ = out
        .send(Out::Binary(MediaPacket::AudioOut(a).encode()))
        .await;
}

async fn expire_narration(st: &mut State, out: &mpsc::Sender<Out>) {
    let now = st.clock.now_us();
    let pending = st.narration.take();
    st.spoken_prefix.clear();
    // No action cancel is ever sent. Older clients interpret an empty
    // cancellation as a whole-turn stop, so never mix it with work.
    if st.playback_until_us.is_some_and(|until| until > now)
        && st.in_flight.is_empty()
        && st.held.is_empty()
        && st.queued_check.is_none()
        && st.workspace_pending.is_none()
    {
        st.playback_until_us = Some(now);
        let _ = out
            .send(Out::Json(GatewayMsg::Cancel {
                reason: kotodama_proto::collaboration::STALE_NARRATION.into(),
                action_ids: Vec::new(),
            }))
            .await;
    }
    // A streaming prefix is still waiting for its validated final answer.
    // A sealed answer has already consumed TurnDone and must finish once.
    if pending.is_some_and(|n| n.finish_turn) {
        turn_done(st, out).await;
    }
}

async fn turn_done(st: &mut State, out: &mpsc::Sender<Out>) {
    st.requested_app = None;
    st.app_receipt = None;
    st.prepared = None;
    if !st.spoken_prefix.is_empty() {
        st.narration = None;
        st.spoken_prefix.clear();
    }
    st.awaiting_transcript = false;
    st.workspace_pending = None;
    st.model_active = false;
    if let Some(r) = &st.rec {
        r.event(RecordEvent::TurnDone {
            gw_us: st.clock.now_us(),
        });
    }
    let _ = out.send(Out::Json(GatewayMsg::TurnDone)).await;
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
async fn to_model(st: &mut State, model_in: &mpsc::Sender<ModelIn>, m: ModelIn) -> bool {
    if st.link_failed {
        return false;
    }
    if matches!(m, ModelIn::Audio(_)) {
        // Reserve room for VAD, cancellation, preferences and action results.
        return model_in.capacity() > 16 && model_in.try_send(m).is_ok();
    }
    let m = match (st.ws_audio_epoch.as_mut(), m) {
        (
            Some(epoch),
            ModelIn::Control(
                control @ (ModelInput::UserText { .. }
                | ModelInput::SpeechEnd { .. }
                | ModelInput::Interrupt { .. }
                | ModelInput::ResumeBudget),
            ),
        ) => {
            *epoch += 1;
            ModelIn::WsBoundary {
                control,
                audio_epoch: *epoch,
            }
        }
        (_, other) => other,
    };
    st.link_failed = model_in
        .send_timeout(m, Duration::from_millis(250))
        .await
        .is_err();
    !st.link_failed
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
            if let Some(review) = &mut st.review {
                review.observe(&f);
            }
            if st.strict_frame {
                use std::hash::{DefaultHasher, Hash, Hasher};
                let mut state = DefaultHasher::new();
                (f.width, f.height, &f.jpeg).hash(&mut state);
                let fingerprint = state.finish();
                if st.direct_screen.is_none_or(|(_, old)| old != fingerprint) {
                    st.direct_screen = Some((f.seq, fingerprint));
                }
            }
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
            if !st.routes.input() {
                return;
            }
            let echo = st
                .playback_until_us
                .is_some_and(|end| now < end.saturating_add(st.echo_tail_us));
            st.vad
                .set_boost_db(if echo { st.echo_guard_db } else { 0.0 });
            let vad_ev = st.vad.push(now, a.duration_us(), &a.samples);
            if st.discard_speech {
                if matches!(vad_ev, Some(VadEvent::SpeechEnd { .. })) {
                    st.discard_speech = false;
                }
                return;
            }
            if let Some(r) = &st.rec {
                r.audio(now, &a);
            }
            to_model(st, model_in, ModelIn::Audio(a)).await;
            match vad_ev {
                Some(VadEvent::SpeechStart { .. }) => {
                    // Retire queued checks before the VAD notification can block.
                    st.sync_check(true);
                    st.awaiting_transcript = false;
                    st.marks_cleared = false;
                    st.spoken_correction = st.busy(now) || st.workspace_pending.is_some();
                    st.start_reading();
                    st.spoken_follow_up |= st.guidance;
                    st.guidance = false;
                    if !st.direct && !st.spoken_correction {
                        if let Some(guard) = &mut st.semantic {
                            guard.user_text("");
                        }
                    }
                    let _ = out
                        .send(Out::Json(GatewayMsg::Vad {
                            speaking: true,
                            ts_us: now,
                        }))
                        .await;
                    if let Some(r) = &st.rec {
                        r.event(RecordEvent::SpeechStart { gw_us: now });
                    }
                    if st.barge_in && st.busy(now) || st.pending_direct_decision() {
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
        MediaPacket::AudioOut(_) | MediaPacket::TaggedAudioOut { .. } => {
            debug!("client sent audio_out; ignored")
        }
    }
}

/// End the visible/recorded segment even when its audio is being discarded.
async fn close_segment(st: &State, now: u64, out: &mpsc::Sender<Out>) {
    let _ = out
        .send(Out::Json(GatewayMsg::Vad {
            speaking: false,
            ts_us: now,
        }))
        .await;
    if let Some(r) = &st.rec {
        r.event(RecordEvent::SpeechEnd { gw_us: now });
    }
}

async fn speech_ended(st: &mut State, model_in: &mpsc::Sender<ModelIn>, out: &mpsc::Sender<Out>) {
    let now = st.clock.now_us();
    close_segment(st, now, out).await;
    st.end_reading(model_in).await;
    st.begin_turn(now);
    st.awaiting_transcript = true;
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

/// Drain approved actions in order, stopping at the next review. The time
/// limit can expire inside an expensive target check or while the client is
/// slow to read. Reserve capacity first and keep unsent actions in the queue
/// so the budget interrupt can cancel them and report their results.
async fn flush_actions(st: &mut State, out: &mpsc::Sender<Out>) {
    while let Some(h) = st.held.front() {
        if st.ready_check() {
            // Wait for capacity in select! so Stop can still retire this check.
            if let Ok(slot) = out.try_reserve() {
                st.queue_check(slot);
            }
            return;
        }
        let Ok(slot) = out.reserve().await else {
            return;
        };
        if st.usage.expired(Instant::now()) {
            return;
        }
        if let Some((action, reason)) = &h.ask {
            slot.send(Out::Json(GatewayMsg::ConfirmAction {
                action_id: h.action_id.clone(),
                action: action.clone(),
                reason: reason.clone(),
            }));
            return;
        }
        let h = st.held.pop_front().unwrap();
        let deadline = st
            .direct
            .then(|| Instant::now() + receipt_timeout(&h.action));
        st.dispatched(h.action_id.clone(), st.clock.now_us(), deadline);
        slot.send(Out::Json(h.message(false)));
    }
}

/// Stops the model and drops everything queued on the client.
async fn interrupt(
    st: &mut State,
    reason: &str,
    model_in: &mpsc::Sender<ModelIn>,
    out: &mpsc::Sender<Out>,
) {
    let now = st.clock.now_us();
    // A direct worker can finish before the gateway observes TurnDone.
    // Keep a completed reference across mute only after both sides agree.
    // The client, recording and external backends still see the real reason.
    let input_lost = reason == "audio_input_lost";
    let model_reason = if input_lost
        || (st.direct
            && reason == STOP_MUTED
            && (st.busy(now)
                || st.hearing()
                || st.awaiting_transcript
                || st.workspace_pending.is_some()
                || st.usage.paused()))
    {
        "user_stop"
    } else {
        reason
    };
    st.requested_app = None;
    st.app_receipt = None;
    st.lat.interrupts += 1;
    st.sync_check(true);
    st.direct_receipt = None;
    st.awaiting_transcript = false;
    st.waiting_for_input = true;
    st.pending_speech_end = None;
    st.pending_speech_end_action = None;
    st.workspace_pending = None;
    st.model_active = false;
    if !matches!(
        reason,
        "new_user_text" | "barge_in" | "budget" | "mode_change"
    ) {
        st.aside_guidance = None;
    }
    if reason != "barge_in" {
        st.spoken_follow_up = false;
        st.spoken_correction = false;
        if st.hearing() {
            st.discard_speech = true;
            close_segment(st, now, out).await;
        }
        // Mute and unplug are hard microphone boundaries. Do not wait on
        // reopening, or commit a truncated utterance with ModelInput::SpeechEnd.
        // Ordinary stops discard through silence, but reset any sub-VAD onset.
        if input_lost || reason == STOP_MUTED || !st.vad.is_speaking() {
            st.vad.close();
            st.discard_speech = false;
        }
    }
    st.narration = None;
    st.prepared = None;
    st.spoken_prefix.clear();
    // Cancel cuts playback short. It cannot start or extend an echo tail.
    st.playback_until_us = st.playback_until_us.map(|end| end.min(now));
    let cancelled = st.in_flight.len() + st.held.len() + usize::from(st.queued_check.is_some());
    // Also acknowledge every idle Stop, before potentially backpressured model I/O.
    // Keep the budget UI while discarding a partial or unreviewed utterance.
    let client_reason = if reason == "incomplete_speech" {
        "budget"
    } else {
        reason
    };
    let _ = out
        .send(Out::Json(GatewayMsg::Cancel {
            action_ids: Vec::new(),
            reason: client_reason.into(),
        }))
        .await;
    // Actions held back never reached the client: answer them here.
    if let Some(q) = st.queued_check.take() {
        refuse(st, q.id, ActionStatus::Cancelled, reason, model_in).await;
    }
    for h in std::mem::take(&mut st.held) {
        refuse(st, h.action_id, ActionStatus::Cancelled, reason, model_in).await;
    }
    if let Some(r) = &st.rec {
        r.event(RecordEvent::Interrupt {
            gw_us: now,
            reason: reason.into(),
        });
    }
    st.interrupt_id += 1;
    let interrupt_id = st.interrupt_id;
    to_model(
        st,
        model_in,
        ModelIn::Control(ModelInput::Interrupt {
            ts_us: now,
            reason: model_reason.into(),
            interrupt_id,
        }),
    )
    .await;
    debug!(session = %st.session_id, cancelled, "interrupt: {reason}");
}

async fn send_preferences(st: &mut State, model_in: &mpsc::Sender<ModelIn>) {
    let preferences = ModelInput::Preferences {
        teaching: st.teaching,
        model_speed: st.model_speed,
    };
    to_model(st, model_in, ModelIn::Control(preferences)).await;
}

/// Cosmetic changes never send a desktop action or answer a review.
async fn caption_command(st: &mut State, cmd: captions::Command, out: &mpsc::Sender<Out>) {
    let (style, answer) = st.captions.change(cmd);
    if let Some(style) = style {
        let _ = out.send(Out::Json(style)).await;
    }
    assistant_text(st, answer.to_owned(), true, out).await;
    if !st.busy(st.clock.now_us()) {
        let _ = out.send(Out::Json(GatewayMsg::TurnDone)).await;
    }
}

fn typed_stop(m: &ClientMsg) -> bool {
    matches!(m, ClientMsg::UserText { text, .. } if kotodama_proto::stop_request(text))
}

async fn on_client(
    st: &mut State,
    m: ClientMsg,
    model_in: &mpsc::Sender<ModelIn>,
    out: &mpsc::Sender<Out>,
) {
    let now = st.clock.now_us();
    let paused = st.usage.paused();
    let pause_due = !paused && st.usage.expired(Instant::now());
    // Paused input never starts a new turn. A stop, including at the exact
    // deadline, must still disarm the work that ContinueBudget would resume.
    let m = if (paused || pause_due) && typed_stop(&m) {
        ClientMsg::Stop {
            ts_us: now,
            reason: None,
        }
    } else {
        m
    };
    if let ClientMsg::AudioRoute { input, output } = m {
        audio_routes::change(st, input, output, model_in, out).await;
        return;
    }
    if pause_due && !matches!(m, ClientMsg::Stop { .. }) {
        // The budget tick runs before any further client input.
        if let ClientMsg::ActionResult(result) = m {
            st.budget_receipt = Some(result);
        }
        return;
    }
    if paused
        && !matches!(
            m,
            ClientMsg::ContinueBudget
                | ClientMsg::Ping { .. }
                | ClientMsg::Stop { .. }
                | ClientMsg::ActionResult(_)
        )
    {
        return;
    }
    match m {
        ClientMsg::ContinueBudget => {
            if !st.usage.paused() {
                return;
            }
            if st.usage.resume_work {
                let resume = match (st.direct, st.last_frame_seq) {
                    (true, Some(last_frame_seq)) => ModelIn::DirectResumeBudget { last_frame_seq },
                    _ => ModelIn::Control(ModelInput::ResumeBudget),
                };
                if !to_model(st, model_in, resume).await {
                    return;
                }
            }
            let resumed_at = Instant::now();
            if st.usage.resume(resumed_at) {
                st.finishing = None;
                st.model_active = std::mem::take(&mut st.usage.resume_work);
                if st.model_active {
                    st.waiting_for_input = false;
                }
                if let Some(report) = st.usage.token_message() {
                    let _ = out.send(Out::Json(report)).await;
                }
                let _ = out.send(Out::Json(st.usage.message(resumed_at))).await;
            }
        }
        ClientMsg::WorkspaceTools { mut tools } => {
            let focus = st.direct && st.strict_frame && st.app_lookup;
            tools.retain(|n| !matches!(n.as_str(), "inspect_focus" | "inspect_document") || focus);
            let limit = 8
                + usize::from(tools.iter().any(|n| n == "inspect_focus"))
                + usize::from(tools.iter().any(|n| n == "inspect_document"));
            if st.workspace_tools.is_empty() && tools.len() <= limit {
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
        ClientMsg::AudioRoute { .. } => unreachable!("handled before budget gating"),
        ClientMsg::Hello { .. } => warn!("duplicate hello ignored"),
        ClientMsg::UserText { text, receipt, .. } => {
            let cmd = text.trim();
            let style = captions::parse(cmd);
            let clear = kotodama_proto::clear_annotations_request(cmd);
            let status = st.direct && crate::model::direct::progress_request(cmd);
            let live_status = status && !st.hearing() && !st.awaiting_transcript && st.model_active;
            if style.is_none() && !clear && !live_status {
                // A tracked correction can block on TextAccepted.
                st.sync_check(true);
            }
            // This is ordered with budget pauses on the same output pipe.
            // Dropped writes never get a receipt, including at the deadline.
            if let Some(receipt) = receipt {
                let _ = out
                    .send(Out::Json(GatewayMsg::TextAccepted { receipt }))
                    .await;
            }
            if live_status {
                // The worker counts matching receipts. Do not close a pending
                // action, advance its epoch, or change a review while asking.
                to_model(
                    st,
                    model_in,
                    ModelIn::DirectText {
                        text,
                        last_frame_seq: st.last_frame_seq,
                    },
                )
                .await;
                return;
            }
            if let Some(style) = style {
                caption_command(st, style, out).await;
                return;
            }
            if clear {
                // A clear is local and does not cancel an unrelated desktop task.
                st.marks_cleared = true;
                let _ = out
                    .send(Out::Json(GatewayMsg::Annotation {
                        annotation: Annotation::default(),
                    }))
                    .await;
                // Keep the legacy JSON/CLI completion. A tracked clear is
                // already acknowledged and must not end a later typed turn.
                if receipt.is_none() && !st.busy(now) {
                    let _ = out.send(Out::Json(GatewayMsg::TurnDone)).await;
                }
                return;
            }
            let mode = match cmd {
                "/teach" => Some((true, st.model_speed, "教学模式已开启，只做标注和说明。")),
                "/act" => Some((
                    false,
                    st.model_speed,
                    "已退出教学模式，按当前会话权限操作。",
                )),
                "/speed fast" => Some((st.teaching, ModelSpeed::Fast, "模型已切换到快速档。")),
                "/speed balanced" => {
                    Some((st.teaching, ModelSpeed::Balanced, "模型已切换到均衡档。"))
                }
                "/speed thorough" => {
                    Some((st.teaching, ModelSpeed::Thorough, "模型已切换到深入档。"))
                }
                _ => None,
            };
            if let Some((teaching, speed, message)) = mode {
                if st.busy(now)
                    || st.teaching != teaching
                    || st.workspace_pending.is_some()
                    || st.vad.is_speaking()
                {
                    interrupt(st, "mode_change", model_in, out).await;
                    st.require_generation = true;
                }
                if !teaching && st.teaching {
                    st.guidance = false;
                    st.spoken_follow_up = false;
                }
                st.teaching = teaching;
                st.model_speed = speed;
                send_preferences(st, model_in).await;
                if st.link_failed {
                    return;
                }
                let _ = out
                    .send(Out::Json(GatewayMsg::Preferences {
                        teaching,
                        model_speed: speed,
                    }))
                    .await;
                let _ = out
                    .send(Out::Json(GatewayMsg::AssistantText {
                        text: message.into(),
                        is_final: true,
                    }))
                    .await;
                let _ = out.send(Out::Json(GatewayMsg::TurnDone)).await;
                return;
            }
            let correction = st.busy(now) || st.workspace_pending.is_some() || st.hearing();
            let mut previous = st.guidance || st.spoken_follow_up;
            st.awaiting_transcript = false;
            st.spoken_follow_up = false;
            st.spoken_correction = false;
            let pause = st.direct && crate::model::direct::pause_request(cmd);
            let retry = st.direct && crate::model::direct::resume_request(cmd);
            let side = st.direct && crate::model::direct::side_question(cmd);
            if side {
                st.aside_guidance.get_or_insert(previous);
            } else if retry {
                if let Some(original) = st.aside_guidance.take() {
                    previous = original;
                }
            } else if !pause && !status {
                st.aside_guidance = None;
            }
            st.guidance = if status || retry || pause {
                previous
            } else if correction {
                crate::model::direct::guidance_correction(cmd, previous)
            } else {
                crate::model::direct::guidance_after(cmd, previous)
            };
            if let Some(guard) = &mut st.semantic {
                // A completed tutorial can still supply the target of "click
                // that one". Carry review categories, never a permission.
                if correction
                    || retry
                    || pause
                    || status
                    || side
                    || st.direct && crate::model::direct::follow_up(cmd)
                {
                    guard.correction(&text);
                } else {
                    guard.user_text(&text);
                }
            }
            if let Some(r) = &st.rec {
                r.event(RecordEvent::UserText {
                    gw_us: now,
                    text: text.clone(),
                });
            }
            // Direct finishes a standalone stop locally. Cancel dispatched
            // actions first, even when ordinary corrections cannot barge in.
            if st.workspace_pending.is_some()
                || st.hearing()
                || st.pending_direct_decision()
                || st.busy(now)
                    && (st.barge_in
                        || st.guidance
                        || pause
                        || st.direct && crate::model::direct::stop_request(cmd))
            {
                interrupt(st, "new_user_text", model_in, out).await;
            }
            st.marks_cleared = false;
            st.begin_turn(now);
            st.bind_app(cmd);
            let input = if st.direct {
                ModelIn::DirectText {
                    text,
                    last_frame_seq: st.last_frame_seq,
                }
            } else {
                ModelIn::Control(ModelInput::UserText { text, ts_us: now })
            };
            to_model(st, model_in, input).await;
        }
        ClientMsg::ActionResult(mut r) => {
            st.sync_check(false);
            if st
                .direct_receipt
                .as_ref()
                .is_some_and(|(id, _)| *id == r.action_id)
            {
                st.direct_receipt = None;
            }
            if let Some(sent) = st.in_flight.remove(&r.action_id) {
                st.lat.action_roundtrip.push(now.saturating_sub(sent));
            } else if st.direct || st.usage.paused() || st.closed_ids.contains(&r.action_id) {
                // In particular, a direct action waiting for review has not
                // run yet. Its id cannot serve as a completion receipt.
                return;
            }
            st.closed_ids.insert(r.action_id.clone());
            if let Some(rec) = &st.rec {
                rec.event(RecordEvent::ActionResult {
                    gw_us: now,
                    result: r.clone(),
                });
            }
            // in_flight above proves this was dispatched. A duplicate, held
            // action, interrupted turn or unrelated receipt cannot rearm it.
            if st
                .app_receipt
                .as_ref()
                .is_some_and(|(id, _, _)| *id == r.action_id)
            {
                let (_, frame, cmd) = st.app_receipt.take().unwrap();
                st.requested_app = cmd.next(frame, &r);
            }
            // Local receipt checks compare timestamps with the original video
            // stream. Only the external model protocol uses gateway time.
            if !st.direct {
                r.ts_us = now;
            }
            to_model(st, model_in, ModelIn::Control(ModelInput::ActionResult(r))).await;
        }
        ClientMsg::ConfirmReply {
            action_id,
            approved,
        } => {
            // Only the first one has been asked about. An answer to anything else is late.
            if st.ready_check() || st.held.front().is_none_or(|h| h.action_id != action_id) {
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
                if st.stale_checkbox(&action_id, st.held.front().and_then(|h| h.frame_seq)) {
                    st.held.pop_front();
                    refuse(
                        st,
                        action_id,
                        ActionStatus::Stale,
                        "checkbox changed during review",
                        model_in,
                    )
                    .await;
                    return;
                }
                if st
                    .review
                    .as_ref()
                    .is_some_and(|review| !review.still_visible(&action_id))
                {
                    st.held.pop_front();
                    refuse(
                        st,
                        action_id,
                        ActionStatus::Stale,
                        "text target changed while awaiting approval",
                        model_in,
                    )
                    .await;
                    return;
                }
                st.held.front_mut().unwrap().ask = None;
                flush_actions(st, out).await;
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
            st.usage.resume_work = false;
            st.finishing = None;
            let reason = reason.unwrap_or_else(|| "user_stop".into());
            interrupt(st, &reason, model_in, out).await;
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

async fn assistant_text(st: &State, text: String, is_final: bool, out: &mpsc::Sender<Out>) {
    if is_final {
        if let Some(r) = &st.rec {
            r.event(RecordEvent::AssistantText {
                gw_us: st.clock.now_us(),
                text: text.clone(),
            });
        }
    }
    let _ = out
        .send(Out::Json(GatewayMsg::AssistantText { text, is_final }))
        .await;
}

fn admit_marks(marks: &mut VecDeque<u64>, now: u64, count: usize) -> bool {
    while marks
        .front()
        .is_some_and(|t| now.saturating_sub(*t) >= 1_000_000)
    {
        marks.pop_front();
    }
    if count == 0 || count > 32usize.saturating_sub(marks.len()) {
        return false;
    }
    marks.extend(std::iter::repeat_n(now, count));
    true
}

async fn show_sketch(
    st: &mut State,
    annotations: Vec<Annotation>,
    english: bool,
    out: &mpsc::Sender<Out>,
) {
    if st.marks_cleared
        || annotations.is_empty()
        || annotations.len() > 12
        || annotations
            .iter()
            .any(|a| a.validate(st.geometry.stream).is_err())
    {
        return;
    }
    mark_first_output(st);
    if !admit_marks(&mut st.marks, st.clock.now_us(), annotations.len()) {
        let msg = if english {
            "Too many marks at once. Please try again shortly."
        } else {
            "标注太密集，这次没有画出来。请稍后再试。"
        };
        assistant_text(st, msg.into(), true, out).await;
        return;
    }
    for annotation in annotations {
        if out
            .send(Out::Json(GatewayMsg::Annotation { annotation }))
            .await
            .is_err()
        {
            return;
        }
    }
    let message = if english {
        "Sketch ready. Say “clear annotations” to dismiss it."
    } else {
        "画好了。说“清除标注”就能清掉。"
    };
    assistant_text(st, message.into(), true, out).await;
}

async fn on_model(
    st: &mut State,
    o: ModelOutput,
    model_in: &mpsc::Sender<ModelIn>,
    out: &mpsc::Sender<Out>,
) {
    let now = st.clock.now_us();
    // v1 captions have no interrupt id. Reject impossible timing before any
    // activity, latency, semantic review, recording or UI state is changed.
    match &o {
        ModelOutput::UserTranscript { is_final, .. } if !st.accepts_transcript(*is_final) => return,
        ModelOutput::Text { .. }
        | ModelOutput::TurnDone {
            after_interrupt: None,
        } if st.waiting_for_input => return,
        _ => {}
    }
    // Sent before the model heard of the last interrupt.
    let outdated = matches!(
        &o,
        ModelOutput::Action { after_interrupt: Some(n), .. }
        | ModelOutput::TurnDone { after_interrupt: Some(n) } if *n != st.interrupt_id
    ) || st.require_generation
        && matches!(
            &o,
            ModelOutput::Action {
                after_interrupt: None,
                ..
            } | ModelOutput::TurnDone {
                after_interrupt: None
            }
        );
    // Surface errors even after a stop, without starting a phantom turn.
    let idle_notice = st.waiting_for_input
        && matches!(o, ModelOutput::Error { .. } | ModelOutput::Escalate { .. });
    if !outdated
        && !idle_notice
        && !(st.direct && matches!(o, ModelOutput::UserTranscript { .. }))
        && !matches!(
            o,
            ModelOutput::WorkspaceCall { .. }
                | ModelOutput::TokenUsage { .. }
                | ModelOutput::Intent { .. }
                | ModelOutput::Annotation { .. }
                | ModelOutput::UserTranscript {
                    is_final: false,
                    ..
                }
        )
    {
        mark_first_output(st);
    }
    match o {
        ModelOutput::TokenUsage { tokens } => {
            if tokens != 0 {
                st.usage.record(tokens);
                if let Some(report) = st.usage.token_message() {
                    let _ = out.send(Out::Json(report)).await;
                }
            }
        }
        ModelOutput::Annotation {
            annotation,
            after_interrupt,
        } => {
            if after_interrupt != st.interrupt_id
                || st.direct
                    && st.marks_cleared
                    && annotation.kind != kotodama_proto::AnnotationKind::Clear
                || annotation.validate(st.geometry.stream).is_err()
            {
                return;
            }
            if !admit_marks(&mut st.marks, now, 1) {
                return;
            }
            // Provisional hints (including removal after a cut) and
            // repositioned marks are not a new assistant turn.
            if !(st.direct
                && (annotation.id == kotodama_proto::collaboration::SPEECH_PREVIEW_ID
                    || !st.model_active
                        && annotation
                            .id
                            .starts_with(kotodama_proto::collaboration::TRACKED_MARK_PREFIX)))
            {
                mark_first_output(st);
            }
            let _ = out
                .send(Out::Json(GatewayMsg::Annotation { annotation }))
                .await;
        }
        ModelOutput::Intent {
            intent,
            after_interrupt,
        } => {
            if after_interrupt == st.interrupt_id && intent.len() <= 128 {
                if let Some(guard) = &mut st.semantic {
                    guard.intent(&intent);
                }
            }
        }
        ModelOutput::WorkspaceCall {
            req_id,
            name,
            args,
            after_interrupt,
        } => {
            if st.teaching
                || st.guidance
                || st.hearing()
                || after_interrupt != st.interrupt_id
                || !st.model_active
                || matches!(name.as_str(), "inspect_focus" | "inspect_document")
                    && !(st.direct && st.strict_frame && st.app_lookup)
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
            let Ok(slot) = out.reserve().await else {
                return;
            };
            if st.usage.expired(Instant::now()) {
                return; // The budget interrupt will end this request.
            }
            mark_first_output(st);
            st.requested_app = None;
            st.app_receipt = None;
            st.workspace_pending = Some(req_id.clone());
            slot.send(Out::Json(GatewayMsg::WorkspaceCall {
                req_id,
                name,
                args,
                after_interrupt,
            }));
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
                || st.queued_check.as_ref().is_some_and(|q| q.id == action_id)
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
            if st.stale_checkbox(&action_id, frame_seq) {
                refuse(
                    st,
                    action_id,
                    ActionStatus::Stale,
                    "checkbox screen changed",
                    model_in,
                )
                .await;
                return;
            }
            let reading = st.direct && action_id.starts_with(crate::model::direct::SCROLL_ID);
            let navigating = st.direct && action_id.starts_with(crate::model::direct::NAV_ID);
            let mut d = st.safety.check(&checked, now);
            if matches!(checked, Action::EditDocument { .. })
                && !(st.direct
                    && st.strict_frame
                    && st.app_lookup
                    && st.workspace_tools.iter().any(|s| s == "inspect_document")
                    && action_id.starts_with("direct-doc-edit-")
                    && frame_seq.is_some()
                    && crop.is_none())
            {
                d.verdict = Verdict::Block;
                d.reason = Some("native document editing was not negotiated".into());
            }
            // Never accept a launch proposal from a provider or an external peer.
            // These exceptions exist only for an explicit, matching local command.
            let opening = st.direct && action_id.starts_with(crate::model::direct::apps::ID);
            // A later action cannot reuse a name from an earlier step.
            if !opening {
                st.requested_app = None;
                st.app_receipt = None;
            }
            if opening
                && (crop.is_some()
                    || !frame_seq.is_some_and(|frame| st.accept_app(&checked, &action_id, frame)))
                || matches!(checked, Action::LaunchApp { .. }) && !navigating && !opening
                || reading && (crop.is_some() || !st.accept_scroll(&checked))
                || navigating && (crop.is_some() || !st.accept_navigation(&checked))
            {
                d.verdict = Verdict::Block;
                d.reason = Some("unconfirmed provisional input".into());
            }
            if st
                .review
                .as_ref()
                .is_some_and(|r| !r.still_visible(&action_id))
            {
                refuse(
                    st,
                    action_id,
                    ActionStatus::Stale,
                    "text target changed before review",
                    model_in,
                )
                .await;
                return;
            }
            if st.teaching || st.guidance {
                d.verdict = Verdict::Block;
                d.reason = Some("teaching mode: explain or annotate only".into());
            } else if st.hearing()
                && !reading
                && !navigating
                && !matches!(
                    checked,
                    Action::MouseMove { .. } | Action::MouseUp { .. } | Action::Wait { .. }
                )
            {
                d.verdict = Verdict::Block;
                d.reason = Some("wait for the user to finish speaking".into());
            } else if let Some(reason) = st.semantic.as_mut().and_then(|guard| {
                guard.check_with_search(
                    &checked,
                    st.direct
                        && st.strict_frame
                        && st.app_lookup
                        && action_id.starts_with(crate::model::direct::apps::search::ID),
                )
            }) {
                if d.verdict == Verdict::Allow {
                    d.verdict = Verdict::Confirm;
                    d.reason = Some(reason);
                }
            }
            if st.review.is_some()
                && matches!(checked, Action::Click { .. })
                && d.verdict == Verdict::Allow
            {
                d.verdict = Verdict::Confirm;
                d.reason = Some("verify local text target".into());
            }
            if (reading || navigating) && d.verdict == Verdict::Confirm {
                // A confirmation belongs to the final request only. Never hold
                // or approve a speculative action across an utterance boundary.
                d.verdict = Verdict::Block;
                d.reason = Some("provisional input would require review".into());
            }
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
                Verdict::Allow => None,
                // The human sees the action in stream pixels, like every other one.
                Verdict::Confirm => Some((checked, d.reason.unwrap_or_default())),
            };
            if ask_for.is_some()
                && st.direct
                && matches!(
                    action,
                    Action::Click { .. }
                        | Action::Key { .. }
                        | Action::TypeText { .. }
                        | Action::EditDocument { .. }
                )
            {
                to_model(st, model_in, ModelIn::DirectReview(action_id.clone())).await;
            }
            st.held.push_back(Held {
                action_id,
                action,
                frame_seq,
                crop,
                ask: ask_for,
            });
            if st.held.len() == 1 {
                flush_actions(st, out).await;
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
            assistant_text(st, text, is_final, out).await;
        }
        ModelOutput::UserTranscript { text, is_final } => {
            if st.direct && !is_final && st.hearing() {
                if st.reading_partial(&text) {
                    st.end_reading(model_in).await;
                }
                st.vad
                    .set_end_hint(crate::model::direct::complete_phrase(&text));
            }
            // A display control never replaces an interrupted task, clears
            // its risk categories or authorizes input. Direct mode consumes
            // it locally before scheduling the next vision request.
            let natural = is_final
                && std::mem::take(&mut st.awaiting_transcript)
                && !text.trim_start().starts_with('/');
            let style = natural.then(|| captions::parse(&text)).flatten();
            if natural && style.is_none() && st.routes.output() {
                st.prepared = st
                    .voice_language
                    .as_deref()
                    .and_then(|lang| Prepared::warm(&text, lang));
            }
            if is_final {
                let local = st.direct
                    && natural
                    && (style.is_some()
                        || kotodama_proto::clear_annotations_request(&text)
                        || crate::model::direct::pause_request(&text));
                let retry = st.direct && crate::model::direct::resume_request(&text);
                let status = st.direct && crate::model::direct::progress_request(&text);
                let side = st.direct && crate::model::direct::side_question(&text);
                let correction =
                    std::mem::take(&mut st.spoken_correction) || retry || local || status || side;
                if side {
                    st.aside_guidance.get_or_insert(st.spoken_follow_up);
                } else if retry {
                    if let Some(original) = st.aside_guidance.take() {
                        st.spoken_follow_up = original;
                    }
                } else if !local && !status {
                    st.aside_guidance = None;
                }
                // “清除标注” contains a guidance keyword, but clearing the
                // overlay must neither enable nor disable desktop input.
                st.guidance |= if local || status || retry {
                    st.spoken_follow_up
                } else if correction {
                    crate::model::direct::guidance_correction(&text, st.spoken_follow_up)
                } else {
                    crate::model::direct::guidance_after(&text, st.spoken_follow_up)
                };
                st.spoken_follow_up = false;
                if natural && !correction {
                    st.bind_app(&text);
                }
                if let Some(guard) = st.semantic.as_mut().filter(|_| !local) {
                    if st.direct && !correction && crate::model::direct::follow_up(text.trim()) {
                        guard.correction(&text);
                    } else if st.direct && !correction {
                        guard.user_text(&text);
                    } else {
                        // Unversioned external transcripts can add risk but
                        // cannot remove a prior review requirement.
                        guard.transcript(&text);
                    }
                }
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
            if let Some(style) = style {
                if !st.direct {
                    st.guidance = true;
                    st.require_generation = true;
                    interrupt(st, "mode_change", model_in, out).await;
                }
                caption_command(st, style, out).await;
            }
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
        ModelOutput::TurnDone { .. } => turn_done(st, out).await,
        ModelOutput::Error { message } => {
            // Keep the desktop's existing recoverable-pause wire format.
            // A pause for user input is not a failed provider call.
            if st.direct && kotodama_proto::direct_pause_summary(&message).is_some() {
                info!(session = %st.session_id, "direct task awaiting user input");
            } else {
                warn!(session = %st.session_id, "model error: {message}");
                st.events.send(Event::ModelFailed {
                    message: message.clone(),
                    turn: true,
                });
            }
            let _ = out
                .send(Out::Json(GatewayMsg::Error {
                    note: None,
                    message,
                }))
                .await;
        }
    }
}

#[cfg(test)]
#[path = "session_budget_receipt.rs"]
mod budget_receipt;

#[test]
fn sketch_rate_limit_reserves_all_strokes_or_none() {
    let mut marks = VecDeque::new();
    assert!(admit_marks(&mut marks, 10, 25));
    assert!(!admit_marks(&mut marks, 11, 12));
    assert_eq!(marks.len(), 25);
    assert!(admit_marks(&mut marks, 12, 7));
    assert!(!admit_marks(&mut marks, 1_000_009, 1));
    assert!(admit_marks(&mut marks, 1_000_010, 12));
    assert_eq!(marks.len(), 19);
    assert_eq!(marks.front(), Some(&12));
    assert!(!admit_marks(&mut marks, 1_000_010, 0));
    assert!(!admit_marks(&mut marks, 1_000_010, usize::MAX));
}

#[cfg(test)]
#[tokio::test]
async fn a_named_app_is_bound_to_one_request_one_target_and_one_turn() {
    use kotodama_proto::{MacApp, Size};
    let size = Size::new(1024, 768);
    let mut st = session_state(
        SessionConfig::new(BackendConfig::Local),
        "app",
        StreamGeometry::new(size, size),
        None,
        None,
    );
    let launch = Action::LaunchApp {
        app: MacApp::Installed("Pixel Editor".into()),
    };
    let goal = "打开 Pixel Editor";
    for (local, capability, strict) in [
        (false, true, true),
        (true, false, true),
        (true, true, false),
    ] {
        (st.direct, st.app_lookup, st.strict_frame) = (local, capability, strict);
        st.bind_app(goal);
        assert!(!st.accept_app(&launch, "test", 1));
    }
    st.strict_frame = true;
    st.bind_app(goal);
    assert!(!st.accept_app(
        &Action::LaunchApp {
            app: MacApp::DefaultBrowser
        },
        "test",
        1
    ));
    assert!(!st.accept_app(&launch, "test", 1));
    st.bind_app(goal);
    assert!(st.accept_app(&launch, "test", 1));
    assert!(!st.accept_app(&launch, "test", 1));
    st.bind_app(goal);
    st.begin_turn(1);
    assert!(!st.accept_app(&launch, "test", 1));
    let (send, _recv) = mpsc::channel(8);
    let (out, _events) = mpsc::channel(8);
    st.bind_app(goal);
    turn_done(&mut st, &out).await;
    assert!(!st.accept_app(&launch, "test", 1));
    st.bind_app(goal);
    interrupt(&mut st, "user_stop", &send, &out).await;
    assert!(!st.accept_app(&launch, "test", 1));
}
