//! Kotodama desktop client: streams the screen and microphone to the gateway
//! and executes the actions the realtime model sends back.

pub mod audio;
pub mod capture;
pub mod client;
pub mod executor;
#[cfg(feature = "native")]
pub mod hand;
pub mod input;
pub mod playback;
pub mod settings;
pub mod takeover;
pub mod watch;

pub use client::{run, ClientConfig, ClientIo, DriverFactory, UserInput};
pub use settings::{ClientSettings, Screen};
