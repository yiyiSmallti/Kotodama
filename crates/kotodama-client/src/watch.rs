//! Lets a user interface see what happens while it happens.

use kotodama_proto::{GatewayMsg, Point};

/// Hears about everything at the moment it occurs, for whoever shows it.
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
    /// It has done so, or will not.
    fn passed(&self) {}
    /// The gateway says this.
    fn told(&self, _m: &GatewayMsg) {}
    /// The user typed something for the model,
    fn sent(&self) {}
    /// answered this question,
    fn answered(&self, _action_id: &str) {}
    /// or stopped it with the kill switch;
    fn tripped(&self) {}
    /// or they pressed Esc, and may have meant something else by it. It takes
    /// a second one to stop the model.
    fn spared(&self) {}
    /// The session is over.
    fn ended(&self) {}
}

/// Nobody watches.
pub struct Unwatched;
impl Watch for Unwatched {}
