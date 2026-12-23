//! What the Kotodama client draws on the screen: one pointer, a thin line round the four sides
//! that lights up with the sound going in and out, and an island at the top for words.

mod border;
mod glow;
mod letters;
mod orb;
mod overlay;
mod paint;
pub mod scene;
mod window;
mod words;

pub use overlay::{Handle, Options, Overlay};
#[cfg(not(windows))]
pub use window::Eye;
pub use window::Place;
