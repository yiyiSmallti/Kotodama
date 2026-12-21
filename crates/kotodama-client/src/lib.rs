//! Kotodama desktop client: streams the screen and microphone to the gateway
//! and executes the actions the realtime model sends back.

pub mod audio;
pub mod capture;
pub mod client;
pub mod executor;
pub mod input;
pub mod takeover;

pub use client::{run, ClientConfig, ClientIo, DriverFactory, UserInput};
