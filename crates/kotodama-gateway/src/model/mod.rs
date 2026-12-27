//! Realtime model backends.
//!
//! The gateway talks to every backend through a [`ModelLink`]:
//! * control messages and microphone audio share one ordered channel, so a
//!   `speech_end` can never overtake the audio it closes;
//! * video goes through a [`LatestSlot`], so a slow model always gets the
//!   newest frame instead of a backlog.

pub mod direct;
pub(crate) mod local;
pub mod mock;
pub mod ws;

use kotodama_media::LatestSlot;
use kotodama_proto::{AudioChunk, ModelInput, ModelOutput, VideoFrame};
use tokio::sync::mpsc;

/// Ordered (non-video) input to the model.
#[derive(Clone, Debug, PartialEq)]
pub enum ModelIn {
    Control(ModelInput),
    /// Typed input for the in-process direct backend. Keep the boundary
    /// observed on the client stream even if video overtakes the FIFO.
    DirectText {
        text: String,
        last_frame_seq: Option<u32>,
    },
    /// The video slot can already contain the client's forced refresh
    /// when the direct worker receives this ordered resume.
    DirectResumeBudget {
        last_frame_seq: u32,
    },
    /// Internal acknowledgement for a billed direct request that would
    /// immediately lead to another request without a desktop action.
    ContinueDecision(u64),
    /// Human review of this item invalidates any remaining list candidates.
    DirectReview(String),
    Audio(AudioChunk),
    /// Full-resolution crop image; always right after its `ModelInput::Crop`.
    Crop(VideoFrame),
}

#[derive(Clone, Debug, PartialEq)]
pub enum ModelEvent {
    Output(ModelOutput),
    /// Only the in-process direct backend can request this budget check.
    CheckBudget {
        revision: u64,
        after_interrupt: u64,
    },
    /// All strokes of one standalone drawing and its completion message
    /// share a single admission decision. This is not a wire-protocol variant.
    DirectSketch {
        after_interrupt: u64,
        annotations: Vec<kotodama_proto::Annotation>,
        english: bool,
    },
    /// Error text has no epoch in protocol v1. Keep it for the direct backend.
    DirectError {
        after_interrupt: u64,
        message: String,
    },
    /// Speech produced by the model, forwarded to the client as-is.
    Audio(AudioChunk),
    /// The backend went away; `Some` carries the reason if it failed.
    Closed(Option<String>),
}

/// The gateway's handle on one model session.
pub struct ModelLink {
    pub(crate) review: Option<local::Review>,
    pub input: mpsc::Sender<ModelIn>,
    pub video: LatestSlot<VideoFrame>,
    pub events: mpsc::Receiver<ModelEvent>,
}

/// The other end of a [`ModelLink`], held by a backend implementation.
pub struct BackendEnd {
    pub input: mpsc::Receiver<ModelIn>,
    pub video: LatestSlot<VideoFrame>,
    pub events: mpsc::Sender<ModelEvent>,
}

/// Creates a connected link/backend pair. `capacity` bounds the ordered input
/// channel (control + audio); at 20 ms chunks, 1024 is ~20 s of audio.
pub fn link_pair(capacity: usize) -> (ModelLink, BackendEnd) {
    let (in_tx, in_rx) = mpsc::channel(capacity);
    let (ev_tx, ev_rx) = mpsc::channel(capacity);
    let video = LatestSlot::new();
    (
        ModelLink {
            review: None,
            input: in_tx,
            video: video.clone(),
            events: ev_rx,
        },
        BackendEnd {
            input: in_rx,
            video,
            events: ev_tx,
        },
    )
}

/// Which backend a gateway session should open.
#[derive(Clone, Debug)]
pub enum BackendConfig {
    /// On-device text recognition and explicit target selection.
    Local,
    /// Embedded vision loop using an OpenAI-compatible chat completions API.
    Direct(direct::Config),
    /// External realtime model speaking the Kotodama model protocol over WebSocket.
    Ws { url: String },
    /// In-process scripted model for demos and tests.
    Mock(mock::MockConfig),
}

impl BackendConfig {
    pub fn describe(&self) -> String {
        match self {
            BackendConfig::Local => "local".into(),
            BackendConfig::Direct(_) => "direct".into(),
            BackendConfig::Ws { url } => format!("ws:{url}"),
            BackendConfig::Mock(_) => "mock".into(),
        }
    }

    /// Opens a session. `start` must be [`ModelInput::SessionStart`].
    pub async fn open(&self, start: ModelInput) -> anyhow::Result<ModelLink> {
        self.open_for_client(start, false).await
    }

    pub(crate) async fn open_for_client(
        &self,
        start: ModelInput,
        strict_frame: bool,
    ) -> anyhow::Result<ModelLink> {
        let (mut link, end) = link_pair(1024);
        match self {
            BackendConfig::Local => link.review = Some(local::spawn(start, end)?),
            BackendConfig::Direct(cfg) => direct::spawn(cfg, start, end, strict_frame)?,
            BackendConfig::Ws { url } => ws::spawn(url, start, end).await?,
            BackendConfig::Mock(cfg) => mock::spawn(cfg.clone(), start, end),
        }
        Ok(link)
    }
}
