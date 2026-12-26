//! The desktop app without its windows.

mod session;
pub mod settings;
mod state;

pub use kotodama_proto::app::{Command, Event, Permission};
pub use session::{Programs, Session};
pub use state::*;
