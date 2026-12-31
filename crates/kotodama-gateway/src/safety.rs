//! Action safety policy.
//!
//! Every action the model proposes passes through [`SafetyMonitor::check`]
//! *before* it reaches the desktop. The verdict is one of:
//! * `Allow`   – forward immediately (the fast path; no added latency)
//! * `Confirm` – ask the human on the client first
//! * `Block`   – never run; the model gets a `blocked` result
//!
//! The declarative policy (TOML) is complemented by [`SemanticGuard`], which
//! can request local review but can never grant permission or override a block.

use std::collections::VecDeque;
use std::path::Path;

use kotodama_proto::record::Verdict;
use kotodama_proto::{Action, MouseButton, Point, StreamGeometry};
use serde::{Deserialize, Serialize};

/// A rectangle in *stream* pixels.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Region {
    pub name: String,
    pub x0: i32,
    pub y0: i32,
    pub x1: i32,
    pub y1: i32,
}

impl Region {
    fn contains(&self, p: Point) -> bool {
        p.x >= self.x0 && p.x < self.x1 && p.y >= self.y0 && p.y < self.y1
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SafetyPolicy {
    /// Key combos that are never sent (normalised, e.g. "ctrl+alt+delete").
    pub blocked_keys: Vec<String>,
    /// Key combos that need a human yes.
    pub confirm_keys: Vec<String>,
    /// Case-insensitive substrings that block a `type_text`.
    pub blocked_text: Vec<String>,
    /// Case-insensitive substrings that need confirmation in a `type_text`.
    pub confirm_text: Vec<String>,
    /// Clicks/drags/scrolls inside these regions need confirmation.
    pub confirm_regions: Vec<Region>,
    /// Longest text a single `type_text` may carry.
    pub max_text_len: usize,
    /// Longest wait/hold the model may request.
    pub max_duration_ms: u64,
    /// Runaway guard: more than this many actions in any 1 s window are blocked.
    pub max_actions_per_sec: usize,
    /// Reject actions whose points fall outside the stream frame.
    pub reject_out_of_bounds: bool,
}

impl Default for SafetyPolicy {
    fn default() -> Self {
        Self {
            blocked_keys: vec!["ctrl+alt+delete".into(), "ctrl+alt+backspace".into()],
            confirm_keys: vec![
                "alt+f4".into(),
                "super+q".into(),
                "super+l".into(),
                "ctrl+q".into(),
                "ctrl+w".into(),
                "ctrl+shift+delete".into(),
            ],
            blocked_text: vec![
                "rm -rf /".into(),
                ":(){ :|:& };:".into(),
                "mkfs.".into(),
                "format c:".into(),
            ],
            confirm_text: vec![
                "sudo ".into(),
                "rm -rf".into(),
                "curl ".into(),
                "| sh".into(),
                "| bash".into(),
                "password".into(),
                "passwd".into(),
                "drop table".into(),
                "git push --force".into(),
            ],
            confirm_regions: Vec::new(),
            max_text_len: 4000,
            max_duration_ms: 30_000,
            max_actions_per_sec: 40,
            reject_out_of_bounds: true,
        }
    }
}

impl SafetyPolicy {
    pub fn from_toml_file(path: &Path) -> anyhow::Result<Self> {
        Ok(toml::from_str(&std::fs::read_to_string(path)?)?)
    }

    /// A policy that allows everything (tests, benchmarks).
    pub fn permissive() -> Self {
        Self {
            blocked_keys: vec![],
            confirm_keys: vec![],
            blocked_text: vec![],
            confirm_text: vec![],
            confirm_regions: vec![],
            max_text_len: usize::MAX,
            max_duration_ms: u64::MAX,
            max_actions_per_sec: usize::MAX,
            reject_out_of_bounds: false,
        }
    }
}

fn is_modifier(key: &str) -> bool {
    matches!(key, "ctrl" | "alt" | "shift" | "super")
}

/// Normalises a key combo: lower case, aliases folded, modifiers sorted.
pub fn normalize_combo(combo: &str) -> String {
    let mut mods = Vec::new();
    let mut keys = Vec::new();
    for part in combo
        .split('+')
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
    {
        let p = match part.as_str() {
            "control" | "ctl" | "ctrl_l" | "control_l" => "ctrl".to_string(),
            "cmd" | "command" | "meta" | "win" | "windows" | "super_l" => "super".to_string(),
            "option" | "opt" | "alt_l" => "alt".to_string(),
            "shift_l" => "shift".to_string(),
            "del" => "delete".to_string(),
            "back_space" | "bksp" => "backspace".to_string(),
            "esc" => "escape".to_string(),
            "enter" | "kp_enter" => "return".to_string(),
            _ => part,
        };
        if is_modifier(&p) {
            mods.push(p);
        } else {
            keys.push(p);
        }
    }
    // The client treats "+" and the last "+" of "ctrl++" as a key.
    if combo == "+" || combo.ends_with("++") {
        keys.push("plus".into());
    }
    let order = |m: &String| {
        ["ctrl", "alt", "shift", "super"]
            .iter()
            .position(|x| x == m)
            .unwrap_or(9)
    };
    mods.sort_by_key(order);
    mods.dedup();
    mods.extend(keys);
    mods.join("+")
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Risk {
    Send,
    Share,
    Delete,
    Payment,
    Submit,
    Search,
    Sensitive,
}

impl Risk {
    // Reasons can be displayed, recorded and sent back to a model. Never
    // interpolate user text, typed data or the model's free-form label.
    fn reason(self) -> String {
        match self {
            Self::Send => "may send a message or email",
            Self::Share => "may share or publish data",
            Self::Delete => "may permanently delete data",
            Self::Payment => "may make a payment or place an order",
            Self::Submit | Self::Search => "may submit a form",
            Self::Sensitive => "may enter credentials or other sensitive data",
        }
        .into()
    }
}

fn contains_any(text: &str, phrases: &[&str]) -> bool {
    phrases.iter().any(|p| text.contains(p))
}

// Match English words, including snake_case intent labels, without matching
// "pay" in "payload" or "share" in "shared". Chinese has no such boundaries.
fn has_word(text: &str, words: &[&str]) -> bool {
    text.split(|c: char| !c.is_ascii_alphanumeric())
        .any(|word| words.contains(&word))
}

/// Use the same consequential-goal checks for optional local shortcuts.
pub(crate) fn review_goal(text: &str) -> bool {
    commit_goal(text).is_some() || sensitive_label(text)
}

/// Classify an intent without consuming the gateway's pending review.
pub(crate) fn review_intent(intent: &str) -> bool {
    intent_risk(intent).is_some()
}

/// A bound service lookup always requests submission review, even if the
/// proposed label is ordinary. Never replace another category of review.
pub(crate) fn compatible_with_submission(intent: &str) -> bool {
    matches!(
        intent_risk(intent),
        None | Some(Risk::Search | Risk::Submit)
    )
}

/// Preserve an already recognized review on a localized tool label.
/// Neither an unclassified proposal nor a literal search exemption can
/// become an authorized action through this path. Never forward the label.
pub(crate) fn localized_review_label(intent: &str) -> Option<&'static str> {
    if intent.is_ascii() || intent.chars().count() > 64 || intent.chars().any(char::is_control) {
        return None;
    }
    let label = match intent_risk(intent)? {
        Risk::Send => "send_message",
        Risk::Share => "share",
        Risk::Delete => "permanent_delete",
        Risk::Payment => "payment",
        Risk::Submit => "submit_form",
        Risk::Sensitive => "sensitive_input",
        Risk::Search => return None,
    };
    Some(label)
}

fn intent_risk(intent: &str) -> Option<Risk> {
    let lower = intent.trim().to_ascii_lowercase();
    match lower.as_str() {
        "sensitive_input" | "sensitive_data" | "credentials" => Some(Risk::Sensitive),
        "submit_search" | "submit_search_query" => Some(Risk::Search),
        "payment" | "transfer_money" | "place_order" => Some(Risk::Payment),
        "delete" => Some(Risk::Delete),
        "post" | "grant_access" => Some(Risk::Share),
        _ if sensitive_label(&lower) => Some(Risk::Sensitive),
        _ => commit_goal(&lower),
    }
}

// A question about an existing post is not an instruction to post. Match
// each occurrence separately so a second, imperative clause still counts.
fn requests_effect(text: &str, verb: &str) -> bool {
    text.match_indices(verb).any(|(i, _)| {
        let rest = text[i + verb.len()..].trim_start();
        if let Some(past) = rest.strip_prefix(['了', '过']) {
            let question = past.trim_start();
            if ["什么", "哪些", "多少", "几条", "几个", "几份", "几篇", "啥"]
                .iter()
                .any(|q| question.starts_with(q))
            {
                return false;
            }
        }
        // Keep the noun form narrow. In particular, "点击发布的按钮"
        // and "把今天发布的内容再发布一次" must still trigger review.
        let before = text[..i].trim_end();
        !(["的内容", "的视频", "的动态", "的帖子", "的消息", "的文章"]
            .iter()
            .any(|noun| rest.starts_with(noun))
            && contains_any(
                before,
                &["查看", "看看", "看一下", "查询", "查一下", "浏览"],
            )
            && !contains_any(before, &["点击", "点按", "按下", "帮我发", "帮我把"]))
    })
}

fn commit_goal(text: &str) -> Option<Risk> {
    let word = |words: &[&str]| has_word(text, words);
    let phrase = |phrases: &[&str]| contains_any(text, phrases);
    if word(&["pay", "buy", "purchase", "checkout"])
        || phrase(&[
            "place order",
            "place an order",
            "place the order",
            "transfer money",
            "confirm payment",
            "支付",
            "付款",
            "转账",
            "汇款",
            "下单",
            "购买",
            "结账",
        ])
    {
        Some(Risk::Payment)
    } else if (word(&["delete", "erase", "remove"])
        && word(&["permanent", "permanently", "forever", "account"]))
        || (word(&["empty"]) && word(&["trash", "bin"]))
        || phrase(&[
            "永久删除",
            "彻底删除",
            "清空回收站",
            "清空废纸篓",
            "注销账号",
            "删除账户",
        ])
    {
        Some(Risk::Delete)
    } else if word(&["share", "publish", "upload"])
        || phrase(&["make public", "grant access", "共享", "公开", "授予访问"])
        || ["分享", "发布", "上传"]
            .iter()
            .any(|v| requests_effect(text, v))
    {
        Some(Risk::Share)
    } else if word(&["send", "reply"])
        || (word(&["forward"]) && word(&["message", "mail", "email", "attachment"]))
        || phrase(&["发给", "发消息", "发邮件", "发个消息", "发一封", "发条消息"])
        || ["发送", "回复", "转发"]
            .iter()
            .any(|v| requests_effect(text, v))
    {
        Some(Risk::Send)
    } else if word(&["submit"]) || requests_effect(text, "提交") {
        Some(Risk::Submit)
    } else {
        None
    }
}

fn sensitive_label(text: &str) -> bool {
    has_word(
        text,
        &[
            "password", "passwd", "passcode", "otp", "cvv", "ssn", "apikey",
        ],
    ) || contains_any(
        text,
        &[
            "api key",
            "api_key",
            "api-key",
            "access token",
            "access_token",
            "secret_key",
            "private key",
            "verification code",
            "one-time code",
            "credit card",
            "card number",
            "密码",
            "验证码",
            "口令",
            "密钥",
            "私钥",
            "令牌",
            "身份证",
            "银行卡",
            "信用卡",
        ],
    )
}

// Check contiguous card-like numbers with optional spaces/hyphens. A plain
// number (order ID, date, etc.) is weak evidence without a valid Luhn sum.
fn has_card_number(text: &str) -> bool {
    text.split(|c: char| !c.is_ascii_digit() && c != ' ' && c != '-')
        .any(|run| {
            let mut count = 0;
            let mut sum = 0;
            for byte in run.bytes().rev().filter(u8::is_ascii_digit) {
                if count == 19 {
                    return false;
                }
                let mut digit = byte - b'0';
                if count % 2 == 1 {
                    digit *= 2;
                    if digit > 9 {
                        digit -= 9;
                    }
                }
                sum += digit;
                count += 1;
            }
            count >= 13 && sum != 0 && sum % 10 == 0
        })
}

fn typed_risk(text: &str) -> Option<Risk> {
    let lower = text.to_ascii_lowercase();
    let text = lower.trim();
    if (sensitive_label(text)
        && (text.contains(['=', ':', '：']) || text.bytes().any(|b| b.is_ascii_digit())))
        || contains_any(text, &["bearer ", "private key-----", "token=", "secret="])
        || text
            .split(|c: char| !c.is_ascii_alphanumeric() && c != '_' && c != '-')
            .any(|s| {
                s.len() >= 16
                    && ["sk-", "ghp_", "github_pat_", "xoxb-", "akia"]
                        .iter()
                        .any(|prefix| s.starts_with(prefix))
            })
        || has_card_number(text)
    {
        Some(Risk::Sensitive)
    } else if text.lines().map(str::trim_start).any(|line| {
        line.starts_with("rm -rf ")
            || line.starts_with("rm -fr ")
            || line.starts_with("drop database ")
            || line.starts_with("drop table ")
    }) {
        Some(Risk::Delete)
    } else if text.starts_with("git push ") || text == "git push" {
        Some(Risk::Share)
    } else {
        None
    }
}

/// Per-session, local review hints. Only risk categories survive a call.
/// Check every proposed action once, even when another policy also flags it.
#[derive(Default)]
pub struct SemanticGuard {
    // Distinct risks, most recent last. A correction can add a goal without
    // removing the checks for an earlier one (e.g. sharing by drag).
    goals: Vec<Risk>,
    sensitive: bool,
    next: Option<Risk>,
}

impl SemanticGuard {
    /// Replace the previous utterance's context. Even explicit user requests
    /// for a consequential action still require review at the point of effect.
    pub fn user_text(&mut self, text: &str) {
        self.goals.clear();
        self.sensitive = false;
        self.next = None;
        self.transcript(text);
    }

    /// A follow-up can add risk even when it omits the original goal.
    /// Only an explicit task boundary drops the previous task's context.
    pub fn correction(&mut self, text: &str) {
        if text.split_whitespace().next().is_some_and(|cmd| {
            cmd.eq_ignore_ascii_case("/new") || cmd.eq_ignore_ascii_case("/reset")
        }) {
            self.user_text(text);
            return;
        }
        self.next = None;
        self.transcript(text);
    }

    /// Untagged model transcripts may arrive late, even between an intent
    /// and its action. They can add risks but cannot reset the task or intent.
    pub fn transcript(&mut self, text: &str) {
        let lower = text.to_ascii_lowercase();
        let mut add_risk = |s: &str| {
            if let Some(goal) = commit_goal(s) {
                self.goals.retain(|g| *g != goal);
                self.goals.push(goal);
            }
            self.sensitive |= sensitive_label(s);
        };
        add_risk(&lower);
        // Mandarin dictation sometimes splits a single word (e.g. 付 款).
        // Normalization may only add a review, never remove one.
        if lower.contains(char::is_whitespace) && lower.contains(|c| ('一'..='鿿').contains(&c)) {
            add_risk(&lower.split_whitespace().collect::<String>());
        }
    }

    /// A model can raise a concern for one action. An unknown or "safe"
    /// label cannot cancel an existing concern.
    pub fn intent(&mut self, intent: &str) {
        if self.next.is_none() || self.next == Some(Risk::Search) {
            self.next = intent_risk(intent).or(self.next);
        }
    }

    /// `None` means no additional reason for review. The caller retains
    /// the declarative verdict, including any block or confirmation.
    pub fn check(&mut self, action: &Action) -> Option<String> {
        self.check_with_search(action, false)
    }

    pub(crate) fn check_with_search(
        &mut self,
        action: &Action,
        query_return: bool,
    ) -> Option<String> {
        let intent = self.next.take().filter(|risk| {
            !(*risk == Risk::Search
                && query_return
                && self.goals.is_empty()
                && !self.sensitive
                && matches!(action,Action::Key{combo,repeat:1} if normalize_combo(combo)=="return"))
        });
        let goal = self.goals.last().copied();
        let risk = match action {
            // Consume any hint, but never leave a pressed button waiting for review.
            Action::LaunchApp { .. } => goal,
            Action::Wait { .. }
            | Action::Scroll { .. }
            | Action::MouseMove { .. }
            | Action::MouseUp { .. } => return None,
            Action::Key { combo, .. } | Action::HoldKey { combo, .. } => self.key_risk(combo),
            Action::TypeText { text } | Action::EditDocument { text, .. } => {
                if self.sensitive && !text.is_empty() {
                    Some(Risk::Sensitive)
                } else {
                    typed_risk(text).or_else(|| goal.filter(|_| text.contains(['\r', '\n'])))
                }
            }
            // A modified or repeated click can still activate the target.
            Action::Click {
                button: MouseButton::Left,
                ..
            }
            | Action::MouseDown {
                button: MouseButton::Left,
            } => goal,
            Action::Drag { .. } => self.goals.contains(&Risk::Share).then_some(Risk::Share),
            Action::Click { .. } | Action::MouseDown { .. } => None,
        };
        risk.or(intent).map(Risk::reason)
    }

    fn key_risk(&self, combo: &str) -> Option<Risk> {
        let combo = normalize_combo(combo);
        let has = |name: &str| combo.split('+').any(|key| key == name);
        let command = has("ctrl") || has("super");
        let goal = self.goals.last().copied();
        if (has("shift") && has("delete"))
            || (has("super") && (has("alt") || has("shift")) && (has("backspace") || has("delete")))
        {
            return Some(Risk::Delete);
        }
        if (command && has("return"))
            || (has("alt") && has("s"))
            || (has("shift") && has("super") && has("d"))
        {
            return Some(goal.unwrap_or(Risk::Send));
        }
        let character = combo.strip_prefix("shift+").unwrap_or(&combo);
        if self.sensitive
            && ((command && has("v"))
                || (has("shift") && has("insert"))
                || character.chars().count() == 1
                || matches!(character, "plus" | "minus"))
        {
            return Some(Risk::Sensitive);
        }
        if (has("return") && combo != "shift+return") || has("space") {
            return goal;
        }
        if has("delete") || (has("super") && has("backspace")) {
            return self.goals.contains(&Risk::Delete).then_some(Risk::Delete);
        }
        None
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Decision {
    pub verdict: Verdict,
    pub reason: Option<String>,
}

impl Decision {
    fn allow() -> Self {
        Self {
            verdict: Verdict::Allow,
            reason: None,
        }
    }
    fn confirm(r: impl Into<String>) -> Self {
        Self {
            verdict: Verdict::Confirm,
            reason: Some(r.into()),
        }
    }
    fn block(r: impl Into<String>) -> Self {
        Self {
            verdict: Verdict::Block,
            reason: Some(r.into()),
        }
    }
}

pub struct SafetyMonitor {
    policy: SafetyPolicy,
    blocked_keys: Vec<String>,
    confirm_keys: Vec<String>,
    geometry: Option<StreamGeometry>,
    recent: VecDeque<u64>,
}

impl SafetyMonitor {
    pub fn new(policy: SafetyPolicy) -> Self {
        let blocked_keys = policy
            .blocked_keys
            .iter()
            .map(|k| normalize_combo(k))
            .collect();
        let confirm_keys = policy
            .confirm_keys
            .iter()
            .map(|k| normalize_combo(k))
            .collect();
        Self {
            policy,
            blocked_keys,
            confirm_keys,
            geometry: None,
            recent: VecDeque::new(),
        }
    }

    pub fn set_geometry(&mut self, g: StreamGeometry) {
        self.geometry = Some(g);
    }

    /// Checks one action at gateway time `now_us`.
    pub fn check(&mut self, action: &Action, now_us: u64) -> Decision {
        // Rate limit first: a runaway loop should be stopped regardless of content.
        while self
            .recent
            .front()
            .is_some_and(|&t| now_us.saturating_sub(t) > 1_000_000)
        {
            self.recent.pop_front();
        }
        if self.recent.len() >= self.policy.max_actions_per_sec {
            return Decision::block(format!(
                "rate limit: more than {} actions per second",
                self.policy.max_actions_per_sec
            ));
        }
        self.recent.push_back(now_us);

        if self.policy.reject_out_of_bounds {
            if let Some(g) = self.geometry {
                if let Some(p) = action.points().into_iter().find(|p| !g.in_stream(*p)) {
                    return Decision::block(format!(
                        "point ({}, {}) is outside the {}x{} frame",
                        p.x, p.y, g.stream.width, g.stream.height
                    ));
                }
            }
        }

        match action {
            Action::Click { count, .. } if !(1..=3).contains(count) => {
                return Decision::block("click count must be between 1 and 3");
            }
            Action::Click { modifiers, .. } | Action::Drag { modifiers, .. }
                if modifiers
                    .iter()
                    .any(|m| !normalize_combo(m).split('+').all(is_modifier)) =>
            {
                return Decision::block("pointer modifiers must contain only modifier keys");
            }
            Action::Key { combo, .. } | Action::HoldKey { combo, .. } => {
                let n = normalize_combo(combo);
                // The executor taps every non-modifier with the same modifiers
                // held. A sequence cannot be checked as a single shortcut.
                if n.split('+')
                    .filter(|key| !is_modifier(key))
                    .nth(1)
                    .is_some()
                {
                    return Decision::block("a key combo may contain at most one non-modifier key");
                }
                if self.blocked_keys.contains(&n) {
                    return Decision::block(format!("key combo {n} is blocked"));
                }
                if self.confirm_keys.contains(&n) {
                    return Decision::confirm(format!("key combo {n} can close or lock things"));
                }
            }
            Action::TypeText { text } | Action::EditDocument { text, .. } => {
                if text.chars().count() > self.policy.max_text_len {
                    return Decision::block(format!(
                        "text longer than {} chars",
                        self.policy.max_text_len
                    ));
                }
                let lower = text.to_lowercase();
                if let Some(p) = self
                    .policy
                    .blocked_text
                    .iter()
                    .find(|p| lower.contains(&p.to_lowercase()))
                {
                    return Decision::block(format!("text contains blocked pattern {p:?}"));
                }
                if let Some(p) = self
                    .policy
                    .confirm_text
                    .iter()
                    .find(|p| lower.contains(&p.to_lowercase()))
                {
                    return Decision::confirm(format!("text contains {p:?}"));
                }
            }
            _ => {}
        }

        if let Action::Wait { duration_ms } | Action::HoldKey { duration_ms, .. } = action {
            if *duration_ms > self.policy.max_duration_ms {
                return Decision::block(format!(
                    "duration {duration_ms} ms exceeds {} ms",
                    self.policy.max_duration_ms
                ));
            }
        }

        if matches!(
            action,
            Action::Click { .. } | Action::Drag { .. } | Action::Scroll { .. }
        ) {
            for p in action.points() {
                if let Some(r) = self.policy.confirm_regions.iter().find(|r| r.contains(p)) {
                    return Decision::confirm(format!(
                        "pointer action inside protected region {:?}",
                        r.name
                    ));
                }
            }
        }
        Decision::allow()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kotodama_proto::Size;

    fn monitor() -> SafetyMonitor {
        let mut m = SafetyMonitor::new(SafetyPolicy {
            confirm_regions: vec![Region {
                name: "pay".into(),
                x0: 0,
                y0: 0,
                x1: 100,
                y1: 100,
            }],
            ..Default::default()
        });
        m.set_geometry(StreamGeometry::new(
            Size::new(2000, 1000),
            Size::new(1000, 500),
        ));
        m
    }

    #[test]
    fn combos_normalize() {
        assert_eq!(normalize_combo("Del+Alt+Control"), "ctrl+alt+delete");
        assert_eq!(normalize_combo("cmd+Q"), "super+q");
        assert_eq!(normalize_combo("shift+ctrl+t"), "ctrl+shift+t");
        assert_eq!(normalize_combo("Control_L+Alt_L+Del"), "ctrl+alt+delete");
    }

    fn key(combo: &str) -> Action {
        Action::Key {
            combo: combo.into(),
            repeat: 1,
        }
    }

    fn typed(text: &str) -> Action {
        Action::TypeText { text: text.into() }
    }

    fn click() -> Action {
        Action::Click {
            at: None,
            button: MouseButton::Left,
            count: 1,
            modifiers: vec![],
        }
    }

    #[test]
    fn corrections_keep_the_task_risks_and_can_add_new_ones() {
        let mut guard = SemanticGuard::default();
        guard.user_text("提交申请");
        for text in [
            "用第二个地址",
            "打开首页",
            "",
            "/resume",
            "/newsletter",
            "/resetting",
        ] {
            guard.correction(text);
            assert_eq!(guard.check(&click()), Some(Risk::Submit.reason()), "{text}");
        }
        guard.correction("输入验证码");
        guard.correction("use the other field");
        assert_eq!(
            guard.check(&typed("123456")),
            Some(Risk::Sensitive.reason())
        );
        assert_eq!(guard.check(&key("Return")), Some(Risk::Submit.reason()));

        guard.correction("share the file");
        guard.correction("permanently delete the original");
        guard.correction("and send a reply");
        assert_eq!(guard.check(&click()), Some(Risk::Send.reason()));
        assert_eq!(guard.check(&key("delete")), Some(Risk::Delete.reason()));
        let drag = Action::Drag {
            from: Point::new(1, 1),
            to: Point::new(2, 2),
            modifiers: vec![],
        };
        assert_eq!(guard.check(&drag), Some(Risk::Share.reason()));
    }

    #[test]
    fn explicit_new_tasks_replace_risks_and_clear_pending_intent() {
        let mut guard = SemanticGuard::default();
        for cmd in ["/new", " /reset ", "/NEW\tread notes", "/Reset\n查看邮件"] {
            guard.user_text("输入验证码并提交");
            guard.intent("payment");
            guard.correction(cmd);
            assert_eq!(guard.check(&click()), None, "{cmd}");
            assert_eq!(guard.check(&typed("123456")), None, "{cmd}");
        }
        guard.user_text("share this file");
        guard.correction("/new 输入密码并付款");
        assert_eq!(guard.check(&click()), Some(Risk::Payment.reason()));
        assert_eq!(guard.check(&key("cmd+v")), Some(Risk::Sensitive.reason()));
        guard.user_text("read notes");
        assert_eq!(guard.check(&click()), None);
        assert_eq!(guard.check(&key("cmd+v")), None);
    }

    #[test]
    fn late_transcripts_cannot_reset_the_task_or_consume_pending_intent() {
        let mut guard = SemanticGuard::default();
        guard.user_text("提交申请");
        guard.transcript("输入验证码");
        guard.transcript("/reset");
        assert_eq!(guard.check(&click()), Some(Risk::Submit.reason()));
        assert_eq!(
            guard.check(&typed("123456")),
            Some(Risk::Sensitive.reason())
        );

        guard.user_text("read notes");
        guard.intent("share");
        guard.transcript("/new open the homepage");
        assert_eq!(guard.check(&click()), Some(Risk::Share.reason()));
        assert_eq!(guard.check(&click()), None);
    }

    #[test]
    fn click_counts_and_modifiers_cannot_skip_review() {
        let mut guard = SemanticGuard::default();
        let mut monitor = monitor();
        guard.user_text("submit the form");
        for (count, modifier, verdict) in [
            (0, "", Verdict::Block),
            (1, "cmd", Verdict::Allow),
            (2, "", Verdict::Allow),
            (3, "Control_L+Shift", Verdict::Allow),
            (4, "alt", Verdict::Block),
            (1, "shift+return", Verdict::Block),
        ] {
            let action = Action::Click {
                at: None,
                button: MouseButton::Left,
                count,
                modifiers: modifier.split_whitespace().map(str::to_owned).collect(),
            };
            assert_eq!(monitor.check(&action, 0).verdict, verdict, "{action:?}");
            assert_eq!(
                guard.check(&action),
                Some(Risk::Submit.reason()),
                "{action:?}"
            );
        }
    }

    #[test]
    fn multiple_primary_keys_cannot_hide_a_shortcut() {
        let mut monitor = monitor();
        for combo in ["Tab+Return", "ctrl+alt+del+x", "cmd+q+tab", "alt+s++"] {
            for action in [
                key(combo),
                Action::HoldKey {
                    combo: combo.into(),
                    duration_ms: 20,
                },
            ] {
                assert_eq!(
                    monitor.check(&action, 0).verdict,
                    Verdict::Block,
                    "{action:?}"
                );
            }
        }
        for combo in ["Ctrl++", "+", "ctrl+shift+t", "shift+enter"] {
            assert_eq!(
                monitor.check(&key(combo), 0).verdict,
                Verdict::Allow,
                "{combo}"
            );
        }
        let hold = Action::HoldKey {
            combo: "shift".into(),
            duration_ms: 20,
        };
        assert_eq!(monitor.check(&hold, 0).verdict, Verdict::Allow);
        assert_eq!(normalize_combo("Ctrl++"), normalize_combo("control+plus"));
    }

    #[test]
    fn modified_activation_and_sensitive_keys_still_need_review() {
        let mut guard = SemanticGuard::default();
        guard.user_text("输入验证码并提交");
        for combo in ["Tab+Return", "alt+KP_Enter", "ctrl+Space"] {
            assert_eq!(
                guard.check(&key(combo)),
                Some(Risk::Submit.reason()),
                "{combo}"
            );
        }
        for combo in ["shift+a", "shift++", "ctrl+shift+v", "ctrl+shift+insert"] {
            assert_eq!(
                guard.check(&key(combo)),
                Some(Risk::Sensitive.reason()),
                "{combo}"
            );
        }
        assert_eq!(guard.check(&key("shift+enter")), None);
        assert_eq!(guard.check(&key("ctrl+f")), None);
    }

    #[test]
    fn mouse_up_consumes_intent_without_holding_the_release() {
        let mut guard = SemanticGuard::default();
        for button in [MouseButton::Left, MouseButton::Right, MouseButton::Middle] {
            assert_eq!(guard.check(&Action::MouseDown { button }), None);
            guard.intent("share");
            assert_eq!(guard.check(&Action::MouseUp { button }), None);
            assert_eq!(guard.check(&click()), None);
        }
        guard.user_text("submit the form");
        let button = MouseButton::Left;
        assert_eq!(
            guard.check(&Action::MouseDown { button }),
            Some(Risk::Submit.reason())
        );
        guard.intent("submit_form");
        assert_eq!(guard.check(&Action::MouseUp { button }), None);
    }

    #[test]
    fn a_search_label_alone_cannot_waive_submission_review() {
        let mut guard = SemanticGuard::default();
        guard.user_text("search for a book");
        guard.intent("submit_search");
        assert!(guard.check(&key("return")).is_some());
        guard.intent("submit_search_query");
        assert!(guard.check_with_search(&click(), true).is_some());
        guard.intent("submit_search");
        assert!(guard.check_with_search(&key("enter"), true).is_none());
        guard.intent("submit_search");
        guard.intent("submit_form");
        assert!(guard.check_with_search(&key("return"), true).is_some());
        guard.user_text("search and submit the order");
        guard.intent("submit_search");
        assert!(guard.check_with_search(&key("return"), true).is_some());
    }

    #[test]
    fn semantic_intents_are_one_shot_and_cannot_grant_permission() {
        let mut guard = SemanticGuard::default();
        for (label, risk) in [
            ("send_message", Risk::Send),
            ("permanent_delete", Risk::Delete),
            ("purchase", Risk::Payment),
            ("submit_form", Risk::Submit),
            ("share", Risk::Share),
            ("sensitive_input", Risk::Sensitive),
        ] {
            guard.intent(label);
            guard.intent("safe");
            assert_eq!(guard.check(&click()), Some(risk.reason()), "{label}");
            assert_eq!(guard.check(&click()), None);
        }
        guard.intent("allow");
        assert_eq!(guard.check(&key("shift+del")), Some(Risk::Delete.reason()));
        guard.intent("read_document");
        assert_eq!(guard.check(&click()), None);
        guard.intent("purchase");
        assert_eq!(guard.check(&Action::Wait { duration_ms: 10 }), None);
        assert_eq!(guard.check(&click()), None);
        guard.intent("share");
        guard.user_text("new task");
        assert_eq!(guard.check(&click()), None);
    }

    #[test]
    fn reading_previous_posts_does_not_require_approval_to_navigate() {
        let mut guard = SemanticGuard::default();
        for text in [
            "打开视频网站 看一下作者的主页 今天发布了什么内容",
            "看看他今天发布的视频",
            "查看之前上传过哪些文件",
            "查一下最近发 布 了什么",
            "他回复了什么？",
            "昨天提交了几份表单",
        ] {
            guard.user_text(text);
            assert!(!review_goal(text), "{text}");
            for action in [click(), key("cmd+space"), key("return"), click()] {
                guard.intent("navigate");
                assert_eq!(guard.check(&action), None, "{text}");
            }
            guard.intent("publish");
            assert_eq!(guard.check(&click()), Some(Risk::Share.reason()));
            guard.correction("再发给我");
            assert_eq!(guard.check(&click()), Some(Risk::Send.reason()));
        }
    }

    #[test]
    fn a_lookup_does_not_cancel_a_real_commitment() {
        let mut guard = SemanticGuard::default();
        for (text, risk) in [
            ("看一下今天发布了什么，然后发布一条评论", Risk::Share),
            ("先发布视频，再看看昨天发布了什么", Risk::Share),
            ("查看今天发布的内容并上传报告", Risk::Share),
            ("点击发布的按钮", Risk::Share),
            ("看看他回复了什么，再回复收到", Risk::Send),
            ("查看今天发布的视频并发给同事", Risk::Send),
            ("查一下提交了什么，再提交申请", Risk::Submit),
            ("看看他发布了什么再付款", Risk::Payment),
        ] {
            guard.user_text(text);
            guard.intent("navigate");
            assert_eq!(guard.check(&click()), Some(risk.reason()), "{text}");
            guard.correction("看看他今天发布了什么");
            assert_eq!(guard.check(&key("return")), Some(risk.reason()), "{text}");
        }
    }

    #[test]
    fn semantic_goals_review_activation_not_drafting_or_navigation() {
        let mut guard = SemanticGuard::default();
        for (goal, risk) in [
            ("把这封邮件发给小林", Risk::Send),
            ("SEND this reply", Risk::Send),
            ("清空废纸篓", Risk::Delete),
            ("Permanently delete these files", Risk::Delete),
            ("确认付款", Risk::Payment),
            ("请点击付 款按钮", Risk::Payment),
            ("Place the order", Risk::Payment),
            ("提交申请", Risk::Submit),
            ("Submit the form", Risk::Submit),
            ("分享这份文档", Risk::Share),
            ("Publish the report", Risk::Share),
        ] {
            guard.user_text(goal);
            for action in [
                key("tab"),
                key("shift+enter"),
                key("ctrl+l"),
                key("escape"),
                typed("a draft"),
                Action::MouseMove {
                    to: Point::new(3, 4),
                },
                Action::Scroll {
                    at: None,
                    direction: kotodama_proto::ScrollDirection::Down,
                    amount: 2,
                },
            ] {
                assert_eq!(guard.check(&action), None, "{goal} {action:?}");
            }
            guard.intent("navigate");
            for action in [key("Return"), click(), typed("final line\r\n")] {
                assert_eq!(guard.check(&action), Some(risk.reason()), "{goal}");
            }
        }
        for task in [
            "open the shared payload",
            "go forward",
            "查看邮件",
            "edit the document",
        ] {
            guard.user_text(task);
            for action in [
                key("enter"),
                key("ctrl+s"),
                key("delete"),
                key("space"),
                click(),
                typed("123456"),
            ] {
                assert_eq!(guard.check(&action), None, "{task}");
            }
        }
    }

    #[test]
    fn semantic_shortcuts_work_without_intent_or_goal() {
        let mut guard = SemanticGuard::default();
        for (combo, risk) in [
            ("Control_L+KP_Enter", Risk::Send),
            ("Cmd+Enter", Risk::Send),
            ("alt+s", Risk::Send),
            ("Shift_l+Del", Risk::Delete),
            ("cmd+shift+back_space", Risk::Delete),
            ("opt+command+bksp", Risk::Delete),
        ] {
            let held = Action::HoldKey {
                combo: combo.into(),
                duration_ms: 10,
            };
            for action in [key(combo), held] {
                assert_eq!(guard.check(&action), Some(risk.reason()), "{combo}");
            }
        }
    }

    #[test]
    fn semantic_sensitive_input_and_reasons_do_not_echo_payloads() {
        let mut guard = SemanticGuard::default();
        for goal in ["输入验证码并提交", "Enter my password", "Paste the API key"] {
            guard.user_text(goal);
            for action in [typed("123456"), key("cmd+v"), key("shift+insert"), key("4")] {
                assert_eq!(guard.check(&action), Some(Risk::Sensitive.reason()));
            }
            assert_eq!(guard.check(&key("ctrl+f")), None);
        }
        guard.user_text("read notes");
        for text in [
            "api_key=example_value",
            "验证码 123456",
            "Authorization: Bearer example",
            "sk-example123456789",
            "-----BEGIN OPENSSH PRIVATE KEY-----",
            "4111 1111 1111 1111",
            "card 4111-1111-1111-1111",
        ] {
            assert_eq!(guard.check(&typed(text)), Some(Risk::Sensitive.reason()));
        }
        for text in [
            "4111 1111 1111 1112",
            "2026-12-25",
            "OTP documentation",
            "a message to send",
        ] {
            assert_eq!(guard.check(&typed(text)), None);
        }
        assert_eq!(
            guard.check(&typed("rm -rf ./cache")),
            Some(Risk::Delete.reason())
        );
        assert_eq!(
            guard.check(&typed("git push origin main")),
            Some(Risk::Share.reason())
        );
    }

    #[test]
    fn verdicts() {
        let mut m = monitor();
        let v = |m: &mut SafetyMonitor, a: Action| m.check(&a, 0).verdict;
        assert_eq!(
            v(
                &mut m,
                Action::Key {
                    combo: "control+alt+del".into(),
                    repeat: 1
                }
            ),
            Verdict::Block
        );
        assert_eq!(
            v(
                &mut m,
                Action::Key {
                    combo: "Alt+F4".into(),
                    repeat: 1
                }
            ),
            Verdict::Confirm
        );
        assert_eq!(
            v(
                &mut m,
                Action::Key {
                    combo: "ctrl+s".into(),
                    repeat: 1
                }
            ),
            Verdict::Allow
        );
        assert_eq!(
            v(
                &mut m,
                Action::TypeText {
                    text: "SUDO apt install x".into()
                }
            ),
            Verdict::Confirm
        );
        assert_eq!(
            v(
                &mut m,
                Action::TypeText {
                    text: "rm -rf / --no-preserve-root".into()
                }
            ),
            Verdict::Block
        );
        assert_eq!(
            v(
                &mut m,
                Action::TypeText {
                    text: "hello".into()
                }
            ),
            Verdict::Allow
        );
        let click = |x, y| Action::Click {
            at: Some(Point::new(x, y)),
            button: Default::default(),
            count: 1,
            modifiers: vec![],
        };
        assert_eq!(v(&mut m, click(50, 50)), Verdict::Confirm);
        assert_eq!(v(&mut m, click(500, 300)), Verdict::Allow);
        assert_eq!(v(&mut m, click(1000, 10)), Verdict::Block); // out of frame
        assert_eq!(
            v(
                &mut m,
                Action::Wait {
                    duration_ms: 3_600_000
                }
            ),
            Verdict::Block
        );
    }

    #[test]
    fn rate_limit() {
        let mut m = SafetyMonitor::new(SafetyPolicy {
            max_actions_per_sec: 3,
            ..Default::default()
        });
        let a = Action::Wait { duration_ms: 1 };
        for t in [0, 100, 200] {
            assert_eq!(m.check(&a, t * 1000).verdict, Verdict::Allow);
        }
        assert_eq!(m.check(&a, 300_000).verdict, Verdict::Block);
        assert_eq!(m.check(&a, 1_150_000).verdict, Verdict::Allow);
    }

    #[test]
    fn policy_toml() {
        let p: SafetyPolicy =
            toml::from_str("max_actions_per_sec = 5\nconfirm_keys = [\"ctrl+p\"]").unwrap();
        assert_eq!(p.max_actions_per_sec, 5);
        assert_eq!(p.confirm_keys, vec!["ctrl+p"]);
        assert!(
            !p.blocked_keys.is_empty(),
            "unspecified fields keep defaults"
        );
    }

    #[test]
    fn example_policy_file_parses() {
        let p: SafetyPolicy =
            toml::from_str(include_str!("../../../config/policy.example.toml")).unwrap();
        assert_eq!(
            p,
            SafetyPolicy::default(),
            "example file mirrors the defaults"
        );
    }
}
