//! What the two windows and the tray say about the same session.

use kotodama_app_core::{
    ActionEntry, Line, Mode, Speaker, State, Status, TokenUsage, ToolConfirmation, Turn, Usage,
};
use kotodama_proto::{Action, ActionStatus, MouseButton, Point, ScrollDirection};

pub const DRY: &str = "演练 · 不会真的操作";
pub const UNSAFE: &str = "警告 · 已放行所有操作（unsafe_allow_all）";

// Client refusal diagnostics cross the helper boundary as text. Match the
// exact status AND reason, and never infer a stop or a resumable task from it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Handoff {
    Yielded,
    Partial,
}

pub fn handoff(entry: &ActionEntry) -> Option<Handoff> {
    match (entry.status, entry.error.as_deref()) {
        (Some(ActionStatus::Stale), Some(kotodama_proto::ACTION_TARGET_BUSY)) => {
            Some(Handoff::Yielded)
        }
        (Some(ActionStatus::Cancelled), Some(kotodama_proto::ACTION_PARTIAL_TAKEOVER)) => {
            Some(Handoff::Partial)
        }
        _ => None,
    }
}

pub fn current_handoff(old: &State, now: &State, previous: Option<Handoff>) -> Option<Handoff> {
    let last = now.actions.iter().skip(now.closed_actions()).next_back()?;
    let kind = handoff(last)?;
    if old.session_id != now.session_id || old.retry != now.retry {
        return None;
    }
    if old
        .actions
        .back()
        .is_none_or(|a| a.action_id != last.action_id || handoff(a) != Some(kind))
    {
        return Some(kind);
    }
    if now.sent != old.sent
        || now.turn == Turn::Waiting && old.turn != Turn::Waiting
        || now.turn == Turn::Ready
        || kind == Handoff::Yielded && matches!(now.turn, Turn::Stopped | Turn::Ended)
    {
        return None;
    }
    previous
}

/// A local handoff can finish by itself. Only the gateway's retained task
/// and allowance states have a Continue button.
pub fn guidance(
    s: &State,
    pausing: bool,
    pause: bool,
    retry: bool,
    handoff: Option<Handoff>,
) -> Option<&'static str> {
    if s.budget_paused() || !s.confirmations.is_empty() || !s.tools.is_empty() {
        return None;
    }
    if handoff == Some(Handoff::Partial) {
        return Some("接管时操作已中断，可能已有部分输入生效。请先核对画面，避免重复操作。");
    }
    if s.turn == Turn::Stopped {
        return Some(if s.mic_on {
            "已取消本轮，仍在接收音频。要继续请重新说明任务，结束会话可断开连接。"
        } else {
            "已取消本轮，已完成的操作不会撤销。连接仍在，可以发送新指令。"
        });
    }
    if retry {
        return Some(if s.mic_on {
            "麦克风仍开着，可关麦后接管。核对画面后点「继续执行」，点「停手」取消续跑。"
        } else {
            "现在可以接管。核对画面后点「继续执行」，点「停手」取消续跑。"
        });
    }
    if pausing {
        return Some("正在请求暂停，等显示「任务已暂停」再接管。紧急时点「停手」。");
    }
    if s.turn == Turn::NeedsUser {
        return Some("请接手处理这一步，完成后发消息说明结果。不要把密码或验证码发给模型。");
    }
    if matches!(s.turn, Turn::Waiting | Turn::Replying | Turn::Interrupted)
        && handoff == Some(Handoff::Yielded)
    {
        return Some("临时接管中，模型已让出目标，稍后可能继续。要取消本轮请点「停手」。");
    }
    pause.then_some("点「暂停」后等提示再接管，可稍后继续。「停手」取消本轮，保留会话。")
}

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
    pub copyable: bool,
}

fn caption(line: &Line, closed: bool) -> &'static str {
    match (line.speaker, line.is_final) {
        (Speaker::User, true) => "你",
        (Speaker::User, false) if closed => "你 · 转写中断",
        (Speaker::User, false) => "你 · 转写中",
        (Speaker::Model, true) => "模型",
        (Speaker::Model, false) if closed => "模型 · 回复中断",
        (Speaker::Model, false) => "模型 · 回复中",
    }
}

/// Stop at the most recent request. An old answer below a fresh
/// correction would look like the model had already responded to it.
pub fn recent(s: &State) -> Vec<Row> {
    let mut rows = Vec::with_capacity(2);
    // Don't pair a fresh connection's reply with an old request. After
    // disconnect the last exchange remains visible, marked as interrupted.
    let start = if s.session_id.is_some() || s.status() == Status::Starting {
        s.closed_lines()
    } else {
        0
    };
    for (i, line) in s.conversation.iter().enumerate().skip(start).rev() {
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
                caption: caption(line, i < s.closed_lines()).into(),
                copyable: false,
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
        let mut add = |mine, caption, text, copyable| {
            rows.push(Row {
                index: rows.len(),
                mine,
                caption,
                text,
                copyable,
            })
        };
        match self {
            Self::Talk => {
                let latest = s
                    .conversation
                    .iter()
                    .rposition(|l| l.speaker == Speaker::User);
                for (i, line) in s.conversation.iter().enumerate() {
                    add(
                        line.speaker == Speaker::User,
                        caption(line, i < s.closed_lines()).into(),
                        line.text.clone(),
                        line.is_final
                            && line.speaker == Speaker::Model
                            && !line.text.trim().is_empty(),
                    );
                    if Some(i) == latest && line.is_final && s.turn_actions > 0 {
                        let shown = s.turn_actions.min(4).min(s.actions.len());
                        let steps = s
                            .actions
                            .iter()
                            .skip(s.actions.len() - shown)
                            .enumerate()
                            .map(|(j, a)| {
                                let n = s.turn_actions - shown + j + 1;
                                format!("{n}.  {}", step_summary(s, a))
                            })
                            .collect::<Vec<_>>()
                            .join("\n");
                        let title = if s.turn_actions > shown {
                            format!("最近 {shown} 步 · 本轮共 {} 步", s.turn_actions)
                        } else {
                            "本轮操作".into()
                        };
                        add(false, title, steps, false);
                    }
                }
            }
            Self::Actions => {
                for (i, a) in s.actions.iter().enumerate() {
                    add(
                        false,
                        action_caption(a, i < s.closed_actions()),
                        action(&a.action),
                        false,
                    );
                }
            }
            Self::Logs => {
                for line in &s.logs {
                    add(false, String::new(), line.clone(), false);
                }
                if let Some(message) = note {
                    add(false, "应用".into(), message, false);
                }
            }
        }
        rows
    }
}

/// Show only a bounded label and the receipt, never arbitrary input,
/// coordinates, destination names, or executor errors in conversation.
pub fn step_summary(s: &State, entry: &ActionEntry) -> String {
    let verb = kotodama_proto::app::step_label(&entry.action);
    let state = match entry.status {
        None if s.session_id.is_none() => "结果未知",
        None if s
            .confirmations
            .iter()
            .any(|q| q.action_id == entry.action_id) =>
        {
            "待确认"
        }
        None => "等待结果",
        Some(ActionStatus::Done) if entry.mode == Mode::DryRun => "已演练",
        Some(ActionStatus::Done) => "已执行",
        Some(ActionStatus::Failed) => "失败",
        Some(ActionStatus::Cancelled) => "已取消",
        Some(ActionStatus::Blocked) => "已拦截",
        Some(ActionStatus::Stale) => "已跳过",
    };
    format!("{verb} · {state}")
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
        Action::EditDocument { operation, .. } => match operation {
            kotodama_proto::DocumentOp::AppendLine => "在文末追加并读回核对",
            kotodama_proto::DocumentOp::PrependLine => "在文首插入并读回核对",
            kotodama_proto::DocumentOp::Replace => "替换唯一匹配的文字并读回核对",
        }
        .into(),
        Action::TypeText { text } => format!("输入「{text}」"),
        Action::Key { combo, repeat } => format!("按 {combo} {repeat} 次"),
        Action::HoldKey { combo, duration_ms } => format!("按住 {combo} {duration_ms} 毫秒"),
        Action::LaunchApp { app } => format!("打开应用「{}」", app.name()),
        Action::Wait { duration_ms } => format!("等待 {duration_ms} 毫秒"),
    }
}

fn action_caption(entry: &ActionEntry, closed: bool) -> String {
    if closed && entry.status.is_none() {
        return "连接已结束 · 结果未知，请核对画面后再操作".into();
    }
    outcome(entry)
}

pub fn outcome(entry: &ActionEntry) -> String {
    match handoff(entry) {
        Some(Handoff::Yielded) => return "临时接管 · 已让出目标，跳过这一步".into(),
        Some(Handoff::Partial) => return "接管时中断 · 操作可能部分完成，请核对画面".into(),
        None => {}
    }
    let result = match entry.status {
        None => "等待结果",
        Some(ActionStatus::Done) => match entry.mode {
            Mode::DryRun => "已演练，未实际操作",
            Mode::Live => "已执行",
        },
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
    fn silent_turns_show_bounded_receipts_without_input_or_errors() {
        let mut s = State::default();
        s.conversation.push_back(Line {
            speaker: Speaker::User,
            text: "查看网页".into(),
            is_final: true,
        });
        for i in 0..6 {
            s.actions.push_back(ActionEntry {
                action_id: i.to_string(),
                action: Action::TypeText {
                    text: "private".into(),
                },
                mode: Mode::Live,
                status: Some(if i == 5 {
                    ActionStatus::Stale
                } else {
                    ActionStatus::Done
                }),
                error: Some("unsanitized".into()),
            });
        }
        s.turn_actions = 5;
        let rows = Page::Talk.rows(&s, None);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[1].caption, "最近 4 步 · 本轮共 5 步");
        assert_eq!(
            rows[1].text,
            "2.  输入文字 · 已执行\n3.  输入文字 · 已执行\n4.  输入文字 · 已执行\n5.  输入文字 · 已跳过"
        );
        assert!(!rows[1].copyable);
        s.turn_actions = 0;
        assert_eq!(Page::Talk.rows(&s, None).len(), 1);
    }

    #[test]
    fn closed_history_distinguishes_missing_results_from_live_previews() {
        for (speaker, live, interrupted, complete) in [
            (Speaker::User, "你 · 转写中", "你 · 转写中断", "你"),
            (Speaker::Model, "模型 · 回复中", "模型 · 回复中断", "模型"),
        ] {
            let mut line = Line {
                speaker,
                text: "片段".into(),
                is_final: false,
            };
            assert_eq!(caption(&line, false), live);
            assert_eq!(caption(&line, true), interrupted);
            line.is_final = true;
            assert_eq!(caption(&line, true), complete);
        }
        let mut entry = ActionEntry {
            action_id: "test".into(),
            action: Action::Wait { duration_ms: 1 },
            mode: Mode::Live,
            status: None,
            error: None,
        };
        assert_eq!(action_caption(&entry, false), "等待结果");
        assert!(action_caption(&entry, true).contains("结果未知"));
        entry.status = Some(ActionStatus::Done);
        assert_eq!(action_caption(&entry, true), "已执行");
    }

    #[test]
    fn mixed_action_history_and_outcome_use_each_actions_original_mode() {
        let mut s = State::default();
        for mode in [Mode::Live, Mode::DryRun] {
            s.actions.push_back(ActionEntry {
                action_id: "same-id".into(),
                action: Action::Key {
                    combo: "tab".into(),
                    repeat: 1,
                },
                mode,
                status: Some(ActionStatus::Done),
                error: None,
            });
        }
        let captions = ["已执行", "已演练，未实际操作"];
        for current in [Mode::DryRun, Mode::Live] {
            s.mode = current;
            let rows = Page::Actions.rows(&s, None);
            assert_eq!(rows.len(), 2);
            for (i, expected) in captions.into_iter().enumerate() {
                let entry = &s.actions[i];
                assert_eq!(outcome(entry), expected);
                assert_eq!(action_caption(entry, true), expected);
                assert_eq!(rows[i].caption, expected);
            }
        }
    }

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
    fn launch_app_names_the_application_in_review_and_history() {
        let launch = Action::LaunchApp {
            app: kotodama_proto::MacApp::TextEdit,
        };
        assert_eq!(action(&launch), "打开应用「TextEdit」");
        let mut state = State::default();
        state.actions.push_back(ActionEntry {
            action_id: "launch".into(),
            action: launch,
            mode: Mode::DryRun,
            status: Some(ActionStatus::Done),
            error: None,
        });
        assert_eq!(
            Page::Actions.rows(&state, None)[0].text,
            "打开应用「TextEdit」"
        );
    }

    #[test]
    fn action_and_its_outcome_are_words() {
        let entry = ActionEntry {
            action_id: "3".into(),
            mode: Mode::Live,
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

#[cfg(test)]
mod handoff_tests {
    use super::*;

    #[test]
    fn temporary_takeover_is_bound_to_the_latest_action_and_cleared_on_a_new_turn() {
        let mut a = ActionEntry {
            action_id: "first".into(),
            action: Action::Wait { duration_ms: 1 },
            mode: Mode::Live,
            status: Some(ActionStatus::Stale),
            error: Some("user input at action target; recheck fresh frame".into()),
        };
        let mut old = State::default();
        old.session_id = Some("s".into());
        old.turn = Turn::Waiting;
        let mut current = old.clone();
        current.actions.push_back(a.clone());
        let kind = current_handoff(&old, &current, None);
        assert_eq!(kind, Some(Handoff::Yielded));
        assert!(outcome(&a).contains("临时接管"));
        assert!(
            guidance(&current, false, true, false, kind)
                .unwrap()
                .contains("可能继续")
        );
        old = current.clone();
        current.sent += 1;
        assert_eq!(current_handoff(&old, &current, kind), None);
        assert_eq!(current_handoff(&current, &current, None), None);
        a.status = Some(ActionStatus::Cancelled);
        assert_eq!(handoff(&a), None);
        a.error =
            Some("user took over during input; check partial action before continuing".into());
        assert!(outcome(&a).contains("部分完成"));
        current.actions.push_back(a.clone());
        assert_eq!(
            current_handoff(&old, &current, None),
            Some(Handoff::Partial)
        );
        current.retry += 1;
        assert_eq!(current_handoff(&old, &current, None), None);
        a.error = Some("frame changed".into());
        assert_eq!(handoff(&a), None);
    }

    #[test]
    fn pause_request_is_not_an_acknowledgement_or_a_stop() {
        let mut s = State::default();
        s.session_id = Some("s".into());
        s.turn = Turn::Replying;
        assert!(
            guidance(&s, true, true, false, None)
                .unwrap()
                .contains("正在请求暂停")
        );
        s.turn = Turn::Failed;
        s.mic_on = true;
        let resume = guidance(&s, false, false, true, None).unwrap();
        assert!(resume.contains("继续执行") && resume.contains("「停手」取消续跑"));
        assert!(resume.contains("可关麦后接管"));
        s.turn = Turn::Stopped;
        let stopped = guidance(&s, true, false, false, Some(Handoff::Yielded)).unwrap();
        assert!(stopped.contains("已取消本轮") && !stopped.contains("继续执行"));
        s.usage = Some(Usage {
            paused: true,
            ..Default::default()
        });
        assert!(guidance(&s, false, true, true, None).is_none());
    }
}
