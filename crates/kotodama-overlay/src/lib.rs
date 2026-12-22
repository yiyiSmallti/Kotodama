//! What the Kotodama client draws on the screen: one pointer, a thin line round the four sides
//! that lights up with the sound going in and out, and an island at the top for words.

pub mod border;
pub mod glow;
#[doc(hidden)]
pub mod letters;
pub mod orb;
mod overlay;
pub mod paint;
pub mod scene;
mod window;
mod words;

#[doc(hidden)]
pub use letters::Letters;
pub use overlay::{Handle, Options, Overlay};
#[cfg(not(windows))]
pub use window::Eye;
pub use window::{Desk, Place};
