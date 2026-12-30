//! The desktop app without its windows.

pub mod handoff;
pub mod local_models;
mod session;
pub mod settings;
mod state;

pub use kotodama_proto::app::{Command, Event, Permission};
pub use session::{Programs, Session, WorkspaceFolder, WorkspaceGrant};
pub use state::*;
