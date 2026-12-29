//! JSON control messages (WebSocket text frames).
//!
//! Two links use them:
//! * client <-> gateway: [`ClientMsg`] / [`GatewayMsg`]
//! * gateway <-> realtime model: [`ModelInput`] / [`ModelOutput`]
//!
//! Media (video frames, audio) never goes through these; see [`crate::media`].

use serde::{Deserialize, Serialize};

use crate::action::{Action, Point};
use crate::geometry::{Rect, StreamGeometry};
use crate::{Annotation, ModelSpeed};

pub const PROTOCOL_VERSION: u32 = 1;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AudioFormat {
    pub sample_rate: u32,
    pub channels: u16,
}

impl Default for AudioFormat {
    fn default() -> Self {
        Self {
            sample_rate: 16_000,
            channels: 1,
        }
    }
}

/// What the client streams, announced once in [`ClientMsg::Hello`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct StreamConfig {
    pub geometry: StreamGeometry,
    /// Max frame rate while the screen changes.
    pub max_fps: f32,
    /// Keyframe rate while the screen is static.
    pub idle_fps: f32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audio: Option<AudioFormat>,
    /// Free-form description of the host, e.g. "macOS 15, 2 displays".
    #[serde(default)]
    pub platform: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActionStatus {
    /// Executed on the desktop.
    Done,
    /// Executor failed; `error` says why.
    Failed,
    /// Cancelled before running (barge-in, user stop, superseded).
    Cancelled,
    /// Blocked by the safety policy or declined by the user.
    Blocked,
    /// Not run: the screen changed substantially after the frame the model
    /// decided on (`frame_seq`), so the target may no longer be there.
    Stale,
}

/// Outcome of one action, reported back to the model.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ActionResult {
    pub action_id: String,
    pub status: ActionStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// Client clock when the action finished (or was dropped).
    pub ts_us: u64,
    /// Sequence number of the first video frame captured after the action.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after_frame_seq: Option<u32>,
}

/// A full-resolution crop of the screen, produced by the client for a
/// `request_crop`. The JPEG follows as a binary packet of kind `crop` whose
/// `seq` equals `crop_seq`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CropInfo {
    pub req_id: String,
    pub crop_seq: u32,
    /// Stream-frame rectangle the crop covers (the request, clamped to the frame).
    pub rect: Rect,
    /// Physical screen pixels the crop covers.
    pub screen_rect: Rect,
    /// Size of the crop image.
    pub width: u32,
    pub height: u32,
    /// Crop pixels per physical screen pixel: 1.0 unless the region was larger
    /// than the client's crop size limit.
    pub scale: f64,
    /// Stream frame that shows the same screen contents, if one was sent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frame_seq: Option<u32>,
    /// The screen changed substantially after the frame named in the request.
    #[serde(default)]
    pub changed_since_request: bool,
    /// Client clock at capture.
    pub ts_us: u64,
}

impl CropInfo {
    /// Crop-image pixel -> physical screen pixel (exact, no stream rounding).
    pub fn to_screen(&self, p: Point) -> Point {
        let s = if self.scale > 0.0 { self.scale } else { 1.0 };
        Point::new(
            self.screen_rect.x + (p.x as f64 / s).round() as i32,
            self.screen_rect.y + (p.y as f64 / s).round() as i32,
        )
    }

    /// Whether a crop-image pixel lies inside the crop.
    pub fn contains(&self, p: Point) -> bool {
        Rect::new(0, 0, self.width, self.height).contains(p)
    }
}

// ---------------------------------------------------------------- client link

/// Reason of a [`ClientMsg::Stop`] by a user who muted the microphone: what was
/// heard of an unfinished sentence was not meant for the model.
pub const STOP_MUTED: &str = "muted";
/// A virtual-pointer action yielded without sending any input. Only a new
/// observation can be used to decide what remains after the person lets go.
pub const ACTION_TARGET_BUSY: &str = "user input at action target; recheck fresh frame";
/// Some input may have landed already. Automatic replay would duplicate it.
pub const ACTION_PARTIAL_TAKEOVER: &str =
    "user took over during input; check partial action before continuing";

/// Shared, user-visible prefix for a direct planning failure that retained a
/// safe task. The desktop may offer the normal "继续执行" text shortcut.
/// The gateway alone decides whether a task can actually be resumed.
pub const DIRECT_TASK_PAUSED: &str = "任务已暂停。";

/// The diagnostic after the first line remains available in the log.
pub fn direct_pause_summary(message: &str) -> Option<&str> {
    message.strip_prefix(DIRECT_TASK_PAUSED)?;
    message.lines().next()
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TaskControl {
    Pause,
    Resume,
    Stop,
}

// The desktop, gateway and final transcripts must agree on the *whole*
// utterance. Never remove question marks, quotes, conditions or a target.
fn task_control(text: &str) -> Option<TaskControl> {
    use TaskControl::*;
    let text = text.trim_start().trim_end_matches(|c: char| {
        c.is_whitespace() || matches!(c, '。' | '！' | '!' | '.' | '，' | ',')
    });
    if text.len() > 256 {
        return None;
    }
    if text.is_ascii() {
        let words = text
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .to_ascii_lowercase();
        let cmd = words
            .strip_prefix("please ")
            .or_else(|| words.strip_suffix(", please"))
            .or_else(|| words.strip_suffix(" please"))
            .unwrap_or(&words);
        return match cmd {
            "pause" | "pause task" | "pause the task" | "wait" | "wait a moment"
            | "wait a second" | "hold on" | "hold on a second" | "one moment" | "just a moment"
            | "give me a second" | "wait a bit" => Some(Pause),
            "resume"
            | "continue"
            | "retry"
            | "keep going"
            | "go on"
            | "resume task"
            | "resume the task"
            | "continue the task"
            | "continue where you left off"
            | "pick up where you left off"
            | "resume what you were doing" => Some(Resume),
            "stop"
            | "stop now"
            | "stop it"
            | "stop working"
            | "stop the task"
            | "cancel task"
            | "cancel the task"
            | "cancel the current task" => Some(Stop),
            _ => None,
        };
    }

    // Mandarin dictation may put spaces between syllables.
    let compact: String = text.split_whitespace().collect();
    let cmd = compact
        .strip_prefix("请你")
        .or_else(|| compact.strip_prefix(['请', '請']))
        .unwrap_or(&compact);
    let cmd = cmd.strip_suffix('吧').unwrap_or(cmd);
    let pause_or_stop = cmd.strip_prefix('先').unwrap_or(cmd);
    match pause_or_stop {
        "暂停" | "暫停" | "暂停一下" | "暫停一下" | "暂停操作" | "暂停任务" | "暂停一会"
        | "暂停一会儿" | "停一下" | "停一停" | "停一会" | "停一会儿" | "等一下" | "等一等"
        | "等等" | "等下" | "等会" | "等会儿" | "等一会" | "等一会儿" | "等我一下" | "等我一会"
        | "等我一会儿" | "等等我" | "等我想想" | "稍等一会儿" | "稍等" | "稍等一下"
        | "让我想想" | "让我想一下" | "让我想一想" => return Some(Pause),
        _ if matches!(cmd, "先停" | "先停下" | "先停下来" | "先别动" | "先别操作") => {
            return Some(Pause)
        }
        "停" | "停手" | "住手" | "停止" | "停止操作" | "停止执行" | "停止執行" | "停止任务"
        | "停止任務" | "停下" | "停下来" | "停下來" | "别动了" | "取消任务" | "取消当前任务"
        | "取消这个任务" | "取消操作" | "结束任务" | "结束当前任务" | "停止当前任务" | "别做了"
        | "别再做了" | "不要做了" | "不要再做了" | "别操作了" | "不做了" | "别再操作了"
        | "算了" | "打住" => return Some(Stop),
        _ => (),
    }

    // A brief acknowledgement may precede a retry, but never qualifies
    // as a retry on its own.
    let cmd = ["好了", "好的", "好"]
        .into_iter()
        .find_map(|p| cmd.strip_prefix(p))
        .map(|rest| rest.trim_start_matches(['，', ',']))
        .unwrap_or(cmd);
    match cmd {
        "继续"
        | "继续执行"
        | "继续任务"
        | "继续操作"
        | "继续做"
        | "继续做下去"
        | "继续刚才的"
        | "继续刚才的任务"
        | "继续刚才的操作"
        | "继续刚才的工作"
        | "继续刚才的事"
        | "继续刚才那个任务"
        | "继续之前的任务"
        | "继续原任务"
        | "继续原来的任务"
        | "继续往下做"
        | "继续做刚才的"
        | "继续做刚才的事"
        | "继续做刚才的任务"
        | "继续执行刚才的任务"
        | "接着做"
        | "接着来"
        | "接着刚才的"
        | "接着刚才的做"
        | "接着做刚才的"
        | "接着刚才的任务"
        | "现在继续"
        | "可以继续了"
        | "恢复刚才的任务"
        | "恢复执行"
        | "恢复任务"
        | "重试" => Some(Resume),
        _ => None,
    }
}

/// Only a whole-message retry asks to continue existing work. The gateway
/// still decides whether a paused task can be resumed.
pub fn resume_request(text: &str) -> bool {
    task_control(text) == Some(TaskControl::Resume)
}

/// Hold the current task for a later explicit resume.
pub fn pause_request(text: &str) -> bool {
    task_control(text) == Some(TaskControl::Pause)
}

/// A complete stop command disarms the current task.
pub fn stop_request(text: &str) -> bool {
    task_control(text) == Some(TaskControl::Stop)
}

/// A whole command to clear the visible annotation layer. Keep the slash
/// command literal and preserve question marks, quotes and extra words.
pub fn clear_annotations_request(text: &str) -> bool {
    let text = text.trim();
    if text.starts_with('/') {
        return text == "/clear";
    }

    let pause = |c: char| c.is_whitespace() || matches!(c, '，' | ',');
    let text = text.trim_end_matches(|c| pause(c) || matches!(c, '。' | '.' | '！' | '!'));
    if text.starts_with(|c: char| c.is_ascii_alphabetic()) {
        let lower = text.to_ascii_lowercase();
        let words: Vec<_> = lower.split(pause).filter(|w| !w.is_empty()).collect();
        let words = match words.as_slice() {
            ["please", rest @ ..] | [rest @ .., "please"] => rest,
            words => words,
        };
        let ["clear" | "remove" | "erase", target @ ..] = words else {
            return false;
        };
        let target = target.strip_prefix(&["all"]).unwrap_or(target);
        let target = target
            .strip_suffix(&["on", "the", "screen"])
            .unwrap_or(target);
        return matches!(
            target,
            ["annotations"]
                | ["the" | "your" | "screen" | "on-screen", "annotations"]
                | ["the" | "your", "screen" | "on-screen", "annotations"]
                | ["your", "drawings"]
        );
    }

    // Mandarin ASR can insert spaces or commas between characters.
    let command = text.replace(pause, "");
    let command = command.strip_prefix('请').unwrap_or(&command);
    let command = command.strip_prefix("帮我").unwrap_or(command);
    let command = command.strip_suffix('吧').unwrap_or(command);
    let verbs = ["清除", "清掉", "清空", "移除", "擦掉", "擦除", "去掉"];
    let target = if let Some(rest) = command.strip_prefix('把') {
        verbs
            .iter()
            .find_map(|verb| rest.strip_suffix(verb))
            .map(|s| s.strip_suffix('都').unwrap_or(s))
    } else {
        verbs
            .iter()
            .find_map(|verb| command.strip_prefix(verb))
            .map(|s| s.strip_prefix("一下").unwrap_or(s))
    };
    let Some(target) = target else { return false };
    // Try longer screen qualifiers first so only one qualifier is consumed.
    let qualifiers = [
        "屏幕上的",
        "屏幕上",
        "屏幕",
        "你的",
        "刚才的",
        "刚刚的",
        "你刚才的",
        "你画的",
        "你刚才画的",
    ];
    let target = qualifiers
        .iter()
        .find_map(|q| target.strip_prefix(q))
        .unwrap_or(target);
    matches!(
        target,
        "标注" | "所有标注" | "所有的标注" | "全部标注" | "全部的标注"
    )
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ClientMsg {
    ContinueBudget,
    /// Optional desktop-local file and command capabilities, disabled by default.
    WorkspaceTools {
        tools: Vec<String>,
    },
    WorkspaceResult {
        req_id: String,
        result: serde_json::Value,
    },
    Hello {
        protocol: u32,
        stream: StreamConfig,
        /// Offer device boundary notifications. No device identifiers.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        audio_routes: bool,
        /// Opt in to locally synthesized answers to spoken requests.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        voice_replies: bool,
        /// This client can guard a click against even a small frame change.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        strict_frame: bool,
        /// The Mac client can resolve an installed app by name for a final request.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        app_lookup: bool,
        /// Optional standing instruction for the whole session.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        instructions: Option<String>,
    },
    /// Sent only after both peers opt in. A loss is also a hard audio
    /// boundary. Recovery never plays data queued on the previous route.
    AudioRoute {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        input: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        output: Option<bool>,
    },
    /// Typed user input (for hosts without a microphone, or mixed voice/text).
    UserText {
        text: String,
        ts_us: u64,
        /// Ask for a gateway delivery receipt, distinct from model output.
        /// The desktop app opts in only with matching helpers.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        receipt: Option<u64>,
    },
    ActionResult(ActionResult),
    /// Answer to [`GatewayMsg::ConfirmAction`].
    ConfirmReply {
        action_id: String,
        approved: bool,
    },
    /// The user hit the stop key (or took over the mouse / keyboard): cancel
    /// everything in flight. The client has already dropped its own queue.
    Stop {
        ts_us: u64,
        /// Why, e.g. `"physical_takeover"` or [`STOP_MUTED`]; default `"user_stop"`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
    /// Answer to [`GatewayMsg::RequestCrop`]; the JPEG follows as a binary `crop` packet.
    Crop(CropInfo),
    CropFailed {
        req_id: String,
        error: String,
    },
    Ping {
        ts_us: u64,
    },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum GatewayMsg {
    /// Sent once per negotiated output loss, after all previously queued
    /// audio. A replacement speaker must not play data ahead of this fence.
    AudioRouteAck,
    /// Accepted for processing before the budget boundary. Does not
    /// indicate that a task is complete or authorize any action.
    TextAccepted {
        receipt: u64,
    },
    /// Only applies to normal subtitles. Never modifies a permission surface.
    CaptionStyle {
        text_color: Option<[u8; 3]>,
        background: Option<[u8; 3]>,
    },
    /// Optional non-blocking notice about one of the two local allowances.
    BudgetNotice {
        tokens: bool,
        percent: u8,
    },
    /// Only the gateway, never a transcript, can confirm a mode change.
    Preferences {
        teaching: bool,
        model_speed: ModelSpeed,
    },
    /// Provider-reported cumulative tokens and current session allowance.
    TokenUsage {
        tokens: u64,
        budget_tokens: u64,
    },
    Annotation {
        annotation: Annotation,
    },
    Usage {
        elapsed_s: u64,
        budget_s: u64,
        actions: u64,
        paused: bool,
    },
    /// Independent of desktop actions. Never execute on the gateway or model host.
    WorkspaceCall {
        req_id: String,
        name: String,
        args: serde_json::Value,
        after_interrupt: u64,
    },
    Welcome {
        session_id: String,
        protocol: u32,
        /// This gateway understands AudioRoute. Absent for legacy peers.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        audio_routes: bool,
        /// Enable precise frame observation for this session only.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        strict_frame: bool,
    },
    /// Run this action now.
    Action {
        action_id: String,
        action: Action,
        /// Extra freshness guard for a single uncropped click. Only sent
        /// when the client opted in via Hello. Unknown to older v1 peers.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        strict_frame: bool,
        /// Frame the model decided on; the client refuses the action as `stale`
        /// if the screen changed substantially since.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        frame_seq: Option<u32>,
        /// Points are in the pixels of this crop (`req_id`) instead of stream pixels.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        crop: Option<String>,
    },
    /// Capture `rect` (stream pixels) at full resolution and send it back.
    RequestCrop {
        req_id: String,
        rect: Rect,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        frame_seq: Option<u32>,
    },
    /// The safety policy wants a human to approve this action first.
    ConfirmAction {
        action_id: String,
        action: Action,
        reason: String,
    },
    /// Drop these queued actions (or all of them when `action_ids` is empty).
    Cancel {
        action_ids: Vec<String>,
        reason: String,
    },
    /// Text from the model (transcript of its speech, or a note).
    AssistantText {
        text: String,
        #[serde(default)]
        is_final: bool,
    },
    /// Transcript of the user's speech, if the model produces one.
    UserTranscript {
        text: String,
        #[serde(default)]
        is_final: bool,
    },
    /// Voice activity seen by the gateway (drives UI and barge-in).
    Vad {
        speaking: bool,
        ts_us: u64,
    },
    /// The model handed the situation to a slower, stronger reasoner (or a human).
    Escalate {
        reason: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        context: Option<serde_json::Value>,
    },
    /// The model finished its turn and is idle (still watching the stream).
    TurnDone,
    Pong {
        ts_us: u64,
    },
    Error {
        message: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        note: Option<crate::app::TaskNote>,
    },
}

// ----------------------------------------------------------------- model link

/// Gateway -> realtime model. Media goes as binary packets on the same socket.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ModelInput {
    Preferences {
        teaching: bool,
        model_speed: ModelSpeed,
    },
    ResumeBudget,
    /// Optional desktop-local file and command capabilities, disabled by default.
    WorkspaceTools {
        tools: Vec<String>,
    },
    WorkspaceResult {
        req_id: String,
        result: serde_json::Value,
    },
    SessionStart {
        session_id: String,
        protocol: u32,
        stream: StreamConfig,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        instructions: Option<String>,
    },
    UserText {
        text: String,
        ts_us: u64,
    },
    /// User speech started / stopped (gateway VAD). Models with their own VAD may ignore it.
    SpeechStart {
        ts_us: u64,
    },
    SpeechEnd {
        ts_us: u64,
    },
    ActionResult(ActionResult),
    /// Stop generating and drop any planned actions (barge-in or user stop).
    Interrupt {
        ts_us: u64,
        reason: String,
        /// Counts up from 1 within the session. Echo the latest one in
        /// `after_interrupt` of every action and `turn_done`. 0: the gateway predates it.
        #[serde(default)]
        interrupt_id: u64,
    },
    /// Frames were dropped between the last frame sent and the next one.
    FramesDropped {
        count: u32,
    },
    /// Answer to [`ModelOutput::RequestCrop`]; the JPEG follows as a binary `crop` packet.
    Crop(CropInfo),
    CropFailed {
        req_id: String,
        error: String,
    },
    SessionEnd,
}

/// Realtime model -> gateway.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ModelOutput {
    /// Delta from one completed request, only if the provider reports usage.
    TokenUsage {
        tokens: u64,
    },
    Annotation {
        annotation: Annotation,
        after_interrupt: u64,
    },
    Intent {
        intent: String,
        after_interrupt: u64,
    },
    /// Independent of desktop actions. Never execute on the gateway or model host.
    WorkspaceCall {
        req_id: String,
        name: String,
        args: serde_json::Value,
        after_interrupt: u64,
    },
    /// A desktop action. `action_id` must be unique within the session.
    Action {
        action_id: String,
        action: Action,
        /// Video frame the model was looking at when it decided. Enables the
        /// client's stale-frame guard; also used for latency metrics.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        frame_seq: Option<u32>,
        /// Points are in the pixels of this crop (its `req_id`) instead of stream
        /// pixels; the client maps them to the screen exactly.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        crop: Option<String>,
        /// `interrupt_id` of the last interrupt the model had received when it
        /// sent this, 0 before the first. The gateway cancels the action if it
        /// has interrupted the model since. `None` (older models): never
        /// cancelled for that, so an action that crosses an interrupt still runs.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        after_interrupt: Option<u64>,
    },
    /// Ask for a full-resolution (1:1) crop of `rect` (stream pixels). Answered
    /// with a `crop` message plus a binary `crop` packet, or `crop_failed`.
    RequestCrop {
        req_id: String,
        rect: Rect,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        frame_seq: Option<u32>,
    },
    Text {
        text: String,
        #[serde(default)]
        is_final: bool,
    },
    UserTranscript {
        text: String,
        #[serde(default)]
        is_final: bool,
    },
    /// Hand the situation to a slower, stronger reasoner ("slow brain") or a
    /// human: the fast model is stuck, unsure, or the task needs planning.
    /// The gateway records it and forwards it to the client; it does not stop
    /// anything by itself, so the model should also stop acting if it wants to wait.
    Escalate {
        reason: String,
        /// Anything the slow side needs: goal, what was tried, frame_seq, ...
        #[serde(default, skip_serializing_if = "Option::is_none")]
        context: Option<serde_json::Value>,
    },
    /// The model has said and done everything the user's last turn asks for.
    TurnDone {
        /// As in `action`. If the gateway has interrupted the model since, this
        /// ends the turn before that, not the one the model is at now, and is
        /// ignored. `None` (older models): always ends the current turn.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        after_interrupt: Option<u64>,
    },
    Error {
        message: String,
    },
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::action::Point;
    use crate::geometry::Size;

    #[test]
    fn temporary_holds_are_exclusively_pauses() {
        for text in [
            "暂停",
            " 暫停。",
            "先暂停一下！",
            "暂停任务",
            "Pause the task.",
            "PLEASE PAUSE",
            "停一下",
            "先停一下。",
            "先停下",
            "停一停",
            "请等一下",
            "等一等",
            "等会儿",
            "等我一下",
            "先让我想想",
            "请 先 等 一 下 ！",
            "稍等一下",
            "先别操作",
            "Hold  on!",
            "hold on, please",
            "wait",
        ] {
            assert!(pause_request(text), "{text:?}");
            assert!(!stop_request(text) && !resume_request(text), "{text:?}");
        }
    }

    #[test]
    fn cancellation_disarms_and_only_whole_retries_resume() {
        for text in [
            "停手",
            "请先停手。",
            "停止操作",
            "停 止 执 行",
            "停止任务",
            "取消任务",
            "取消当前任务",
            "别做了",
            "算了",
            "不做了",
            "Stop.",
            "please stop now",
            "Cancel the task!",
        ] {
            assert!(stop_request(text), "{text:?}");
            assert!(!pause_request(text) && !resume_request(text), "{text:?}");
        }
        for text in [
            "继续",
            "继续执行",
            "继续刚才的",
            "好，继续刚才的任务吧！",
            "接着刚才的做",
            "继续刚才的操作",
            "可以继续了",
            "继 续 吧。",
            "重试",
            "resume",
            "Please continue.",
            "keep going",
            "Retry!",
            "continue where you left off",
        ] {
            assert!(resume_request(text), "{text:?}");
            assert!(!pause_request(text) && !stop_request(text), "{text:?}");
        }
    }

    #[test]
    fn task_controls_reject_questions_quotes_targets_and_qualifications() {
        for text in [
            "",
            "好的",
            "不要暂停",
            "不要停手",
            "别取消任务",
            "别继续刚才的",
            "如果完成就停手",
            "等我一下再继续",
            "等我说继续",
            "等会儿打开页面",
            "暂停后改成蓝色",
            "先停一下，换成第二个",
            "不对，改成继续",
            "暂停？",
            "继续刚才的？",
            "停止操作?",
            "请点击暂停按钮",
            "输入「停手」",
            "取消任务栏固定",
            "停止播放",
            "继续刚才的转账",
            "继续输入密码",
            "继续，提交",
            "请继续打开设置",
            "暂停音乐",
            "点一下继续",
            "pause then save",
            "hold on to the file",
            "do not stop",
            "resume after approval",
            "continue?",
            "click continue",
            "stop the video",
            "if ready, continue",
        ] {
            assert!(
                !pause_request(text) && !stop_request(text) && !resume_request(text),
                "{text:?}"
            );
        }
    }

    #[test]
    fn clear_annotations_accepts_whole_commands() {
        for text in [
            " /clear\n",
            "清除标注",
            "请清除标注",
            "清除所有标注",
            "把刚才的标注清掉",
            "清掉屏幕上的标注",
            "清除屏幕标注",
            "清除屏幕上所有的标注",
            "把你刚才画的标注清掉",
            " 请，帮我 把屏幕上的 标 注 都擦掉吧！ ",
            "清空一下全部标注。",
            "clear annotations",
            "clear the annotations",
            "remove your drawings",
            "remove all the annotations on the screen",
            "Please, CLEAR  all\tyour annotations！",
            "Erase the on-screen annotations, please.",
        ] {
            assert!(clear_annotations_request(text), "{text:?}");
        }
    }

    #[test]
    fn clear_annotations_rejects_other_intents_and_partial_matches() {
        for text in [
            "",
            "/clear all",
            "/clear。",
            "/CLEAR",
            "/clearance",
            "/清除标注",
            "删除",
            "清除",
            "清空所有",
            "all",
            "clear",
            "clear all",
            "clear notes",
            "点击清除标注按钮",
            "click clear annotations",
            "清除浏览器数据",
            "clear browsing history",
            "清除文件里的标注",
            "remove annotations from the PDF",
            "清除标注？",
            "clear annotations?",
            "怎么清除标注",
            "can you clear annotations",
            "“清除标注”",
            "\"clear annotations\"",
            "请不要清除标注",
            "don't clear annotations",
            "刚才的标注",
            "the annotations",
            "把这个标注清掉",
            "清掉屏幕上的第一个标注",
            "remove the annotation",
            "remove your drawing",
            "clear annotations.txt",
            "清除标注再继续",
            "clear annotations and stop",
        ] {
            assert!(!clear_annotations_request(text), "{text:?}");
        }
    }

    #[test]
    fn wire_shapes() {
        let m = GatewayMsg::Action {
            strict_frame: false,
            action_id: "a1".into(),
            action: Action::MouseMove {
                to: Point::new(1, 2),
            },
            frame_seq: None,
            crop: None,
        };
        let s = serde_json::to_string(&m).unwrap();
        assert_eq!(
            s,
            r#"{"type":"action","action_id":"a1","action":{"type":"mouse_move","to":{"x":1,"y":2}}}"#
        );

        let r = ClientMsg::ActionResult(ActionResult {
            action_id: "a1".into(),
            status: ActionStatus::Done,
            error: None,
            ts_us: 5,
            after_frame_seq: Some(9),
        });
        let s = serde_json::to_string(&r).unwrap();
        assert_eq!(
            s,
            r#"{"type":"action_result","action_id":"a1","status":"done","ts_us":5,"after_frame_seq":9}"#
        );
        assert_eq!(serde_json::from_str::<ClientMsg>(&s).unwrap(), r);
    }

    #[test]
    fn hello_roundtrip() {
        let hello = ClientMsg::Hello {
            app_lookup: false,
            audio_routes: false,
            voice_replies: false,
            strict_frame: false,
            protocol: PROTOCOL_VERSION,
            stream: StreamConfig {
                geometry: StreamGeometry::new(Size::new(2560, 1440), Size::new(1280, 720)),
                max_fps: 10.0,
                idle_fps: 1.0,
                audio: Some(AudioFormat::default()),
                platform: "linux".into(),
            },
            instructions: None,
        };
        let s = serde_json::to_string(&hello).unwrap();
        assert!(!s.contains("strict_frame"));
        assert!(!s.contains("audio_routes"));
        let lost = ClientMsg::AudioRoute {
            input: Some(false),
            output: None,
        };
        assert_eq!(
            serde_json::to_value(&lost).unwrap(),
            serde_json::json!({"type":"audio_route","input":false})
        );
        assert_eq!(
            serde_json::from_value::<ClientMsg>(serde_json::to_value(&lost).unwrap()).unwrap(),
            lost
        );
        assert!(!s.contains("voice_replies"));
        assert_eq!(serde_json::from_str::<ClientMsg>(&s).unwrap(), hello);
        let mut current = serde_json::to_value(&hello).unwrap();
        current["strict_frame"] = serde_json::json!(true);
        assert!(matches!(
            serde_json::from_value::<ClientMsg>(current),
            Ok(ClientMsg::Hello {
                strict_frame: true,
                ..
            })
        ));
        let old = r#"{"type":"welcome","session_id":"legacy","protocol":1}"#;
        assert!(matches!(
            serde_json::from_str::<GatewayMsg>(old),
            Ok(GatewayMsg::Welcome {
                audio_routes: false,
                strict_frame: false,
                ..
            })
        ));
        let old_action = r#"{"type":"action","action_id":"direct-check-9","action":{"type":"click","at":{"x":8,"y":12}}}"#;
        assert!(matches!(
            serde_json::from_str::<GatewayMsg>(old_action),
            Ok(GatewayMsg::Action {
                strict_frame: false,
                ..
            })
        ));
    }

    #[test]
    fn model_output_parses() {
        let s = r#"{"type":"action","action_id":"x","action":{"type":"key","combo":"ctrl+s"}}"#;
        let m: ModelOutput = serde_json::from_str(s).unwrap();
        assert_eq!(
            m,
            ModelOutput::Action {
                action_id: "x".into(),
                action: Action::Key {
                    combo: "ctrl+s".into(),
                    repeat: 1
                },
                frame_seq: None,
                crop: None,
                after_interrupt: None,
            }
        );
        for (s, after_interrupt) in [
            (r#"{"type":"turn_done"}"#, None),
            (r#"{"type":"turn_done","after_interrupt":2}"#, Some(2)),
        ] {
            let o = ModelOutput::TurnDone { after_interrupt };
            assert_eq!(serde_json::from_str::<ModelOutput>(s).unwrap(), o);
            assert_eq!(serde_json::to_string(&o).unwrap(), s);
        }
        let s = r#"{"type":"request_crop","req_id":"c1","rect":{"x":1,"y":2,"w":30,"h":40},"frame_seq":41}"#;
        assert_eq!(
            serde_json::from_str::<ModelOutput>(s).unwrap(),
            ModelOutput::RequestCrop {
                req_id: "c1".into(),
                rect: Rect::new(1, 2, 30, 40),
                frame_seq: Some(41)
            }
        );
    }

    #[test]
    fn crop_maps_exactly() {
        let c = CropInfo {
            req_id: "c1".into(),
            crop_seq: 0,
            rect: Rect::new(100, 50, 320, 320),
            screen_rect: Rect::new(300, 150, 960, 960),
            width: 960,
            height: 960,
            scale: 1.0,
            frame_seq: Some(3),
            changed_since_request: false,
            ts_us: 0,
        };
        assert_eq!(c.to_screen(Point::new(7, 11)), Point::new(307, 161));
        let half = CropInfo {
            scale: 0.5,
            width: 480,
            height: 480,
            ..c
        };
        assert_eq!(half.to_screen(Point::new(7, 11)), Point::new(314, 172));
        assert!(half.contains(Point::new(479, 0)) && !half.contains(Point::new(480, 0)));
    }
}
