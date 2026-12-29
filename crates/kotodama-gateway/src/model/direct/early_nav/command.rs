//! Parse a complete, single recognizer hypothesis. Only the leading verb
//! and its literal object can name a proposal. Never search for a command.
use super::super::{context, early};
use super::{Follow, MacApp, Nav};

// Equivalents veto ambiguous screens and repeated actions. They never
// substitute for the spelling specifically requested by the speaker.
const LABELS: &[&[&str]] = &[
    &["预览", "預覽", "preview"],
    &["详情", "詳情", "详细信息", "詳細資訊", "details", "detail"],
    &["下一页", "下一頁", "next page"],
    &["上一页", "上一頁", "previous page"],
];

pub(super) fn label(name: &str) -> Option<&'static [&'static str]> {
    LABELS.iter().copied().find(|group| group.contains(&name))
}

// Preserve case and ASR spacing in any returned suffix. Spaces between
// Mandarin syllables are harmless, but "openNotes" isn't an English verb.
fn literal<'a>(mut text: &'a str, phrase: &str) -> Option<&'a str> {
    if phrase.is_ascii() {
        for word in phrase.split_ascii_whitespace() {
            let (head, tail) = text.split_at_checked(word.len())?;
            if !head.eq_ignore_ascii_case(word)
                || tail.starts_with(|c: char| c.is_ascii_alphanumeric())
            {
                return None;
            }
            text = tail.trim_start();
        }
    } else {
        for c in phrase.chars() {
            text = text.strip_prefix(c)?.trim_start();
        }
    }
    Some(text)
}

pub(in crate::model::direct) fn take<'a>(text: &'a str, choices: &[&str]) -> Option<&'a str> {
    choices.iter().find_map(|p| literal(text, p))
}

fn optional<'a>(text: &'a str, choices: &[&str]) -> &'a str {
    take(text, choices).unwrap_or(text)
}

fn pause(text: &str) -> &str {
    text.strip_prefix(['，', ',']).unwrap_or(text).trim_start()
}

pub(in crate::model::direct) fn request(text: &str) -> &str {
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
            "please",
        ],
    )
    .map(pause)
    .unwrap_or(text);
    let text = optional(text, &["帮我", "幫我", "帮忙", "幫忙"]);
    take(text, &["先", "first"]).map(pause).unwrap_or(text)
}

fn launch(text: &str) -> Option<(Nav, &str)> {
    use MacApp::*;
    const APPS: &[(MacApp, &[&str])] = &[
        (
            TextEdit,
            &["文本编辑", "文本編輯", "文字編輯", "textedit", "text edit"],
        ),
        (Calculator, &["计算器", "計算器", "calculator"]),
        (
            Freeform,
            &["无边记", "無邊記", "無邊畫布", "freeform", "free form"],
        ),
        (Preview, &["预览", "預覽", "preview"]),
        (Notes, &["备忘录", "備忘錄", "notes"]),
        (Safari, &["safari"]),
        (Finder, &["访达", "訪達", "finder"]),
    ];
    let rest = take(
        text,
        &["打开", "打開", "启动", "啟動", "open", "launch", "start"],
    )?;
    let rest = optional(rest, &["一下", "the"]);
    APPS.iter().find_map(|(app, aliases)| {
        let mut tail = take(rest, aliases)?;
        if *app == Safari {
            tail = optional(tail, &["浏览器", "瀏覽器", "browser"]);
        }
        Some((
            Nav::Launch(app.clone()),
            optional(tail, &["应用程序", "應用程式", "应用", "應用", "app"]),
        ))
    })
}

fn tab(text: &str) -> Option<(Nav, &str)> {
    if let Some(rest) = take(text, &["switch to", "go to", "switch"]) {
        let rest = optional(rest, &["the"]);
        if let Some(tail) = literal(rest, "next tab") {
            return Some((Nav::NextTab, tail));
        }
        return Some((Nav::PreviousTab, literal(rest, "previous tab")?));
    }
    let rest = take(
        text,
        &["切换到", "切換到", "切到", "切换", "切換", "转到", "轉到"],
    )?;
    let (nav, rest) = if let Some(tail) = rest.strip_prefix('下') {
        (Nav::NextTab, tail)
    } else {
        (Nav::PreviousTab, rest.strip_prefix('上')?)
    };
    let rest = optional(
        rest.trim_start(),
        &["一个", "一個", "1个", "1個", "个", "個", "一"],
    );
    Some((
        nav,
        take(
            rest,
            &["标签页", "標籤頁", "标签", "標籤", "选项卡", "分頁", "tab"],
        )?,
    ))
}

fn click(text: &str) -> Option<(Nav, &str)> {
    let rest = take(
        text,
        &[
            "点击", "點擊", "点按", "點按", "单击", "單擊", "点", "點", "click on", "click", "tap",
        ],
    )?;
    let rest = optional(rest, &["一下", "the"]);
    LABELS
        .iter()
        .flat_map(|group| group.iter())
        .find_map(|&name| {
            let tail = literal(rest, name)?;
            Some((
                Nav::Label(name.to_owned()),
                optional(tail, &["按钮", "按鈕", "button"]),
            ))
        })
}

fn head(text: &str) -> Option<(Nav, &str)> {
    let text = request(text);
    launch(text).or_else(|| tab(text)).or_else(|| click(text))
}

fn finished(rest: &str) -> bool {
    rest.is_empty()
        || take(
            pause(rest),
            &[
                "谢谢你",
                "謝謝你",
                "谢谢",
                "謝謝",
                "please",
                "thanks",
                "thank you",
            ],
        ) == Some("")
}

// A partial may stop inside one *known* word or phrase. Never accept
// arbitrary text just because a reporting verb was recognized earlier.
fn fragment(text: &str, choices: &[&str]) -> bool {
    let text = if text.starts_with(|c: char| c.is_ascii_alphabetic()) {
        text.split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .to_ascii_lowercase()
    } else {
        text.split_whitespace().collect::<String>()
    };
    choices
        .iter()
        .any(|p| p.len() > text.len() && p.starts_with(&text))
}

fn read_only(text: &str, interim: bool) -> bool {
    let text = request(text);
    if text.is_empty() {
        return false;
    }
    let (verbs, qualifiers, fields): (&[&str], &[&str], &[&str]) =
        if text.starts_with(|c: char| c.is_ascii_alphabetic()) {
            (
                &["tell me", "read out", "read me", "read", "say"],
                &["the current", "current", "the"],
                &[
                    "page title",
                    "window title",
                    "title",
                    "page number",
                    "result",
                    "number",
                    "contents",
                    "what you see",
                    "what is on screen",
                ],
            )
        } else {
            (
                &[
                    "告诉我",
                    "告訴我",
                    "读出",
                    "讀出",
                    "读一下",
                    "讀一下",
                    "念出",
                    "说出",
                    "說出",
                    "看看",
                ],
                &[
                    "当前页面的",
                    "當前頁面的",
                    "当前窗口的",
                    "當前視窗的",
                    "目前的",
                    "当前的",
                    "當前的",
                    "当前",
                    "當前",
                    "现在的",
                    "現在的",
                    "页面上的",
                    "屏幕上的",
                    "页面的",
                    "頁面的",
                    "这页的",
                ],
                &[
                    "标题和页码",
                    "页码和标题",
                    "页面标题",
                    "頁面標題",
                    "窗口标题",
                    "标题",
                    "標題",
                    "页码",
                    "頁碼",
                    "结果",
                    "結果",
                    "数字",
                    "數字",
                    "内容",
                    "內容",
                    "显示的数字",
                    "屏幕上显示的数字",
                    "屏幕上显示的内容",
                    "显示了什么",
                    "看到了什么",
                    "屏幕上有什么",
                    "现在显示什么",
                ],
            )
        };
    if interim && fragment(text, verbs) {
        return true;
    }
    let Some(rest) = take(text, verbs) else {
        return false;
    };
    let rest = pause(rest);
    // Check the longer alternative before consuming a shorter one: e.g.
    // "当前窗" is growing into "当前窗口的", not "当前" + an unknown field.
    if interim && fragment(rest, qualifiers) {
        return true;
    }
    let field = optional(rest, qualifiers);
    (interim && fragment(field, fields)) || take(field, fields).is_some_and(finished)
}

fn asr_pause(c: char) -> bool {
    c.is_whitespace() || matches!(c, '，' | ',')
}

fn suffix(tail: &str, interim: bool) -> Option<&str> {
    const JOIN: &[&str] = &[
        "然后再",
        "然後再",
        "然后",
        "然後",
        "接着",
        "接著",
        "之后",
        "之後",
        "再",
        "并",
        "並",
        "后",
        "後",
        "and then",
        "then",
        "and",
    ];
    let clause = tail
        .strip_prefix(['，', ',', '。', '.', '！', '!', '；', ';'])
        .map(|rest| rest.trim_start_matches(asr_pause));
    if interim && clause.is_some_and(|s| !s.is_empty() && fragment(s, JOIN)) {
        return Some("");
    }
    take(clause.unwrap_or(tail), JOIN)
        .map(|rest| rest.trim_start_matches(asr_pause))
        .or_else(|| clause.filter(|s| !s.is_empty()))
}

// Check the shape only. The ordinary final path handles the actual calculation.
fn calculation(text: &str) -> bool {
    fn number(text: &str) -> Option<&str> {
        let digits = text.trim_start_matches(|c: char| c.is_ascii_digit());
        if (1..=4).contains(&(text.len() - digits.len())) {
            return Some(digits.trim_start());
        }
        take(
            text,
            &[
                "零", "一", "二", "两", "三", "四", "五", "六", "七", "八", "九", "十",
            ],
        )
    }
    fn expression(text: &str) -> Option<&str> {
        let rest = take(
            text,
            &[
                "计算一下",
                "计算",
                "算一下",
                "算",
                "計算",
                "calculate",
                "compute",
            ],
        )?;
        let rest = number(rest)?;
        let rest = rest
            .strip_prefix(['+', '-', '×', '*', '/', '÷', '＋', '－'])
            .or_else(|| {
                take(
                    rest,
                    &[
                        "加上",
                        "加",
                        "减去",
                        "减",
                        "減",
                        "乘以",
                        "乘",
                        "除以",
                        "plus",
                        "minus",
                        "times",
                        "divided by",
                    ],
                )
            })?;
        number(rest.trim_start())
    }
    expression(text).is_some_and(finished)
}

// An explicit series of named clicks may survive the first receipt. Reject
// the entire suffix if any label (including a translated alias) is repeated.
fn clicks(first: &str, mut rest: &str) -> bool {
    let mut seen = vec![label(first)];
    while let Some((Nav::Label(next), tail)) = click(request(rest)) {
        let group = label(&next);
        if seen.contains(&group) {
            return false;
        }
        if finished(tail) {
            return true;
        }
        seen.push(group);
        let Some(more) = suffix(tail, false) else {
            return false;
        };
        rest = more;
    }
    false
}

// No wildcard remainder. The ordinary final decision path receives only
// complete, explicit instructions that cannot repeat the first action.
fn continuation(rest: &str, first: &Nav) -> bool {
    if let Some((next, tail)) = head(rest) {
        return match (first, &next) {
            (Nav::Label(a), Nav::Label(_)) => clicks(a, rest),
            _ => *first != next && finished(tail),
        };
    }
    if early::prefix(rest).is_some() {
        return true;
    }
    let rest = request(rest);
    let objects: &[&str] = match first {
        Nav::Launch(MacApp::Calculator) => return calculation(rest),
        Nav::Launch(MacApp::Notes) => &["备忘录", "備忘錄", "笔记", "筆記", "note"],
        Nav::Launch(MacApp::TextEdit) => {
            &["空白文档", "文档", "文件", "blank document", "document"]
        }
        Nav::Launch(MacApp::Freeform) => &["白板", "画板", "board"],
        Nav::Launch(MacApp::Safari) => &["标签页", "標籤頁", "分頁", "tab"],
        _ => return false,
    };
    let Some(rest) = take(
        rest,
        &[
            "新建",
            "创建",
            "建立",
            "create a new",
            "create a blank",
            "open a new",
        ],
    ) else {
        return false;
    };
    take(
        optional(rest, &["一个", "一個", "一条", "一條", "一份"]),
        objects,
    )
    .is_some_and(finished)
}

pub(super) fn parse(text: &str, interim: bool) -> Option<(Nav, Follow)> {
    if text.len() > 384
        || text.contains(char::is_control)
        || text.contains(['\u{2028}', '\u{2029}'])
        || context::private(text)
        || context::guidance(text)
        || context::action_on_hold(text)
        || crate::safety::review_goal(&text.to_ascii_lowercase())
    {
        return None;
    }
    // Mac dictation appends (sometimes repeated) spaced commas before
    // it has the next word. Keep final incomplete clauses fail-closed.
    let text = text.trim();
    let text = if interim {
        text.trim_end_matches(asr_pause)
    } else {
        text
    };
    let text = text
        .strip_suffix(['。', '.', '！', '!'])
        .unwrap_or(text)
        .trim_end();
    let (first, tail) = head(text)?;
    if finished(tail) {
        return Some((first, Follow::Done));
    }
    let rest = suffix(tail, interim)?;
    // Partial connectors and reads only keep the original candidate alive.
    // They never reach the action-capable continuation path as final text.
    let read = rest.trim_end_matches(asr_pause);
    let follow = if interim && (rest.is_empty() || read_only(read, true)) {
        Follow::Cancel
    } else if !interim && read_only(read, false) {
        Follow::Read(read.to_owned())
    } else if continuation(rest, &first) {
        Follow::Continue(rest.to_owned())
    } else {
        return None;
    };
    Some((first, follow))
}
