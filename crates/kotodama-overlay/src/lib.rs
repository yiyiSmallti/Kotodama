//! Kotodama's pointer, voice border, click-through guidance and dockable island.

mod annotations;
mod border;
mod dock;
mod glow;
mod letters;
mod orb;
mod overlay;
mod paint;
#[cfg(all(test, not(windows)))]
mod preview;
pub mod scene;
mod window;
mod words;

pub use overlay::{Handle, Options, Overlay};
#[cfg(not(windows))]
pub use window::Eye;
pub use window::Place;
