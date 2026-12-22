//! Lets a user interface see what happens on this machine while it happens.

use kotodama_proto::Point;

/// Hears about sound and input at the moment they occur, for whoever shows them.
///
/// The calls come from the audio callback, the executor and the network loop, so
/// they must return at once; only [`Watch::make_way`] may take a moment. Points
/// are pixels of the captured screen.
pub trait Watch: Send + Sync {
    /// How loud the user is, 0 to 1.
    fn mic(&self, _level: f32) {}
    /// How loud the model's voice is, and whether it is still talking (it may
    /// pause in between).
    fn voice(&self, _level: f32, _sounding: bool) {}
    /// The model has something to do, or nothing left.
    fn working(&self, _on: bool) {}
    /// The model put the pointer here,
    fn moved(&self, _to: Point) {}
    /// pressed a mouse button here,
    fn pressed(&self, _at: Point) {}
    /// or typed.
    fn typed(&self) {}
    /// The model is about to press or turn the wheel at `at`. Anything of ours
    /// that would catch it has to get out of the way; `false` if it could not.
    fn make_way(&self, _at: Point) -> bool {
        true
    }
}

/// Nobody watches.
pub struct Unwatched;
impl Watch for Unwatched {}
