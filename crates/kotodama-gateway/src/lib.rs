//! Kotodama gateway: sits between desktop clients and a realtime
//! video-stream model, keeps the media path low-latency, enforces the safety
//! policy, handles barge-in and records sessions for training.

pub mod model;
pub mod recorder;
pub mod safety;
pub mod server;
pub mod session;
pub mod settings;

pub use model::{mock::MockConfig, BackendConfig};
pub use safety::{SafetyMonitor, SafetyPolicy};
pub use server::{serve, serve_until};
pub use session::{run_session, SessionConfig};
pub use settings::GatewaySettings;
