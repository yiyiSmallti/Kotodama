//! Lets a user interface see what happens while it happens.

use kotodama_proto::{Action, ActionResult, GatewayMsg, Point};

use crate::takeover::Trip;

/// Hears about everything at the moment it occurs, for whoever shows it.
///
/// The calls come from the audio callback, the executor and the network loop, so
/// they must return at once; only [`Watch::make_way`] may take a moment. Points
/// are pixels of the captured screen.
pub trait Watch: Send + Sync {
    /// The microphone was switched here or on the island.
    fn listening(&self, _on: bool) {}
    /// Device availability and effective capture state, including file input.
    fn microphone(&self, available: bool, on: bool) {
        self.listening(available && on);
    }
    /// Device availability and effective playback state, independent of capture.
    fn speaker(&self, _available: bool, _on: bool) {}
    /// How loud the user is, 0 to 1.
    fn mic(&self, _level: f32) {}
    /// How loud the model's voice is, and whether it is still talking (it may
    /// pause in between).
    fn voice(&self, _level: f32, _sounding: bool) {}
    /// The model has something to do, or nothing left.
    fn working(&self, _on: bool) {}
    /// The executor has reached this action, which may still fail its checks.
    fn acting(&self, _id: &str, _action: &Action) {}
    /// The hand has already let go. The executor will request a new image
    /// after the user has finished in the same window.
    fn yielding(&self) {}
    /// A local action finished or was refused.
    fn result(&self, _result: &ActionResult) {}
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
    /// The user typed something for the model.
    fn sent(&self) {}
    /// An island stop or a legacy mute was sent to the gateway.
    fn island_stop(&self, _muted: bool) {}
    /// First typed input processed after an island stop or physical takeover.
    fn text_after_stop(&self) {}
    /// This question no longer needs an answer.
    fn answered(&self, _action_id: &str) {}
    /// The user stopped it with the kill switch.
    fn tripped(&self, _trip: Trip) {}
    /// They pressed Esc, and may have meant something else by it. It takes
    /// a second one to stop the model.
    fn spared(&self) {}
    /// The session is over.
    fn ended(&self) {}
}

/// Nobody watches.
pub struct Unwatched;
impl Watch for Unwatched {}
