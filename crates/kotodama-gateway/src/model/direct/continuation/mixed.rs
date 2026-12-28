//! Additional actions require an expected visual effect. This state holds
//! neither an input value nor a replayable action. A focus is single-use.
use super::{
    browsing, context,
    evidence::{Area, Change},
};
use kotodama_proto::{Action, Point};
use std::ops::Range;

#[derive(Clone, Copy, PartialEq)]
enum Field {
    Search,
    Editor,
}

#[derive(Default)]
enum Effect {
    #[default]
    View,
    Switch,
    Focus(Field, Option<Point>),
    Choice(Point),
    Selected(Area),
    Formatted(Area),
    Typed(Area, Range<usize>),
}

#[derive(Default)]
pub(super) struct Workflow {
    expected: Effect,
    pub(super) mixed: bool,
}

fn has(goal: &str, phrases: &[&str], words: &[&str]) -> bool {
    phrases.iter().any(|s| goal.contains(s))
        || goal
            .split(|c: char| !c.is_ascii_alphanumeric())
            .any(|word| words.contains(&word))
}

// The privacy and gateway classifiers are checked independently. Also
// veto account destinations, interpreters, and explicit negative wording.
pub(super) fn sensitive_target(goal: &str) -> bool {
    const ZH: &str = "账号 帐号 账户 帐户 用户名 邮箱 邮件 手机 电话 地址 证件 姓名 终端 命令 脚本 网址 签名 聊天 消息 收件人 密文 机密 保密 凭据 邀请码 安全码 不填 别填 不要 禁止 不可 不能";
    const EN: &str = "account username user email mail login phone address recipient message chat credential bank card ssn url terminal console shell script command sudo curl wget bash zsh ssh git python powershell exec run never not without";
    ZH.split_whitespace().any(|word| goal.contains(word))
        || goal
            .split(|c: char| !c.is_ascii_alphanumeric())
            .any(|word| {
                !word.is_empty() && EN.split_whitespace().any(|w| word.eq_ignore_ascii_case(w))
            })
}

fn field_requested(field: Field, goal: &str) -> bool {
    match field {
        Field::Search => has(
            goal,
            &["搜索", "查询", "查找", "检索", "筛选"],
            &["search", "find", "filter", "lookup"],
        ),
        Field::Editor => has(
            goal,
            &[
                "填写",
                "填入",
                "填为",
                "填上",
                "写入",
                "编辑",
                "录入",
                "标注",
                "加粗",
                "斜体",
                "下划线",
            ],
            &[
                "fill",
                "write",
                "insert",
                "edit",
                "label",
                "bold",
                "italic",
                "underline",
            ],
        ),
    }
}

// The payload must be a complete literal in the user's own instruction.
// Reject numbers alone, identifiers, punctuation, command syntax and
// implicit substitutions. Keep just the offsets until the next observation.
fn literal(goal: &str, field: Field, text: &str) -> Option<Range<usize>> {
    if !(2..=32).contains(&text.chars().count())
        || text.trim() != text
        || !text
            .chars()
            .all(|c| c.is_ascii_alphabetic() || ('一'..='鿿').contains(&c) || c == ' ')
        || text
            .split_ascii_whitespace()
            .any(|word| word.is_ascii() && word.len() > 16)
        || browsing::consequential(text)
        || context::acknowledgement(text)
        || sensitive_target(goal)
    {
        return None;
    }
    for (open, close) in [
        ('“', '”'),
        ('「', '」'),
        ('『', '』'),
        ('"', '"'),
        ('‘', '’'),
        ('\'', '\''),
    ] {
        for (i, _) in goal.match_indices(&format!("{open}{text}{close}")) {
            let start = i + open.len_utf8();
            // Binding the verb to this exact pair of quotes prevents a
            // second quoted field label or document title from becoming data.
            let before = goal[..i]
                .trim_end_matches([' ', ':', '：'])
                .to_ascii_lowercase();
            let after = goal[start + text.len() + close.len_utf8()..].trim_start();
            let (verbs, english): (&[&str], &[&str]) = match field {
                Field::Search => (
                    &["搜索", "查找", "查询", "筛选", "检索"],
                    &["search", "search for", "find", "filter by", "look up"],
                ),
                Field::Editor => (
                    &["填写", "填写为", "填为", "填入", "填上", "写入", "录入"],
                    &["fill", "fill in", "fill with", "write", "insert"],
                ),
            };
            if verbs.iter().any(|v| {
                before.ends_with(v) || before.ends_with(['把', '将']) && after.starts_with(v)
            }) || english.iter().any(|v| {
                before.strip_suffix(v).is_some_and(|prefix| {
                    prefix.is_empty() || prefix.ends_with(char::is_whitespace)
                })
            }) {
                return Some(start..start + text.len());
            }
        }
    }
    None
}

pub(super) fn typing(action: &Action, intent: &str) -> bool {
    matches!(action, Action::TypeText { .. })
        && matches!(
            intent,
            "type_text"
                | "input_text"
                | "type_query"
                | "search_query"
                | "fill_field"
                | "fill_cell"
                | "insert_text"
        )
}

impl Workflow {
    pub(super) fn literal_matches(&self, goal: &str, action: &Action) -> bool {
        matches!((&self.expected, action), (Effect::Typed(_, span), Action::TypeText { text })
            if goal.get(span.clone()) == Some(text.as_str()))
    }

    pub(super) fn may_change_page(&self) -> bool {
        matches!(self.expected, Effect::View | Effect::Switch)
    }

    pub(super) fn target(&self) -> Option<Point> {
        match self.expected {
            Effect::Focus(_, at) => at,
            Effect::Choice(at) => Some(at),
            _ => None,
        }
    }

    pub(super) fn track(
        &mut self,
        change: Change,
        action: &Action,
        intent: &str,
        goal: &str,
    ) -> bool {
        let mut focus = None;
        let mut selected = None;
        match self.expected {
            Effect::View => (),
            Effect::Switch if change.new_page && change.field.is_none() => (),
            Effect::Choice(_) if change.on_target => (),
            Effect::Focus(field, at) => {
                let Some(area) = change.field else {
                    return false;
                };
                if !area.wide() || at.is_some() && !change.on_target {
                    return false;
                }
                focus = Some((field, area));
            }
            Effect::Selected(area) if change.field.is_some_and(|f| f.within(area)) => {
                selected = change.field
            }
            Effect::Typed(area, _) | Effect::Formatted(area)
                if change.field.is_some_and(|f| f.within(area)) => {}
            _ => return false,
        }

        if browsing::ordinary_input(action, intent) {
            // A mixed task may contain an ordinary single selection. It
            // never inherits (or replaces) a pending local checkbox group.
            self.expected = match action {
                Action::Click { at: Some(at), .. }
                    if matches!(intent, "select_item" | "select_option" | "select_row")
                        && (self.mixed || goal.contains("勾选")) =>
                {
                    self.mixed = true;
                    Effect::Choice(*at)
                }
                _ => Effect::View,
            };
            return true;
        }
        let lower = goal.to_ascii_lowercase();
        if sensitive_target(&lower) {
            return false;
        }
        let mut guard = crate::safety::SemanticGuard::default();
        guard.user_text(goal);
        guard.intent(intent);
        if guard.check(action).is_some() {
            return false;
        }
        self.expected = match action {
            Action::Click { at: Some(at), .. } if browsing::ordinary_input(action, "click") => {
                match intent {
                    "focus_search" | "focus_search_field" | "click_search_box"
                    | "focus_search_box"
                        if field_requested(Field::Search, &lower) =>
                    {
                        Effect::Focus(Field::Search, Some(*at))
                    }
                    "focus_field" | "focus_editor" | "focus_cell" | "select_cell" | "edit_cell"
                        if field_requested(Field::Editor, &lower) =>
                    {
                        Effect::Focus(Field::Editor, Some(*at))
                    }
                    "switch_app" | "switch_window" if switch_requested(&lower) => Effect::Switch,
                    _ => return false,
                }
            }
            Action::TypeText { text } if typing(action, intent) => {
                let Some((field, area)) = focus else {
                    return false;
                };
                if matches!(intent, "type_query" | "search_query") && field != Field::Search
                    || matches!(intent, "fill_field" | "fill_cell" | "insert_text")
                        && field != Field::Editor
                {
                    return false;
                }
                let Some(span) = literal(goal, field, text) else {
                    return false;
                };
                Effect::Typed(area, span)
            }
            Action::Key { combo, repeat: 1 } => {
                // A normalizer can silently discard duplicate or empty parts.
                // Accept exact Mac shortcuts only, paired with their purpose.
                let combo = combo.to_ascii_lowercase();
                let combo = combo.replace("command+", "cmd+").replace("super+", "cmd+");
                match (combo.as_str(), intent) {
                    (
                        "cmd+tab" | "cmd+shift+tab" | "shift+cmd+tab",
                        "switch_app" | "switch_application" | "switch_window",
                    ) if switch_requested(&lower) => Effect::Switch,
                    ("ctrl+tab" | "ctrl+shift+tab", "switch_tab")
                    | ("pagedown", "page_down" | "next_page" | "scroll_down")
                    | ("pageup", "page_up" | "previous_page" | "scroll_up") => Effect::Switch,
                    (
                        "cmd+f",
                        "find" | "open_find" | "find_in_page" | "open_search" | "focus_search",
                    ) if field_requested(Field::Search, &lower) => {
                        Effect::Focus(Field::Search, None)
                    }
                    (
                        "shift+cmd+right" | "cmd+shift+right" | "shift+cmd+left" | "cmd+shift+left",
                        "select_text" | "select_line",
                    ) => {
                        let Some((Field::Editor, area)) = focus else {
                            return false;
                        };
                        Effect::Selected(area)
                    }
                    ("cmd+b", "bold" | "toggle_bold" | "format_bold")
                        if has(&lower, &["加粗"], &["bold"]) =>
                    {
                        let Some(area) = selected else {
                            return false;
                        };
                        Effect::Formatted(area)
                    }
                    ("cmd+i", "italic" | "toggle_italic" | "format_italic")
                        if has(&lower, &["斜体"], &["italic"]) =>
                    {
                        let Some(area) = selected else {
                            return false;
                        };
                        Effect::Formatted(area)
                    }
                    ("cmd+u", "underline" | "toggle_underline" | "format_underline")
                        if has(&lower, &["下划线"], &["underline"]) =>
                    {
                        let Some(area) = selected else {
                            return false;
                        };
                        Effect::Formatted(area)
                    }
                    _ => return false,
                }
            }
            _ => return false,
        };
        self.mixed = true;
        true
    }
}

fn switch_requested(goal: &str) -> bool {
    has(
        goal,
        &[
            "跨应用",
            "应用间",
            "应用之间",
            "切换应用",
            "切换窗口",
            "切换到另一个应用",
            "窗口间",
            "窗口之间",
            "跨窗口",
        ],
        &["apps", "applications", "windows"],
    )
}
