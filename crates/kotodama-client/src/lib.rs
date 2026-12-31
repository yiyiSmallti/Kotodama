//! Kotodama desktop client: streams the screen and microphone to the gateway
//! and executes the actions the realtime model sends back.

pub mod audio;
pub mod capture;
pub mod client;
#[cfg(all(feature = "native", target_os = "linux"))]
mod clipboard;
mod echo;
pub mod executor;
#[cfg(feature = "native")]
pub mod hand;
pub mod input;
#[cfg(all(feature = "native", target_os = "macos"))]
mod jpeg;
pub mod keep_off;
pub mod playback;
pub mod settings;
pub mod takeover;
pub mod ui;
pub mod watch;

pub use client::{run, ClientConfig, ClientIo, DriverFactory, UserInput};
pub use settings::{ClientSettings, Mouse, Overlay, Screen};
pub mod workspace;
