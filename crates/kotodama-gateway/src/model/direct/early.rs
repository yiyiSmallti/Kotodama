//! Grammar for one reversible scroll. Each caption replaces the previous one.
//! The session owns opt-in, confidence, frame checks and the performed direction.
//! Never use a matching substring or a previous caption to complete a new one.

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Direction {
    Up,
    Down,
}

#[derive(Debug, Eq, PartialEq)]
pub(super) enum Follow {
    Done,
    Read(String),
    Cancel,
}

/// Match the whole available caption, even on an interim update.
pub(super) fn prefix(text: &str) -> Option<Direction> {
    parse(text).map(|(direction, _)| direction)
}

// On-device Mandarin dictation can render 一屏 as 一瓶 or 一平.
// Keep only the direction and unit of a complete, addressed first clause.
// A homophone cannot authorize any input on its own. A subsequent caption
// must independently repeat the same clause and start a page question.
// Both the direct session and its socket writer verify the sequence.
#[derive(Default)]
pub(crate) struct SpokenScroll {
    previous: Option<(Direction, char)>,
}

impl SpokenScroll {
    pub(super) fn update(&mut self, text: &str) -> Option<Direction> {
        let previous = self.previous.take();
        if let Some(dir) = prefix(text) {
            return Some(dir);
        }
        let (head, rest) = spoken_clause(text)?;
        if matches!(rest, "" | "，" | ",") {
            self.previous = Some(head);
            return None;
        }
        if previous != Some(head) {
            return None;
        }
        spoken_question(rest, true)?;
        self.previous = Some(head);
        Some(head.0)
    }
}

fn spoken_clause(text: &str) -> Option<((Direction, char), &str)> {
    let text = checked_caption(text)?;
    let text = take(text, &["请", "請"])?;
    let (dir, rest) = if let Some(rest) = take(text, &["向下", "往下"]) {
        (Direction::Down, rest)
    } else {
        (Direction::Up, take(text, &["向上", "往上"])?)
    };
    let rest = take(rest, &["滚动一", "滾動一"])?;
    let unit = rest.chars().next()?;
    let rest = take(rest, &["屏", "页", "頁", "瓶", "平"])?;
    Some(((dir, unit), rest))
}

fn spoken_read(text: &str) -> Option<(Direction, &str)> {
    let ((dir, _), rest) = spoken_clause(text)?;
    Some((dir, spoken_question(rest, false)?))
}

fn spoken_question(rest: &str, interim: bool) -> Option<&str> {
    let rest = rest.strip_prefix(['，', ','])?.trim_start();
    let tail = take(rest, &["然后", "然後", "接着", "接著"])?;
    if tail.is_empty() {
        return None;
    }
    let read = tail
        .strip_suffix(['。', '.', '！', '!'])
        .unwrap_or(tail)
        .trim_end();
    if read_only(read) {
        return Some(read);
    }
    if !interim || tail != read {
        return None;
    }
    let caption: String = read.split_whitespace().collect();
    // Match the entire replacement, including any newly spoken qualifier.
    let grows = ["告诉我", "告訴我", "读出", "讀出"].iter().any(|verb| {
        verb.starts_with(&caption)
            || caption.strip_prefix(verb).is_some_and(|field| {
                ["屏幕上的页码", "当前页面的标题", "页面标题", "页码", "标题"]
                    .iter()
                    .any(|name| name.starts_with(field))
            })
    });
    grows.then_some(read)
}

/// After dispatch, even a correction or an incomplete final must consume the
/// turn. No outcome hands the original scroll back for execution.
pub(super) fn reconcile(text: &str, performed: Direction) -> Follow {
    match parse(text).or_else(|| spoken_read(text)) {
        Some((direction, rest)) if direction == performed => match rest {
            "" => Follow::Done,
            read => Follow::Read(read.to_owned()),
        },
        _ => Follow::Cancel,
    }
}

// Match only literal phrases. Dictation can insert spaces between Mandarin
// syllables. English needs word boundaries, including at the end of a match.
// Keep slices of the original so a read request retains its wording and case.
fn take<'a>(text: &'a str, phrases: &[&str]) -> Option<&'a str> {
    phrases.iter().find_map(|phrase| {
        let mut rest = text;
        if phrase.is_ascii() {
            for word in phrase.split_ascii_whitespace() {
                let (head, tail) = rest.split_at_checked(word.len())?;
                if !head.eq_ignore_ascii_case(word)
                    || tail.starts_with(|c: char| c.is_ascii_alphanumeric())
                {
                    return None;
                }
                rest = tail.trim_start();
            }
        } else {
            for syllable in phrase.chars() {
                rest = rest.strip_prefix(syllable)?.trim_start();
            }
        }
        Some(rest)
    })
}

fn optional<'a>(text: &'a str, phrases: &[&str]) -> &'a str {
    take(text, phrases).unwrap_or(text)
}

fn pause(text: &str) -> &str {
    text.strip_prefix(['，', ',']).unwrap_or(text).trim_start()
}

fn clause(text: &str) -> &str {
    text.strip_prefix(['，', ',', '。', '.', '！', '!', '；', ';'])
        .unwrap_or(text)
        .trim_start()
}

// A bare comma or a new sentence starting with "Please" can precede
// another instruction. Only accept a complete courtesy ending.
fn finished(rest: &str) -> bool {
    rest.is_empty()
        || take(pause(rest), &["please"]) == Some("")
        || take(clause(rest), &["谢谢", "謝謝", "thanks", "thank you"]) == Some("")
}

fn chinese(text: &str, sentence_end: bool) -> Option<(Direction, &str)> {
    // Mac dictation often ends a complete polite imperative with a
    // trailing comma. “请向下滚动，” requests one ordinary wheel movement,
    // with no inferred unit or correction of a misheard quantity.
    let addressed = take(text, &["请", "請", "麻烦", "麻煩", "帮我", "幫我"]).is_some();
    let text = take(
        text,
        &[
            "请你",
            "請你",
            "请",
            "請",
            "麻烦你",
            "麻煩你",
            "麻烦",
            "麻煩",
        ],
    )
    .map(pause)
    .unwrap_or(text);
    let text = optional(text, &["帮我", "幫我"]);
    let text = optional(text, &["先"]);
    let (direction, rest) = if let Some(rest) = take(text, &["向下", "往下", "下"]) {
        (Direction::Down, rest)
    } else {
        (Direction::Up, take(text, &["向上", "往上", "上"])?)
    };
    if addressed && take(text, &["向下", "往下", "向上", "往上"]).is_some() {
        if let Some(tail) = take(pause(rest), &["滚动", "滾動"]) {
            if (tail.is_empty() && sentence_end) || matches!(tail, "，" | ",") {
                return Some((direction, ""));
            }
            // Let the same whole-clause parser validate a complete read-only
            // suffix. An amount, condition or incomplete suffix is not one.
            if take(
                clause(tail),
                &[
                    "然后",
                    "然後",
                    "接着",
                    "接著",
                    "并",
                    "並",
                    "告诉我",
                    "告訴我",
                    "读出",
                    "讀出",
                ],
            )
            .is_some()
            {
                return Some((direction, tail));
            }
        }
    }
    let rest = take(pause(rest), &["滚动", "滾動", "滚", "滾"])?;
    let rest = take(pause(rest), &["一", "1", "１"])?;
    let rest = take(rest, &["屏", "页", "頁"])?;
    Some((direction, rest))
}

fn english(text: &str) -> Option<(Direction, &str)> {
    fn direction(text: &str) -> Option<(Direction, &str)> {
        if let Some(rest) = take(text, &["down"]) {
            Some((Direction::Down, rest))
        } else {
            Some((Direction::Up, take(text, &["up"])?))
        }
    }
    fn amount(text: &str) -> Option<&str> {
        take(take(text, &["one", "a", "1"])?, &["page", "screen"])
    }

    let text = take(text, &["please"]).map(pause).unwrap_or(text);
    let text = take(text, &["scroll"])?;
    if let Some((dir, rest)) = direction(text) {
        Some((dir, amount(optional(pause(rest), &["by"]))?))
    } else {
        direction(amount(text)?)
    }
}

// A reporting verb alone does not make arbitrary trailing text read-only.
// Restrict both the target and the end of the request to page metadata.
fn read_only(text: &str) -> bool {
    let rest = optional(text, &["请", "請"]);
    let rest = optional(rest, &["只", "仅", "僅"]);
    let rest = optional(rest, &["用语音", "用語音", "用文字"]);
    if let Some(rest) = take(
        rest,
        &[
            "告诉我",
            "告訴我",
            "读出",
            "讀出",
            "读一下",
            "讀一下",
            "读",
            "讀",
            "念出",
            "念一下",
            "说出",
            "說出",
            "报出",
            "報出",
            "看看",
        ],
    ) {
        let rest = optional(
            pause(rest),
            &[
                "当前页面的",
                "當前頁面的",
                "当前的",
                "當前的",
                "当前",
                "當前",
                "现在的",
                "現在的",
                "这页的",
                "這頁的",
                "本页的",
                "本頁的",
                "页面的",
                "頁面的",
                "页面上的",
                "頁面上的",
                "屏幕上的",
                "螢幕上的",
            ],
        );
        return take(
            rest,
            &[
                "页码和标题",
                "頁碼和標題",
                "标题和页码",
                "標題和頁碼",
                "页面标题",
                "頁面標題",
                "页码",
                "頁碼",
                "标题",
                "標題",
            ],
        )
        .is_some_and(finished);
    }

    let rest = take(text, &["please"]).map(pause).unwrap_or(text);
    let rest = optional(rest, &["just", "only"]);
    let Some(rest) = take(
        rest,
        &["tell me", "read me", "read out", "read", "say", "report"],
    ) else {
        return false;
    };
    let rest = optional(optional(rest, &["the"]), &["current"]);
    take(
        rest,
        &[
            "page number and title",
            "page number and the title",
            "title and page number",
            "title and the page number",
            "page number",
            "page title",
            "title",
        ],
    )
    .is_some_and(finished)
}

fn checked_caption(text: &str) -> Option<&str> {
    // Never truncate to a safe-looking prefix. A question mark, quote, colon,
    // second command or even a dangling conjunction must fail closed.
    if text.len() > 256
        || text.contains(['\u{2028}', '\u{2029}'])
        || text.contains(char::is_control)
    {
        return None;
    }
    Some(text.trim())
}

fn parse(text: &str) -> Option<(Direction, &str)> {
    let text = checked_caption(text)?;
    let sentence_end = text.ends_with(['。', '.', '！', '!']);
    let text = text
        .strip_suffix(['。', '.', '！', '!'])
        .unwrap_or(text)
        .trim_end();
    let (direction, rest) = chinese(text, sentence_end).or_else(|| english(text))?;
    if finished(rest) {
        return Some((direction, ""));
    }

    let rest = clause(rest);
    let read = take(
        rest,
        &[
            "然后再",
            "然後再",
            "然后",
            "然後",
            "接着",
            "接著",
            "之后",
            "之後",
            "后",
            "後",
            "并",
            "並",
            "再",
            "and then",
            "and",
            "then",
        ],
    )
    .map(pause)
    .unwrap_or(rest);
    read_only(read).then_some((direction, read))
}

#[cfg(test)]
mod tests;
