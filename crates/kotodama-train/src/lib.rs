//! Training pipeline for realtime computer-use models.
//!
//! Reads sessions recorded by the gateway (`kotodama-gateway --record DIR`)
//! and turns them into samples a video-stream model can be trained on.

pub mod export;
pub mod session;
pub mod stats;

pub use export::{export, CoordSpace, ExportConfig, ExportStats, Sample, SampleKind};
pub use session::{ActionOutcome, Session};
pub use stats::{pcm_to_wav, session_stats, SessionStats};
