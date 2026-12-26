//! What the two windows and the tray say about the same session.

use kotodama_app_core::{ActionEntry, Mode, Speaker, State, Status, ToolConfirmation};
use kotodama_proto::{Action, ActionStatus, MouseButton, Point, ScrollDirection};

pub const DRY: &str = "演练：不会真的操作";
pub const UNSAFE: &str = "警告：已放行所有操作（unsafe_allow_all）";

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Controls {
    pub status: &'static str,
    pub session: &'static str,
    pub send: &'static str,
    pub running: bool,
    pub connected: bool,
}

impl Controls {
    pub fn new(status: Status, retry: usize) -> Self {
        let running = !matches!(status, Status::NotRunning | Status::Failed);
        Self {
            status: match status {
                Status::NotRunning => "未运行",
                Status::Starting if retry > 0 => "正在重连",
                Status::Starting => "启动中",
                Status::Idle => "待命",
                Status::Working => "工作中",
                Status::WaitingForConfirmation => "等待确认",
                Status::Failed => "出错",
            },
            session: if running {
                "结束会话"
            } else {
                "开始会话"
            },
            send: if running {
                "发送"
            } else {
                "开始会话并发送"
            },
            running,
            connected: running && status != Status::Starting,
        }
    }

    pub fn can_send(self, draft: &str, composing: bool) -> bool {
        !composing && (!self.running || self.connected) && !draft.trim().is_empty()
    }

    pub fn mode(self, mode: Mode) -> &'static str {
        if self.running && mode == Mode::Live {
            "真实操作：可以控制电脑"
        } else {
            DRY
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
pub enum Page {
    Talk,
    Actions,
    Logs,
}

#[derive(Clone, PartialEq)]
pub struct Row {
    pub index: usize,
    pub mine: bool,
    pub caption: String,
    pub text: String,
}

impl Page {
    pub fn rows(self, s: &State, note: Option<String>) -> Vec<Row> {
        let mut rows = Vec::new();
        let mut add = |mine, caption, text| {
            rows.push(Row {
                index: rows.len(),
                mine,
                caption,
                text,
            })
        };
        match self {
            Self::Talk => {
                for line in &s.conversation {
                    let who = if line.speaker == Speaker::User {
                        "你"
                    } else {
                        "模型"
                    };
                    let caption = if line.is_final {
                        who.into()
                    } else {
                        format!("{who} · 输入中")
                    };
                    add(line.speaker == Speaker::User, caption, line.text.clone());
                }
            }
            Self::Actions => {
                for a in &s.actions {
                    add(false, outcome(a), action(&a.action));
                }
            }
            Self::Logs => {
                for line in &s.logs {
                    add(false, String::new(), line.clone());
                }
                if let Some(message) = note {
                    add(false, "应用".into(), message);
                }
            }
        }
        rows
    }
}

pub fn error(message: &str) -> &str {
    if message.starts_with("starting client:") {
        "无法启动客户端"
    } else if message.starts_with("starting gateway:") {
        "无法启动网关"
    } else if message.starts_with("configuration:") {
        "请检查配置文件"
    } else if message.contains("timed out during startup") {
        "会话启动超时"
    } else {
        message
    }
}

fn button(b: MouseButton) -> &'static str {
    match b {
        MouseButton::Left => "左键",
        MouseButton::Right => "右键",
        MouseButton::Middle => "中键",
    }
}

fn place(at: Option<Point>) -> String {
    at.map_or("当前位置".into(), |p| format!("({}, {})", p.x, p.y))
}

fn held(keys: &[String]) -> String {
    if keys.is_empty() {
        String::new()
    } else {
        format!("按住 {}，", keys.join("+"))
    }
}

pub fn action(action: &Action) -> String {
    match action {
        Action::Click {
            at,
            button: b,
            count,
            modifiers,
        } => {
            format!(
                "{}在{}点击{} {count} 次",
                held(modifiers),
                place(*at),
                button(*b)
            )
        }
        Action::MouseMove { to } => format!("移动到{}", place(Some(*to))),
        Action::MouseDown { button: b } => format!("按下{}", button(*b)),
        Action::MouseUp { button: b } => format!("松开{}", button(*b)),
        Action::Drag {
            from,
            to,
            modifiers,
        } => {
            format!(
                "{}从{}拖到{}",
                held(modifiers),
                place(Some(*from)),
                place(Some(*to))
            )
        }
        Action::Scroll {
            at,
            direction,
            amount,
        } => {
            let dir = match direction {
                ScrollDirection::Up => "上",
                ScrollDirection::Down => "下",
                ScrollDirection::Left => "左",
                ScrollDirection::Right => "右",
            };
            format!("在{}向{dir}滚动 {amount} 格", place(*at))
        }
        Action::TypeText { text } => format!("输入「{text}」"),
        Action::Key { combo, repeat } => format!("按 {combo} {repeat} 次"),
        Action::HoldKey { combo, duration_ms } => format!("按住 {combo} {duration_ms} 毫秒"),
        Action::Wait { duration_ms } => format!("等待 {duration_ms} 毫秒"),
    }
}

pub fn outcome(entry: &ActionEntry) -> String {
    let result = match entry.status {
        None => "等待结果",
        Some(ActionStatus::Done) => "完成",
        Some(ActionStatus::Failed) => "失败",
        Some(ActionStatus::Cancelled) => "已取消",
        Some(ActionStatus::Blocked) => "已拦截",
        Some(ActionStatus::Stale) => "画面已变，跳过",
    };
    match &entry.error {
        Some(error) => format!("{result} · {error}"),
        None => result.into(),
    }
}

pub fn details(tool: &ToolConfirmation) -> String {
    let mut text = format!("目录  {}\n", tool.root);
    if let Some(cmd) = tool.args.get("command").and_then(|v| v.as_str()) {
        text.push_str(&format!("命令\n{cmd}\n"));
    }
    text.push_str(&format!("完整参数\n{:#}", tool.args));
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn menu_and_send_follow_the_session() {
        for status in [Status::NotRunning, Status::Failed] {
            let c = Controls::new(status, 3);
            assert_eq!(c.session, "开始会话");
            assert_eq!(c.send, "开始会话并发送");
            assert!(c.can_send("好", false) && !c.connected);
            assert_eq!(c.mode(Mode::Live), DRY);
        }
        let c = Controls::new(Status::Starting, 1);
        assert_eq!(c.status, "正在重连");
        assert_eq!(c.session, "结束会话");
        assert!(!c.can_send("保留我", false));
        for status in [
            Status::Idle,
            Status::Working,
            Status::WaitingForConfirmation,
        ] {
            let c = Controls::new(status, 1);
            assert_eq!(c.send, "发送");
            assert!(!c.can_send("选词", true));
            assert!(c.can_send("y", false) && !c.can_send(" \n", false));
            assert_eq!(c.mode(Mode::DryRun), DRY);
            assert_ne!(c.mode(Mode::Live), DRY);
        }
    }

    #[test]
    fn actions_and_diagnostics_stay_on_their_own_pages() {
        let mut state = State::default();
        state.logs.push_back("starting client: missing".into());
        assert_eq!(error(&state.logs[0]), "无法启动客户端");
        let note = Some("配置有误 · 文件不可读".to_string());
        let logs = Page::Logs.rows(&state, note.clone());
        assert_eq!(logs[0].text, state.logs[0]);
        assert_eq!(logs.last().unwrap().text, note.as_deref().unwrap());
        assert!(Page::Talk.rows(&state, note.clone()).is_empty());
        assert!(Page::Actions.rows(&state, note).is_empty());
    }

    #[test]
    fn action_and_its_outcome_are_words() {
        let entry = ActionEntry {
            action_id: "3".into(),
            action: Action::Click {
                at: Some(Point::new(34, 56)),
                button: MouseButton::Right,
                count: 2,
                modifiers: vec!["shift".into()],
            },
            status: Some(ActionStatus::Failed),
            error: Some("窗口受保护".into()),
        };
        assert_eq!(action(&entry.action), "按住 shift，在(34, 56)点击右键 2 次");
        assert_eq!(outcome(&entry), "失败 · 窗口受保护");
    }

    #[test]
    fn tool_keeps_the_whole_command_and_other_arguments() {
        let command = "a".repeat(4096) + "\n最后一行";
        let mut args = nsh_core::JsonValue::default();
        args["command"] = command.clone().into();
        args["path"] = "另一项".into();
        let tool = ToolConfirmation {
            number: 1,
            name: "bash".into(),
            args,
            root: "/工作区".into(),
            timeout_s: 30,
        };
        let text = details(&tool);
        for part in ["/工作区", &command, "另一项"] {
            assert!(text.contains(part));
        }
    }
}
