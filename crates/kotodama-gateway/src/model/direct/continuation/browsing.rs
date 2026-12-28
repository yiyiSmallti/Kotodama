//! Independent browsing policy. A click label can disqualify a proposal, but
//! neither a label nor changing coordinates can establish forward progress.

use std::{
    collections::{HashSet, VecDeque},
    sync::Arc,
};

use kotodama_proto::{Action, MouseButton, Point, ScrollDirection, VideoFrame};
use tokio::time::Instant;

use super::{
    context,
    evidence::{Change, Layout, Observation, Page},
    page_navigation, FRAME_TIMEOUT, MAX_STEPS,
};

// The exact content and layout hashes span the whole task. Bound the
// cost of perceptual comparisons and keep just one fine-grained sample.
#[derive(Default)]
pub(super) struct Trail {
    pending: Option<Pending>,
    last: Option<Page>,
    seen: HashSet<u64>,
    layouts: HashSet<u64>,
    checkpoints: VecDeque<Layout>,
    since_page: u32,
    new_pages: u32,
    substantial: u32,
    weak: u32,
    weak_window: bool,
    last_capture: Option<u64>,
}

struct Pending {
    seq: u32,
    captured: u64,
    latest_capture: u64,
    fresh: Instant,
    observation: Observation,
}

impl Trail {
    pub(super) fn observe(&mut self, image: &Arc<VideoFrame>, arrived: Instant) {
        // Re-observing a rejected proposal replaces the sample, never a step.
        self.pending = Some(Pending {
            seq: image.seq,
            captured: image.ts_us,
            latest_capture: image.ts_us,
            fresh: arrived,
            observation: Observation::start(image),
        });
    }

    // A slow inference may span many identical captures. Only a continuous
    // sequence of matching images can keep that observation live. A late
    // burst after a capture gap cannot revive an expired source.
    pub(super) fn refresh(&mut self, image: &VideoFrame, now: Instant) {
        if let Some(pending) = &mut self.pending {
            if image.seq == pending.seq.wrapping_add(1)
                && image.ts_us > pending.latest_capture
                && now.saturating_duration_since(pending.fresh) < FRAME_TIMEOUT
            {
                pending.seq = image.seq;
                pending.latest_capture = image.ts_us;
                pending.fresh = now;
            }
        }
    }

    // Only a subsequent inference from a post-receipt image can close
    // a transition. Classification of the proposed action comes later.
    pub(super) fn advance(
        &mut self,
        steps: u32,
        target: Option<Point>,
        may_change_page: bool,
        latest_seq: u32,
        renew: bool,
        rigorous: bool,
    ) -> Option<Change> {
        let pending = self.pending.take()?;
        let page = pending.observation.finish()?;
        if self.seen.len() != steps as usize
            || rigorous
                && (self.weak_window
                    || pending.seq != latest_seq
                    || self.last_capture.is_some_and(|old| pending.captured <= old))
            || pending.fresh.elapsed() >= FRAME_TIMEOUT
            || !self.seen.insert(page.content)
        {
            return None;
        }
        self.last_capture = Some(pending.latest_capture);
        let mut change = self
            .last
            .as_ref()
            .map_or_else(Change::default, |old| page.change(old, target));
        // Keep the original rate and maximum gap even in a mixed task.
        // Changing a field or an action label cannot stand in for a page.
        if may_change_page
            && self.layouts.insert(page.layout.id())
            && self
                .checkpoints
                .iter()
                .all(|old| page.layout.different_from(old))
        {
            if self.checkpoints.len() == 4 * MAX_STEPS as usize {
                self.checkpoints.pop_front();
            }
            self.checkpoints.push_back(page.layout.clone());
            self.since_page = 0;
            if steps > 0 {
                self.new_pages += 1;
                change.new_page = true;
            }
        } else {
            self.since_page += 1;
            if self.since_page >= 8 {
                return None;
            }
        }
        if steps > 0 {
            if change.substantial {
                self.substantial += 1;
                self.weak = 0;
            } else {
                self.weak += 1;
            }
            // A run of tiny changes, even on previously unseen JPEGs, must
            // not spend the remainder of an adaptive extension.
            if rigorous && self.weak >= 2 {
                return None;
            }
        }
        if renew {
            self.weak_window |= self.substantial < MAX_STEPS * 3 / 4 || self.weak != 0;
            if self.new_pages < MAX_STEPS / 8 || rigorous && self.weak_window {
                return None;
            }
            self.new_pages = 0;
            self.substantial = 0;
        }
        self.last = Some(page);
        Some(change)
    }
}

// A point in a user instruction belongs to a particular screen. Never
// extrapolate a coordinate pair to a multi-page browsing allowance.
pub(super) fn fixed_coordinates(goal: &str) -> bool {
    if !goal.chars().any(char::is_numeric) {
        return false;
    }
    let s = goal.to_ascii_lowercase().replace(char::is_whitespace, "");
    s.contains("坐标")
        || s.contains("coordinate")
        || (s.contains("x=") && s.contains("y="))
        || (s.contains("x:") && s.contains("y:"))
        || s.match_indices([',', '，', '、']).any(|(i, separator)| {
            let right = &s[i + separator.len()..];
            s[..i].ends_with(char::is_numeric)
                && right
                    .strip_prefix('y')
                    .unwrap_or(right)
                    .starts_with(char::is_numeric)
        })
}

// No positive goal vocabulary. Apply the gateway's checks and veto other
// mutating instructions that may not themselves require a gateway review.
pub(super) fn consequential(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    context::private(text)
        || crate::safety::review_goal(&lower)
        || lower
            .split(|c: char| !c.is_ascii_alphanumeric())
            .any(|word| {
                matches!(
                    word,
                    "accept"
                        | "agree"
                        | "subscribe"
                        | "unsubscribe"
                        | "invite"
                        | "post"
                        | "delete"
                        | "remove"
                        | "erase"
                        | "trash"
                        | "overwrite"
                        | "discard"
                        | "install"
                        | "uninstall"
                        | "download"
                        | "execute"
                        | "enable"
                        | "disable"
                        | "login"
                        | "logout"
                        | "payment"
                        | "transfer"
                        | "sync"
                        | "export"
                        | "save"
                        | "apply"
                        | "commit"
                        | "reset"
                        | "cancel"
                        | "sign"
                )
            })
        || [
            "删除",
            "清空",
            "移除",
            "抹掉",
            "覆盖",
            "丢弃",
            "废纸篓",
            "权限",
            "协议",
            "条款",
            "接受",
            "订阅",
            "邀请",
            "登录",
            "登陆",
            "注销",
            "安装",
            "卸载",
            "下载",
            "保存",
            "导出",
            "同步",
            "执行命令",
            "重置",
            "开通",
            "启用",
            "禁用",
            "取消",
        ]
        .iter()
        .any(|word| lower.contains(word))
}

// Match both halves in full. Opening a picture, an article or the details
// pane is a viewing action. An arbitrary open_* label is not.
fn content_view(intent: &str) -> bool {
    let Some((verb, target)) = intent.rsplit_once('_') else {
        return false;
    };
    // Each production consumes the entire intent, including the object.
    // There is no wildcard after "next" and no user-goal word matching.
    let content = |target: &str| {
        matches!(
            target,
            "page"
                | "station"
                | "chapter"
                | "section"
                | "article"
                | "item"
                | "entry"
                | "story"
                | "stop"
                | "view"
                | "slide"
                | "screen"
                | "panel"
                | "card"
                | "image"
                | "photo"
                | "picture"
                | "illustration"
                | "gallery"
        )
    };
    // A view can itself contain a picture or a detail pane. Keep both
    // nouns literal and bounded. Do not discard arbitrary prefixes, suffixes,
    // free-form labels or action words to make an unknown intent eligible.
    let visual = matches!(
        target,
        "photo"
            | "illustration"
            | "picture"
            | "image"
            | "thumbnail"
            | "preview"
            | "details"
            | "detail"
            | "gallery"
    );
    if let Some((view, container)) = verb.split_once('_') {
        if matches!(view, "open" | "view" | "show" | "preview" | "inspect")
            && visual
            && (content(container)
                || matches!(
                    container,
                    "matching" | "current" | "selected" | "corresponding"
                ))
        {
            return true;
        }
    }
    match verb {
        "next" | "go_next" | "go_to_next" | "goto_next" | "navigate_next" | "navigate_to_next"
        | "advance_to_next" | "move_to_next" | "open_next" | "view_next" | "click_next" => {
            content(target)
        }
        "open" | "view" | "show" | "preview" | "inspect" => {
            content(target)
                || matches!(
                    target,
                    "detail"
                        | "details"
                        | "description"
                        | "preview"
                        | "thumbnail"
                        | "summary"
                        | "overview"
                        | "results"
                        | "review"
                        | "receipt"
                )
        }
        _ => false,
    }
}

// Some providers send the short, imperative caption of a navigation step
// as the final answer. Restrict recognition to a literal view caption. Never
// extract a target or build input from it. Explanations, status reports,
// questions, and requests for help must still reach the person unchanged.
pub(super) fn bare_view_caption(text: &str) -> bool {
    let value = text
        .trim()
        .trim_end_matches(['。', '.'])
        .to_ascii_lowercase();
    if value.chars().count() > 48 || value.contains(char::is_control) {
        return false;
    }
    if matches!(
        value.as_str(),
        "下一页" | "上一页" | "next page" | "previous page"
    ) {
        return true;
    }
    let Some(tail) = [
        "打开",
        "查看",
        "进入",
        "前往",
        "翻到",
        "切换到",
        "点击",
        "open ",
        "view ",
        "go to ",
        "click ",
        "switch to ",
    ]
    .iter()
    .find_map(|verb| value.strip_prefix(verb)) else {
        return false;
    };
    let tail = tail.trim();
    let Some((kind, name)) = [
        ('「', '」'),
        ('“', '”'),
        ('《', '》'),
        ('"', '"'),
        ('‘', '’'),
    ]
    .into_iter()
    .find_map(|(open, close)| tail.strip_suffix(close)?.split_once(open)) else {
        return false;
    };
    matches!(
        kind.trim(),
        "" | "配图"
            | "图片"
            | "插图"
            | "照片"
            | "缩略图"
            | "详情"
            | "页面"
            | "章节"
            | "标签页"
            | "按钮"
            | "下一页"
            | "下一站"
            | "image"
            | "photo"
            | "picture"
            | "illustration"
            | "page"
            | "tab"
            | "button"
            | "chapter"
    ) && name.chars().any(char::is_alphabetic)
        && name.chars().all(|c| c.is_alphanumeric() || c == ' ')
}

// Descriptive variants can trigger one discard-and-reobserve pass, never
// pass ordinary_input. Avoid interpreting compound operations or numbers as
// names. The model has to choose a new action from a fresh frame.
pub(super) fn descriptive_view(intent: &str) -> bool {
    // A recognised navigation verb and content noun may be followed by
    // the destination title. Discard the WHOLE action in this case. The
    // extracted stem is never returned to the caller or used for dispatch.
    if intent.len() > 96 {
        return false;
    }
    let navigation = intent.match_indices('_').find_map(|(i, _)| {
        let stem = &intent[..i];
        (stem.split('_').any(|w| w == "next") && content_view(stem)).then_some(&intent[i + 1..])
    });
    let Some((verb, tail)) = intent.split_once('_') else {
        return false;
    };
    if navigation.is_none() && !matches!(verb, "open" | "show" | "view" | "preview" | "inspect") {
        return false;
    }
    let mut count = 0;
    let mut visual = false;
    for word in navigation.unwrap_or(tail).split('_') {
        if word.is_empty()
            || !word.bytes().all(|b| b.is_ascii_lowercase())
            || matches!(
                word,
                "and"
                    | "then"
                    | "or"
                    | "to"
                    | "with"
                    | "run"
                    | "allow"
                    | "file"
                    | "program"
                    | "user"
                    | "account"
                    | "permission"
                    | "permissions"
                    | "confirm"
                    | "grant"
                    | "settings"
                    | "submit"
                    | "send"
                    | "share"
                    | "buy"
                    | "pay"
                    | "authorize"
                    | "upload"
                    | "unknown"
                    | "now"
            )
        {
            return false;
        }
        visual |= matches!(
            word,
            "photo" | "image" | "picture" | "illustration" | "thumbnail" | "preview" | "gallery"
        );
        count += 1;
    }
    if navigation.is_some() {
        (1..=4).contains(&count)
    } else {
        visual && (2..=5).contains(&count)
    }
}

pub(super) fn ordinary_input(action: &Action, intent: &str) -> bool {
    match action {
        Action::Click {
            at: Some(_),
            button: MouseButton::Left,
            count: 1,
            modifiers,
        } if modifiers.is_empty() => {
            page_navigation(intent)
                || content_view(intent)
                || matches!(
                    intent,
                    "click"
                        | "next"
                        | "click_next"
                        | "go_next"
                        | "go_to_next"
                        | "navigate_to_next"
                        | "next_step"
                        | "previous_page"
                        | "go_back"
                        | "back"
                        | "open"
                        | "open_link"
                        | "open_tab"
                        | "switch_tab"
                        | "select_tab"
                        | "open_menu"
                        | "expand"
                        | "expand_section"
                        | "show_more"
                        | "load_more"
                        | "select"
                        | "select_item"
                        | "select_option"
                        | "select_row"
                        | "select_filter"
                        | "review_summary"
                )
        }
        Action::Scroll {
            direction,
            amount: 1..=30,
            ..
        } => {
            matches!(intent, "scroll" | "scroll_page" | "navigate")
                || matches!(
                    (direction, intent),
                    (ScrollDirection::Up, "scroll_up")
                        | (ScrollDirection::Down, "scroll_down")
                        | (ScrollDirection::Left, "scroll_left")
                        | (ScrollDirection::Right, "scroll_right")
                )
        }
        _ => false,
    }
}
