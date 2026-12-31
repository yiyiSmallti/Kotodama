//! One JSON object per line between the app and its children.

use std::io::{self, Write};
use std::sync::{mpsc, Arc, Mutex};
use std::thread::JoinHandle;

use serde::{Deserialize, Serialize};

use crate::{Action, ActionStatus};

pub const VERSION: u32 = 1;

/// Shared by the island and the app’s compact activity summaries. Only display fixed labels, never a
/// model-provided purpose, literal text, arbitrary key combo or app name.
pub fn step_label(action: &Action) -> &'static str {
    use crate::{MouseButton, ScrollDirection};
    match action {
        Action::Click {
            button: MouseButton::Right,
            ..
        } => "右键点击",
        Action::Click {
            button: MouseButton::Middle,
            ..
        } => "中键点击",
        Action::Click { count: 2, .. } => "双击",
        Action::Click { count: 3, .. } => "连点三次",
        Action::Click { .. } => "点击",
        Action::MouseMove { .. } => "移动指针",
        Action::MouseDown { .. } => "按下鼠标",
        Action::MouseUp { .. } => "松开鼠标",
        Action::Drag { .. } => "拖动",
        Action::Scroll { direction, .. } => match direction {
            ScrollDirection::Up => "向上滚动",
            ScrollDirection::Down => "向下滚动",
            ScrollDirection::Left => "向左滚动",
            ScrollDirection::Right => "向右滚动",
        },
        Action::EditDocument { .. } => "编辑并校验文稿",
        Action::TypeText { .. } => "输入文字",
        Action::Key { combo, .. } => match combo.to_ascii_lowercase().as_str() {
            "cmd+space" | "command+space" => "⌘ 空格",
            "cmd+l" | "command+l" => "⌘ L",
            "ctrl+l" => "Ctrl + L",
            "enter" | "return" => "回车",
            "tab" => "Tab",
            "esc" | "escape" => "Esc",
            _ => "按键",
        },
        Action::HoldKey { .. } => "长按按键",
        Action::LaunchApp { .. } => "打开应用",
        Action::Wait { .. } => "等待画面",
    }
}

/// References to acknowledged user lines in the same client's existing history.
/// Never contains screenshots, quoted answers, text to type or permissions.
/// This is a local lookup aid only. It cannot authorize or replay an action.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskNote {
    pub lines: Vec<u64>,
    pub done: u32,
}

impl TaskNote {
    /// A short-lived local index. The UI always shows the actual user lines
    /// and requires an explicit new submission, even for an exact match.
    pub fn index(line: &str) -> u64 {
        use std::hash::{DefaultHasher, Hash, Hasher};
        let mut hasher = DefaultHasher::new();
        line.trim().hash(&mut hasher);
        hasher.finish()
    }
}

/// Keep the secret out of the environment inherited by child processes.
///
/// # Safety
/// Call at the start of main, before any other threads can read the environment.
pub unsafe fn take_token() -> Result<Option<String>, &'static str> {
    let Some(token) = std::env::var_os("KOTODAMA_TOKEN") else {
        return Ok(None);
    };
    unsafe { std::env::remove_var("KOTODAMA_TOKEN") };
    let token = token.into_string().map_err(|_| "invalid KOTODAMA_TOKEN")?;
    if token.is_empty() || !token.bytes().all(|b| b.is_ascii_graphic()) {
        return Err("invalid KOTODAMA_TOKEN");
    }
    Ok(Some(token))
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Command {
    ContinueBudget,
    /// Always text, even while a question is open.
    Say {
        text: String,
    },
    /// A desktop draft. Leave it in the editor until TextAccepted.
    Submit {
        text: String,
        receipt: u64,
    },
    Confirm {
        action_id: String,
        approved: bool,
    },
    ToolReply {
        number: u64,
        approved: bool,
    },
    Stop,
    Listen {
        on: bool,
    },
    /// Change playback for this session without changing microphone capture.
    Speaker {
        on: bool,
    },
    Quit,
    #[serde(other)]
    Unknown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Permission {
    Screen,
    Accessibility,
    Microphone,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StopBy {
    Escape,
    Mouse,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Event {
    BudgetNotice {
        tokens: bool,
        percent: u8,
    },
    Preferences {
        teaching: bool,
        model_speed: crate::ModelSpeed,
    },
    /// New top-edge anchor for the quick input panel, from a local drag.
    Dock {
        position: String,
    },
    /// Reserved height in logical points, independent of display scale and dock.
    /// Only emitted on a layout change, never for each animation frame.
    IslandHeight {
        points: u32,
    },
    TokenUsage {
        tokens: u64,
        budget_tokens: u64,
    },
    Usage {
        elapsed_s: u64,
        budget_s: u64,
        actions: u64,
        paused: bool,
    },
    Hello {
        v: u32,
        version: String,
    },
    Connected {
        session_id: String,
    },
    UserText {
        text: String,
        #[serde(rename = "final")]
        is_final: bool,
    },
    ModelText {
        text: String,
        #[serde(rename = "final")]
        is_final: bool,
    },
    Hearing {
        speaking: bool,
    },
    Working {
        on: bool,
    },
    Action {
        action_id: String,
        action: Action,
    },
    ActionResult {
        action_id: String,
        status: ActionStatus,
        error: Option<String>,
    },
    Confirm {
        action_id: String,
        action: Action,
        reason: String,
        question: String,
        yes: String,
        no: String,
    },
    Settled {
        action_id: String,
    },
    ToolConfirm {
        number: u64,
        name: String,
        args: serde_json::Value,
        root: String,
        timeout_s: u64,
    },
    ToolSettled {
        number: u64,
    },
    Cancelled {
        reason: String,
    },
    TurnDone,
    Stopped {
        by: StopBy,
    },
    /// A Stop sent by the overlay, or a mute that required a legacy Stop
    /// (from either UI). A route change alone never interrupts the task.
    IslandStop {
        muted: bool,
    },
    /// The client dispatched a new typed turn after an overlay stop or
    /// physical takeover. Never echo the user's text on this pipe.
    TextDispatched,
    TextAccepted {
        receipt: u64,
    },
    EscapeOnce,
    Mic {
        available: bool,
        on: bool,
    },
    /// The current output device and effective playback setting.
    Speaker {
        available: bool,
        on: bool,
    },
    Permission {
        name: Permission,
        granted: bool,
    },
    Escalated {
        reason: String,
    },
    Listening {
        addr: String,
    },
    SessionStarted {
        session_id: String,
    },
    SessionEnded {
        session_id: String,
    },
    ModelFailed {
        message: String,
        /// Non-terminal diagnostics also travel on the ordered client pipe.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        turn: bool,
    },
    PausedTask {
        message: String,
        note: TaskNote,
    },
    Error {
        message: String,
    },
    Ended {
        #[serde(skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
    #[serde(other)]
    Unknown,
}

/// A slow reader must not hold up the executor or the network loop.
#[derive(Clone, Debug, Default)]
pub struct Events(Option<Arc<Output>>);

#[derive(Debug)]
struct Output {
    tx: mpsc::Sender<Event>,
    writer: Mutex<Option<JoinHandle<()>>>,
}

impl Events {
    pub fn stdout(version: &str) -> Self {
        let (tx, rx) = mpsc::channel();
        let writer = std::thread::spawn(move || {
            for event in rx {
                let line = serde_json::to_string(&event).expect("serializable");
                if writeln!(io::stdout().lock(), "{line}").is_err()
                    || matches!(event, Event::Ended { .. })
                {
                    break;
                }
            }
        });
        let events = Self(Some(Arc::new(Output {
            tx,
            writer: Mutex::new(Some(writer)),
        })));
        events.send(Event::Hello {
            v: VERSION,
            version: version.into(),
        });
        events
    }

    pub fn enabled(&self) -> bool {
        self.0.is_some()
    }

    pub fn send(&self, event: Event) {
        if let Some(out) = &self.0 {
            let _ = out.tx.send(event);
        }
    }

    /// The input thread may still have a sender, so do not wait for EOF.
    pub fn end(&self, error: Option<String>) {
        if let Some(out) = &self.0 {
            let writer = out.writer.lock().unwrap().take();
            if let Some(handle) = writer {
                self.send(Event::Ended { error });
                let _ = handle.join();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn step_labels_show_navigation_but_no_arbitrary_key_or_text() {
        let key = |s: &str| Action::Key {
            combo: s.into(),
            repeat: 1,
        };
        assert_eq!(step_label(&key("Cmd+Space")), "⌘ 空格");
        assert_eq!(step_label(&key("1")), "按键");
        assert_eq!(step_label(&key("cmd+private")), "按键");
        assert_eq!(
            step_label(&Action::TypeText {
                text: "secret".into()
            }),
            "输入文字"
        );
    }

    #[test]
    fn say_is_one_line() {
        let say = Command::Say {
            text: " 你好\n第二行\n".into(),
        };
        let line = serde_json::to_string(&say).unwrap();
        assert_eq!(line, r#"{"type":"say","text":" 你好\n第二行\n"}"#);
        assert_eq!(serde_json::from_str::<Command>(&line).unwrap(), say);
    }

    fn round_trip<T: serde::de::DeserializeOwned + Serialize>(line: &str) {
        let msg: T = serde_json::from_str(line).unwrap();
        let expected: serde_json::Value = serde_json::from_str(line).unwrap();
        assert_eq!(serde_json::to_value(msg).unwrap(), expected);
    }

    #[test]
    fn commands() {
        for line in [
            r#"{"type":"submit","text":"new draft","receipt":9}"#,
            r#"{"type":"confirm","action_id":"a","approved":false}"#,
            r#"{"type":"tool_reply","number":1,"approved":true}"#,
            r#"{"type":"stop"}"#,
            r#"{"type":"listen","on":true}"#,
            r#"{"type":"speaker","on":false}"#,
            r#"{"type":"quit"}"#,
        ] {
            round_trip::<Command>(line);
        }
    }

    #[test]
    fn events() {
        for line in [
            r#"{"type":"hello","v":1,"version":"test"}"#,
            r#"{"type":"connected","session_id":"s"}"#,
            r#"{"type":"user_text","text":"你好","final":true}"#,
            r#"{"type":"model_text","text":"一\n二","final":false}"#,
            r#"{"type":"hearing","speaking":true}"#,
            r#"{"type":"working","on":false}"#,
            r#"{"type":"action","action_id":"a","action":{"type":"wait","duration_ms":10}}"#,
            r#"{"type":"action_result","action_id":"a","status":"failed","error":"busy"}"#,
            r#"{"type":"confirm","action_id":"b","action":{"type":"type_text","text":"字"},"reason":"r","question":"输入「字」？","yes":"输入","no":"不输"}"#,
            r#"{"type":"settled","action_id":"b"}"#,
            r#"{"type":"tool_confirm","number":1,"name":"write","args":{"path":"a","content":"b"},"root":"desk","timeout_s":30}"#,
            r#"{"type":"tool_settled","number":1}"#,
            r#"{"type":"cancelled","reason":"stop"}"#,
            r#"{"type":"turn_done"}"#,
            r#"{"type":"stopped","by":"escape"}"#,
            r#"{"type":"stopped","by":"mouse"}"#,
            r#"{"type":"escape_once"}"#,
            r#"{"type":"mic","available":true,"on":false}"#,
            r#"{"type":"speaker","available":true,"on":false}"#,
            r#"{"type":"island_stop","muted":true}"#,
            r#"{"type":"permission","name":"screen","granted":false}"#,
            r#"{"type":"permission","name":"accessibility","granted":true}"#,
            r#"{"type":"permission","name":"microphone","granted":true}"#,
            r#"{"type":"escalated","reason":"why"}"#,
            r#"{"type":"listening","addr":"127.0.0.1:7878"}"#,
            r#"{"type":"session_started","session_id":"s"}"#,
            r#"{"type":"session_ended","session_id":"s"}"#,
            r#"{"type":"model_failed","message":"offline"}"#,
            r#"{"type":"error","message":"bad line"}"#,
            r#"{"type":"ended","error":"failed"}"#,
            r#"{"type":"ended"}"#,
        ] {
            round_trip::<Event>(line);
        }
    }

    #[test]
    fn ignore_extensions_but_reject_bad_commands() {
        let future = r#"{"type":"future","extra":[1,2]}"#;
        assert_eq!(
            serde_json::from_str::<Command>(future).unwrap(),
            Command::Unknown
        );
        assert_eq!(
            serde_json::from_str::<Event>(future).unwrap(),
            Event::Unknown
        );
        assert_eq!(
            serde_json::from_str::<Event>(r#"{"type":"ended","extra":1}"#).unwrap(),
            Event::Ended { error: None }
        );
        for bad in [
            r#"{"type":"say"}"#,
            r#"{"type":"speaker","on":"no"}"#,
            r#"{"type":"confirm","action_id":"a","approved":"yes"}"#,
            r#"{"type":4}"#,
            "{}",
            "null",
        ] {
            assert!(serde_json::from_str::<Command>(bad).is_err(), "{bad}");
        }
    }
}
