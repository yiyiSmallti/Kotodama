//! On-disk session recording format, written by the gateway and read by the
//! training pipeline.
//!
//! ```text
//! <root>/<session_id>/
//!   meta.json        SessionMeta
//!   events.jsonl     one RecordEvent per line, ordered by gw_us
//!   frames/00000042.jpg
//!   crops/00000003.jpg   full-resolution crops the model asked for
//!   audio_in.pcm     raw interleaved s16le at meta.stream.audio
//! ```
//!
//! `gw_us` is the gateway's monotonic clock (µs since session start) and is the
//! single timeline the exporter aligns everything on.

use serde::{Deserialize, Serialize};

use crate::action::Action;
use crate::control::{ActionResult, CropInfo, StreamConfig};

pub const META_FILE: &str = "meta.json";
pub const EVENTS_FILE: &str = "events.jsonl";
pub const AUDIO_FILE: &str = "audio_in.pcm";
pub const FRAMES_DIR: &str = "frames";
pub const CROPS_DIR: &str = "crops";

pub fn frame_file(seq: u32) -> String {
    format!("{FRAMES_DIR}/{seq:08}.jpg")
}

pub fn crop_file(crop_seq: u32) -> String {
    format!("{CROPS_DIR}/{crop_seq:08}.jpg")
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SessionMeta {
    pub session_id: String,
    pub started_unix_ms: u64,
    pub stream: StreamConfig,
    #[serde(default)]
    pub instructions: Option<String>,
    #[serde(default)]
    pub model: String,
    /// Filled in when the session closes.
    #[serde(default)]
    pub duration_us: Option<u64>,
    #[serde(default)]
    pub latency: Option<LatencySummary>,
}

/// Percentiles in milliseconds.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Percentiles {
    pub count: usize,
    pub p50_ms: f64,
    pub p90_ms: f64,
    pub p99_ms: f64,
    pub max_ms: f64,
}

impl Percentiles {
    pub fn from_us(samples: &[u64]) -> Self {
        if samples.is_empty() {
            return Self::default();
        }
        let mut v = samples.to_vec();
        v.sort_unstable();
        let pick = |q: f64| v[(((v.len() - 1) as f64) * q).round() as usize] as f64 / 1000.0;
        Self {
            count: v.len(),
            p50_ms: pick(0.5),
            p90_ms: pick(0.9),
            p99_ms: pick(0.99),
            max_ms: *v.last().unwrap() as f64 / 1000.0,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct LatencySummary {
    /// End of user speech -> first action sent to the client.
    pub speech_end_to_action: Percentiles,
    /// End of user speech -> first model output of any kind.
    pub speech_end_to_first_output: Percentiles,
    /// Action sent to client -> result received.
    pub action_roundtrip: Percentiles,
    /// Crop requested by the model -> crop image forwarded to it.
    #[serde(default)]
    pub crop_roundtrip: Percentiles,
    pub frames_in: u64,
    pub frames_to_model: u64,
    pub frames_dropped: u64,
    pub interrupts: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    Allow,
    Confirm,
    Block,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RecordEvent {
    Frame {
        gw_us: u64,
        client_us: u64,
        seq: u32,
        width: u16,
        height: u16,
        file: String,
    },
    /// A run of microphone samples stored in `audio_in.pcm` starting at `offset` samples.
    Audio {
        gw_us: u64,
        client_us: u64,
        offset: u64,
        samples: u64,
    },
    SpeechStart {
        gw_us: u64,
    },
    SpeechEnd {
        gw_us: u64,
    },
    UserText {
        gw_us: u64,
        text: String,
    },
    UserTranscript {
        gw_us: u64,
        text: String,
    },
    /// The model proposed an action (before the safety check).
    ModelAction {
        gw_us: u64,
        action_id: String,
        /// As the model emitted it (in crop pixels when `crop` is set).
        action: Action,
        frame_seq: Option<u32>,
        last_frame_seq: Option<u32>,
        /// The crop (`req_id`) whose pixels `action` uses.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        crop: Option<String>,
        /// `action` mapped to stream pixels, when it was given in crop pixels.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        stream_action: Option<Action>,
    },
    /// The model asked for a full-resolution crop.
    CropRequest {
        gw_us: u64,
        req_id: String,
        rect: crate::geometry::Rect,
        frame_seq: Option<u32>,
    },
    /// A crop the client produced, stored at `file`.
    Crop {
        gw_us: u64,
        info: CropInfo,
        file: String,
    },
    Verdict {
        gw_us: u64,
        action_id: String,
        verdict: Verdict,
        reason: Option<String>,
    },
    /// Human answer to a confirmation request.
    Confirmation {
        gw_us: u64,
        action_id: String,
        approved: bool,
    },
    ActionResult {
        gw_us: u64,
        result: ActionResult,
    },
    AssistantText {
        gw_us: u64,
        text: String,
    },
    Escalate {
        gw_us: u64,
        reason: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        context: Option<serde_json::Value>,
    },
    Interrupt {
        gw_us: u64,
        reason: String,
    },
    TurnDone {
        gw_us: u64,
    },
}

impl RecordEvent {
    pub fn gw_us(&self) -> u64 {
        match self {
            RecordEvent::Frame { gw_us, .. }
            | RecordEvent::Audio { gw_us, .. }
            | RecordEvent::SpeechStart { gw_us }
            | RecordEvent::SpeechEnd { gw_us }
            | RecordEvent::UserText { gw_us, .. }
            | RecordEvent::UserTranscript { gw_us, .. }
            | RecordEvent::ModelAction { gw_us, .. }
            | RecordEvent::CropRequest { gw_us, .. }
            | RecordEvent::Crop { gw_us, .. }
            | RecordEvent::Verdict { gw_us, .. }
            | RecordEvent::Confirmation { gw_us, .. }
            | RecordEvent::ActionResult { gw_us, .. }
            | RecordEvent::AssistantText { gw_us, .. }
            | RecordEvent::Escalate { gw_us, .. }
            | RecordEvent::Interrupt { gw_us, .. }
            | RecordEvent::TurnDone { gw_us } => *gw_us,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn percentiles() {
        let p = Percentiles::from_us(&[1000, 2000, 3000, 4000, 100_000]);
        assert_eq!(p.count, 5);
        assert_eq!(p.p50_ms, 3.0);
        assert_eq!(p.max_ms, 100.0);
        assert_eq!(Percentiles::from_us(&[]), Percentiles::default());
    }

    #[test]
    fn event_tag() {
        let e = RecordEvent::SpeechEnd { gw_us: 5 };
        assert_eq!(
            serde_json::to_string(&e).unwrap(),
            r#"{"kind":"speech_end","gw_us":5}"#
        );
        assert_eq!(frame_file(42), "frames/00000042.jpg");
    }
}
