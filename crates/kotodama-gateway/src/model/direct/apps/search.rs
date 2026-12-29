//! Evidence for one address-bar search. No input text is stored or replayed.
//! An intent label alone cannot distinguish a search from a form submission.
use super::{request, take};
use crate::safety::{normalize_combo, review_goal, review_intent};
use kotodama_proto::Action;

pub(crate) const ID: &str = "direct-check-query-";

#[derive(Clone, Copy, Default, PartialEq, Debug)]
pub(in super::super) enum Search {
    #[default]
    Off,
    Browser,
    Focus,
    Typed,
}

// Only an explicitly named browser and a literal search in the next
// clause qualify. A website or in-page form has its own navigation.
fn query(text: &str) -> Option<&str> {
    if review_goal(&text.to_ascii_lowercase()) || super::context::private(text) {
        return None;
    }
    let rest = take(request(text), &["打开", "打開", "启动", "open", "launch"])?;
    let rest = take(rest, &["the"]).unwrap_or(rest);
    let tail = take(
        rest,
        &[
            "默认浏览器",
            "浏览器",
            "瀏覽器",
            "預設瀏覽器",
            "default browser",
            "browser",
        ],
    )?;
    let tail = tail.trim_start_matches(['，', ',', ' ']);
    let tail = take(
        tail,
        &["然后", "然後", "接着", "并", "and then", "and", "then"],
    )
    .unwrap_or(tail);
    let value = take(
        tail,
        &[
            "搜索",
            "搜尋",
            "查找",
            "检索",
            "search for",
            "search",
            "look up",
        ],
    )?;
    let value = value.split(['，', ',', '。', '！', '!']).next()?.trim();
    let value = [('“', '”'), ('「', '」'), ('"', '"')]
        .into_iter()
        .find_map(|(a, b)| value.strip_prefix(a)?.strip_suffix(b))
        .unwrap_or(value);
    ((2..=64).contains(&value.chars().count())
        && value.trim() == value
        && value.chars().all(|c| c.is_alphabetic() || c == ' '))
    .then_some(value)
}

impl Search {
    pub(in super::super) fn begin(goal: &str) -> Self {
        if query(goal).is_some() {
            Self::Browser
        } else {
            Self::Off
        }
    }
    // No general retry after typing. Only the literal supplied in this
    // request is eligible. Only the next expected action may follow a
    // rejected proposal, never a repeat of the last accepted input.
    pub(in super::super) fn retry(self, goal: &str, action: Option<&Action>) -> bool {
        let Some(value) = query(goal) else {
            return false;
        };
        match (self, action) {
            (Self::Focus | Self::Typed, None) => true,
            (Self::Focus, Some(Action::TypeText { text })) => text == value,
            (Self::Typed, Some(Action::Key { combo, repeat: 1 })) => {
                normalize_combo(combo) == "return"
            }
            _ => false,
        }
    }

    // Consume exactly one chain of ordinary, unmodified actions. The
    // caller cancels this state on review, invalid receipt or interruption.
    pub(in super::super) fn advance(&mut self, goal: &str, action: &Action, intent: &str) -> bool {
        let previous = std::mem::take(self);
        if previous == Self::Typed {
            return matches!(action,Action::Key{combo,repeat:1} if normalize_combo(combo)=="return");
        }
        if review_intent(intent) {
            return false;
        }
        *self = match (previous, action) {
            (Self::Browser, Action::Key { combo, repeat: 1 })
                if normalize_combo(combo) == "super+l" =>
            {
                Self::Focus
            }
            (Self::Focus, Action::TypeText { text }) if query(goal) == Some(text.as_str()) => {
                Self::Typed
            }
            _ => Self::Off,
        };
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn key(combo: &str) -> Action {
        Action::Key {
            combo: combo.into(),
            repeat: 1,
        }
    }
    #[test]
    fn literal_query_is_bound_to_one_focused_search() {
        for (goal, value) in [
            ("打开浏览器，搜索月相，查看结果", "月相"),
            ("Open the browser and search for polar bears", "polar bears"),
        ] {
            let mut search = Search::begin(goal);
            let input = Action::TypeText { text: value.into() };
            assert_eq!(search, Search::Browser);
            assert!(!search.advance(goal, &key("cmd+l"), "focus"));
            assert!(search.retry(goal, Some(&input)));
            assert!(!search.advance(goal, &input, "type_text"));
            assert!(!search.retry(goal, Some(&input)));
            assert!(search.retry(goal, Some(&key("return"))));
            assert!(!search.retry(goal, Some(&key("cmd+return"))));
            assert!(search.advance(goal, &key("enter"), "submit_search"));
            assert!(!search.advance(goal, &key("enter"), "submit_search"));
            for (typed, enter) in [(value, "cmd+return"), ("different", "return")] {
                let mut state = Search::begin(goal);
                state.advance(goal, &key("cmd+l"), "navigate");
                state.advance(goal, &Action::TypeText { text: typed.into() }, "type_text");
                assert!(!state.advance(goal, &key(enter), "submit_search"));
            }
        }
        for goal in [
            "打开浏览器，搜索验证码",
            "打开浏览器，搜索天气，然后提交表单",
            "打开浏览器，搜索 a.b",
            "打开浏览器，点击搜索",
            "打开博物馆网站，搜索艺术",
        ] {
            assert_eq!(Search::begin(goal), Search::Off, "{goal}");
        }
    }
}
