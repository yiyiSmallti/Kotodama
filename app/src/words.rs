//! What the two windows and the tray say about the same session.

use kotodama_app_core::{
    ActionEntry, Line, Mode, Speaker, State, Status, TokenUsage, ToolConfirmation, Turn, Usage,
};
use kotodama_proto::{Action, ActionStatus, MouseButton, Point, ScrollDirection};

pub const DRY: &str = "演练 · 不会真的操作";
pub const UNSAFE: &str = "警告 · 已放行所有操作（unsafe_allow_all）";

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Controls {
    pub status: &'static str,
    pub session: &'static str,
    pub send: &'static str,
    pub running: bool,
    pub connected: bool,
    pub paused: bool,
}

pub fn activity(s: &State) -> &'static str {
    if s.can_retry_task() {
        return "任务已暂停";
    }
    if s.speaking && s.status() == Status::Idle {
        return "听写中";
    }
    if s.status() != Status::Idle {
        return Controls::new(s.status(), s.retry).status;
    }
    match s.turn {
        Turn::Ready => "待命",
        Turn::Waiting => "等待回复",
        Turn::Replying => "回复中",
        Turn::Ended => "本轮结束",
        Turn::Stopped => "已停手",
        Turn::Interrupted => "本轮已中断",
        Turn::NeedsUser => "需要你接手",
        Turn::Failed => "本轮出错",
    }
}

pub fn audio(s: &State, file: bool) -> &'static str {
    if file {
        return "音频文件";
    }
    match (s.mic_on, s.speaking) {
        (false, _) => "麦克风已关",
        (true, false) => "麦克风已开",
        (true, true) => "正在收音",
    }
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
                Status::Paused => "已暂停",
                Status::Failed => "出错",
            },
            session: if running {
                "结束会话"
            } else {
                "开始会话"
            },
            send: if status == Status::Paused {
                "已暂停"
            } else if running {
                "发送"
            } else {
                "开始会话并发送"
            },
            running,
            connected: running && status != Status::Starting,
            paused: status == Status::Paused,
        }
    }

    pub fn can_send(self, draft: &str, composing: bool) -> bool {
        !self.paused && !composing && (!self.running || self.connected) && !draft.trim().is_empty()
    }

    pub fn mode(self, mode: Mode) -> &'static str {
        if self.running && mode == Mode::Live {
            "真实操作 · 可以控制电脑"
        } else {
            DRY
        }
    }
}

fn clock(seconds: u64) -> String {
    let (hours, minutes, seconds) = (seconds / 3600, seconds / 60 % 60, seconds % 60);
    if hours == 0 {
        format!("{minutes:02}:{seconds:02}")
    } else {
        format!("{hours}:{minutes:02}:{seconds:02}")
    }
}

pub fn usage(u: Usage) -> String {
    let elapsed = clock(u.elapsed_s);
    let actions = u.actions;
    if u.budget_s == 0 {
        format!("已用 {elapsed} · {actions} 次操作")
    } else {
        format!("已用 {elapsed} / {} · {actions} 次操作", clock(u.budget_s))
    }
}

fn grouped(n: u64) -> String {
    let mut digits = n.to_string();
    for i in (1..digits.len()).rev().skip(2).step_by(3) {
        digits.insert(i, ',');
    }
    digits
}

pub fn tokens(u: TokenUsage) -> Option<String> {
    match (u.tokens, u.budget_tokens) {
        (0, 0) => None,
        (0, limit) => Some(format!("Token 上限 {} · 用量待上报", grouped(limit))),
        (used, 0) => Some(format!("Token 用量 {}", grouped(used))),
        (used, limit) => Some(format!("Token 用量 {} / {}", grouped(used), grouped(limit))),
    }
}

fn time_exhausted(s: &State) -> bool {
    s.usage
        .is_some_and(|u| u.budget_s > 0 && u.elapsed_s >= u.budget_s)
}

fn tokens_exhausted(s: &State) -> bool {
    s.token_usage
        .is_some_and(|u| u.budget_tokens > 0 && u.tokens >= u.budget_tokens)
}

/// A midpoint pause uses the existing allowance. A late token report can
/// still exhaust it before the user decides to continue.
pub fn checkpoint(s: &State) -> bool {
    s.budget_paused() && !time_exhausted(s) && !tokens_exhausted(s)
}

pub fn resume_label(s: &State, voice: bool) -> &'static str {
    match (checkpoint(s), s.turn == Turn::Stopped, voice) {
        (true, true, false) => "恢复会话",
        (true, true, true) => "恢复会话并打开麦克风",
        (true, false, false) => "继续任务",
        (true, false, true) => "继续任务并打开麦克风",
        (false, true, false) => "追加额度并恢复会话",
        (false, true, true) => "追加额度并恢复会话，同时打开麦克风",
        (false, false, false) => "追加额度并继续",
        (false, false, true) => "追加额度并继续，同时打开麦克风",
    }
}

/// Only exhausted limits are extended. The cumulative limit can already
/// include previous extensions or an overshoot on the last model reply.
pub fn extension(s: &State) -> String {
    if checkpoint(s) {
        if s.turn == Turn::Stopped {
            return "已停手。恢复会话后等待新指令，不会重启刚才的任务，也不追加额度。".into();
        }
        return "会话已在用量达到 50% 时暂停。继续将使用剩余额度，不追加额度。".into();
    }
    let mut extra = Vec::new();
    if s.extension_minutes > 0 && time_exhausted(s) {
        extra.push(format!("{} 分钟", s.extension_minutes));
    }
    if s.extension_tokens > 0 && tokens_exhausted(s) {
        extra.push(format!("{} Token", grouped(s.extension_tokens)));
    }
    if s.turn == Turn::Stopped {
        let amount = if extra.is_empty() {
            "一份已用尽的额度".into()
        } else {
            extra.join(" 和 ")
        };
        format!("已停手。恢复会话将追加{amount}，随后等待新指令。")
    } else if extra.is_empty() {
        "会话已暂停。继续时仅为已用完的项目追加一份原定额度。".into()
    } else {
        format!("会话已暂停。继续将追加 {}。", extra.join(" 和 "))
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

fn caption(line: &Line) -> &'static str {
    match (line.speaker, line.is_final) {
        (Speaker::User, true) => "你",
        (Speaker::User, false) => "你 · 转写中",
        (Speaker::Model, true) => "模型",
        (Speaker::Model, false) => "模型 · 回复中",
    }
}

/// Stop at the most recent request. An old answer below a fresh
/// correction would look like the model had already responded to it.
pub fn recent(s: &State) -> Vec<Row> {
    let mut rows = Vec::with_capacity(2);
    for line in s.conversation.iter().rev() {
        let mine = line.speaker == Speaker::User;
        if !mine && !rows.is_empty() {
            continue;
        }
        let mut text = line.text.trim();
        if !text.is_empty() {
            let mut clipped = false;
            if let Some((end, _)) = text.char_indices().nth(160) {
                text = &text[..end];
                clipped = true;
            }
            rows.push(Row {
                index: usize::from(!mine),
                mine,
                caption: caption(line).into(),
                text: if clipped {
                    format!("{text}…")
                } else {
                    text.into()
                },
            });
        }
        if mine {
            break;
        }
    }
    rows.reverse();
    rows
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
                    add(
                        line.speaker == Speaker::User,
                        caption(line).into(),
                        line.text.clone(),
                    );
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
    if let Some(summary) = kotodama_proto::direct_pause_summary(message) {
        summary
    } else if message.starts_with("starting client:") {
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
    fn recent_shows_partial_then_final_and_never_pairs_a_correction_with_an_old_answer() {
        let mut s = State::default();
        let line = |speaker, text: &str, is_final| Line {
            speaker,
            text: text.into(),
            is_final,
        };
        s.conversation.extend([
            line(Speaker::User, "旧请求", true),
            line(Speaker::Model, "旧答复", true),
            line(Speaker::User, "改成蓝色", false),
        ]);
        let rows = recent(&s);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].caption, "你 · 转写中");
        s.conversation.back_mut().unwrap().is_final = true;
        s.conversation
            .push_back(line(Speaker::Model, "正在调整", false));
        let rows = recent(&s);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].text, "改成蓝色");
        assert_eq!(rows[1].caption, "模型 · 回复中");
        s.conversation
            .push_back(line(Speaker::Model, &"回".repeat(400), true));
        let rows = recent(&s);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[1].caption, "模型");
        assert!(rows[1].text.ends_with('…'));
        assert_eq!(rows[1].text.chars().count(), 161);
        assert_eq!(
            Page::Talk
                .rows(&s, None)
                .last()
                .unwrap()
                .text
                .chars()
                .count(),
            400
        );
    }

    #[test]
    fn token_display_uses_exact_cumulative_counts_and_hides_unreported_values() {
        let reading = |tokens, budget_tokens| {
            super::tokens(TokenUsage {
                tokens,
                budget_tokens,
            })
        };
        assert_eq!(reading(0, 0), None);
        assert_eq!(
            reading(0, 1000).as_deref(),
            Some("Token 上限 1,000 · 用量待上报")
        );
        assert_eq!(reading(123, 0).as_deref(), Some("Token 用量 123"));
        assert_eq!(
            reading(1234567, 1000000).as_deref(),
            Some("Token 用量 1,234,567 / 1,000,000")
        );
        assert_eq!(
            reading(u64::MAX, 0).as_deref(),
            Some("Token 用量 18,446,744,073,709,551,615")
        );
    }

    #[test]
    fn midpoint_uses_the_existing_allowance_until_either_limit_is_hit() {
        let mut s = State::default();
        s.session_id = Some("s".into());
        s.usage = Some(Usage {
            elapsed_s: 30,
            budget_s: 60,
            paused: true,
            ..Default::default()
        });
        assert!(checkpoint(&s));
        assert!(extension(&s).contains("50%") && extension(&s).contains("不追加额度"));
        s.turn = Turn::Stopped;
        assert_eq!(resume_label(&s, false), "恢复会话");
        assert_eq!(resume_label(&s, true), "恢复会话并打开麦克风");
        assert!(extension(&s).contains("等待新指令"));
        s.turn = Turn::Ready;
        s.token_usage = Some(TokenUsage {
            tokens: 101,
            budget_tokens: 100,
        });
        assert!(!checkpoint(&s));
        s.token_usage.as_mut().unwrap().budget_tokens = 0;
        assert!(checkpoint(&s));
        s.usage.as_mut().unwrap().elapsed_s = 60;
        assert!(!checkpoint(&s));
        s.usage.as_mut().unwrap().budget_s = 0;
        s.token_usage = Some(TokenUsage {
            tokens: 53,
            budget_tokens: 100,
        });
        assert!(checkpoint(&s));
        s.usage.as_mut().unwrap().paused = false;
        assert!(!checkpoint(&s));
        s.usage.as_mut().unwrap().paused = true;
        s.session_id = None;
        assert!(!checkpoint(&s));
    }

    #[test]
    fn extension_names_only_the_limits_hit_and_the_original_increments() {
        let mut s = State::default();
        s.extension_minutes = 15;
        s.extension_tokens = 5000;
        s.usage = Some(Usage {
            elapsed_s: 1200,
            budget_s: 1800,
            paused: true,
            ..Default::default()
        });
        s.token_usage = Some(TokenUsage {
            tokens: 10223,
            budget_tokens: 10000,
        });
        let hint = extension(&s);
        assert!(hint.contains("5,000 Token") && !hint.contains("分钟"));
        s.usage.as_mut().unwrap().elapsed_s = 1800;
        assert!(extension(&s).contains("15 分钟 和 5,000 Token"));
        s.token_usage = None;
        let hint = extension(&s);
        assert!(hint.contains("15 分钟") && !hint.contains("Token"));
    }

    #[test]
    fn allowance_is_optional_and_pausing_preserves_the_connection_but_disables_send() {
        let mut u = Usage {
            elapsed_s: 65,
            actions: 8,
            ..Default::default()
        };
        assert_eq!(usage(u), "已用 01:05 · 8 次操作");
        u.budget_s = 7200;
        assert_eq!(usage(u), "已用 01:05 / 2:00:00 · 8 次操作");
        let c = Controls::new(Status::Paused, 0);
        assert!(c.connected && c.running && c.paused);
        assert_eq!(c.status, "已暂停");
        for draft in ["hello", "y", "/teach", "/act", "/clear", "/speed thorough"] {
            assert!(!c.can_send(draft, false));
        }
    }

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
