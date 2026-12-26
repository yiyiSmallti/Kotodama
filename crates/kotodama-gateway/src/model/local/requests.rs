//! Whole-utterance commands for the offline OCR backend.

use kotodama_ocr::Line;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Command {
    Find { label: String, intent: Intent },
    Choose(usize),
    Clear,
    Help,
    Reset,
    Unknown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Intent {
    Circle,
    Point,
    Arrow,
    Highlight,
    Move,
    Click,
}

impl Intent {
    fn interactive(self) -> bool {
        matches!(self, Self::Move | Self::Click)
    }
}

// English prefixes include the word boundary. Keep the original label for display.
fn after<'a>(text: &'a str, prefixes: &[&str]) -> Option<&'a str> {
    prefixes.iter().find_map(|prefix| {
        text.get(..prefix.len())?
            .eq_ignore_ascii_case(prefix)
            .then(|| text[prefix.len()..].trim_start())
    })
}

pub(super) fn parse(text: &str) -> Command {
    use Intent::*;

    let text = text.trim();
    if text.len() > 512
        || text.contains(char::is_control)
        || text.contains(['\u{2028}', '\u{2029}'])
    {
        return Command::Unknown;
    }
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let text = text
        .strip_suffix(['。', '.', '！', '!'])
        .unwrap_or(&text)
        .trim_end();
    let text = after(text, &["请你", "请", "please "]).unwrap_or(text);
    let text = after(text, &["帮我", "麻烦你", "麻烦"]).unwrap_or(text);
    match text.to_ascii_lowercase().as_str() {
        "帮助" | "怎么用" | "怎么用？" | "怎么开始" | "help" | "help?" | "/help" | "?" | "？" => {
            return Command::Help
        }
        "清除"
        | "清空"
        | "清除标注"
        | "清空标注"
        | "清除所有标注"
        | "清除全部标注"
        | "clear"
        | "/clear"
        | "clear annotations"
        | "clear all annotations"
        | "clear the annotations" => return Command::Clear,
        "重置" | "重置会话" | "新任务" | "换个任务" | "reset" | "/reset" | "/new" => {
            return Command::Reset
        }
        _ => {}
    }
    if let Some(n) = choice(text) {
        return Command::Choose(n);
    }

    // Longest alternatives first. Once a verb matches, a malformed target
    // must fail the entire request, including any text after a closing quote.
    const VERBS: &[(Intent, &[&str])] = &[
        (Circle, &["圈出", "圈一下", "标出", "标注"]),
        (Circle, &["找一下", "找到", "查找", "找"]),
        (Circle, &["circle ", "find ", "show me ", "where is "]),
        (Point, &["指出", "指向", "标记"]),
        (Point, &["point to ", "point at ", "point out ", "mark "]),
        (
            Arrow,
            &["用箭头指向", "画个箭头指向", "画箭头指向", "箭头指向"],
        ),
        (Arrow, &["draw an arrow to ", "arrow to ", "arrow "]),
        (Highlight, &["高亮显示", "高亮", "highlight "]),
        (
            Move,
            &["把鼠标移动到", "把鼠标移到", "将鼠标移动到", "将鼠标移到"],
        ),
        (Move, &["鼠标移动到", "鼠标移到", "移动鼠标到"]),
        (Move, &["move the mouse to ", "move mouse to "]),
        (Move, &["move the cursor to ", "move cursor to "]),
        (Move, &["move the pointer to ", "move pointer to "]),
        (
            Click,
            &["点击一下", "点击", "单击", "点一下", "click on ", "click "],
        ),
    ];
    for &(intent, prefixes) in VERBS {
        if let Some(rest) = after(text, prefixes) {
            return match target(rest, intent) {
                Some(label) => Command::Find {
                    label: label.to_owned(),
                    intent,
                },
                None => Command::Unknown,
            };
        }
    }
    Command::Unknown
}

fn choice(text: &str) -> Option<usize> {
    let selected = after(text, &["选择", "选", "choose ", "select "]);
    let text = selected.unwrap_or(text);
    let number = if let Some(ordinal) = text.strip_prefix('第') {
        ordinal.strip_suffix(['个', '项'])?.trim()
    } else {
        selected?
    };
    if number.bytes().all(|b| b.is_ascii_digit()) {
        return number.parse().ok().filter(|&n| n > 0);
    }
    ["一", "二", "三", "四", "五", "六", "七", "八", "九", "十"]
        .iter()
        .position(|&n| n == number)
        .map(|i| i + 1)
}

fn target(text: &str, intent: Intent) -> Option<&str> {
    let text = if intent.interactive() {
        text
    } else {
        text.strip_suffix(['?', '？']).unwrap_or(text).trim_end()
    };
    let text = after(text, &["the "]).unwrap_or(text);
    let text = if text.to_ascii_lowercase().ends_with(" button") {
        &text[..text.len() - " button".len()]
    } else {
        text.strip_suffix("按钮").unwrap_or(text)
    }
    .trim_end();

    let pairs = [
        ('“', '”'),
        ('「', '」'),
        ('『', '』'),
        ('‘', '’'),
        ('"', '"'),
        ('\'', '\''),
    ];
    let pair = pairs.iter().find(|&&(open, _)| text.starts_with(open));
    let label = match pair {
        Some(&(open, close)) => text.strip_prefix(open)?.strip_suffix(close)?.trim(),
        None => text,
    };
    if label.is_empty()
        || pairs.iter().any(|&(a, b)| label.contains([a, b]))
        || label.contains([',', '，', ';', '；', '。', '!', '！', '?', '？', '、'])
    {
        return None;
    }
    if intent.interactive() && !single_target(label, pair.is_some()) {
        return None;
    }
    Some(label)
}

// An unquoted action takes one word. Require explicit quotes for a multi-word
// caption, and reject negations, questions and follow-up instructions even then.
fn single_target(label: &str, quoted: bool) -> bool {
    if !label
        .chars()
        .all(|c| c.is_alphanumeric() || quoted && matches!(c, ' ' | '-' | '_'))
        || !label.chars().any(char::is_alphanumeric)
    {
        return false;
    }
    // Chinese clauses need no spaces. Keep bare captions short and require
    // quotes when a number might refer to a choice from the previous turn.
    if !quoted
        && ((!label.is_ascii() && label.chars().count() > 4)
            || label.chars().all(char::is_numeric)
            || label.contains(['按', '点'])
            || label.starts_with('第')
            || label.ends_with(['次', '吧', '么', '嘛'])
            || matches!(label, "它" | "他" | "她" | "这" | "那" | "看看" | "一下"))
    {
        return false;
    }
    const EN: &[&str] = &[
        "no",
        "not",
        "never",
        "dont",
        "without",
        "except",
        "instead",
        "stop",
        "avoid",
        "and",
        "or",
        "then",
        "but",
        "if",
        "unless",
        "before",
        "after",
        "click",
        "doubleclick",
        "move",
        "drag",
        "press",
        "type",
        "scroll",
        "tap",
        "twice",
        "where",
        "what",
        "how",
    ];
    const ZH: &[&str] = &[
        "不", "别", "勿", "没", "无需", "禁止", "停止", "而是", "或", "和", "与", "跟", "然后",
        "并", "再", "后", "同时", "如果", "还是", "吗", "呢", "哪", "怎么", "如何", "教我", "这里",
        "那里", "这个", "那个", "什么", "点击", "单击", "双击", "右击", "移动", "拖", "按下",
        "回车", "输入", "滚动",
    ];
    let lower = label.to_ascii_lowercase();
    if matches!(
        lower.as_str(),
        "the" | "a" | "an" | "on" | "at" | "button" | "please"
    ) || matches!(
        lower.as_str(),
        "it" | "this" | "that" | "here" | "there" | "again" | "once" | "nothing"
    ) {
        return false;
    }
    !lower
        .split(|c: char| !c.is_ascii_alphanumeric())
        .any(|word| EN.contains(&word))
        && !ZH.iter().any(|s| label.contains(s))
}

/// Keep every tie in OCR order so the caller can ask the user to choose.
pub(super) fn matches(label: &str, lines: &[Line], intent: Intent) -> Vec<usize> {
    fn normalize(text: &str) -> String {
        text.split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .to_lowercase()
    }

    let label = normalize(label);
    let mut exact = Vec::new();
    let mut partial = Vec::new();
    if label.is_empty() {
        return exact;
    }
    for (i, line) in lines.iter().enumerate() {
        let text = normalize(&line.text);
        if text == label {
            exact.push(i);
        } else if !intent.interactive() && exact.is_empty() && text.contains(&label) {
            partial.push(i);
        }
    }
    if exact.is_empty() {
        partial
    } else {
        exact
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use Intent::*;

    #[test]
    fn parses_localized_requests_and_preserves_captions() {
        for (text, intent, label) in [
            ("圈出保存按钮", Circle, "保存"),
            ("帮我标出「保存」", Circle, "保存"),
            ("找一下“x”", Circle, "x"),
            ("请帮我圈出『保存按钮』。", Circle, "保存按钮"),
            ("Where is the Save As button?", Circle, "Save As"),
            ("指出设置", Point, "设置"),
            ("Point to Files", Point, "Files"),
            ("用箭头指向“下载”", Arrow, "下载"),
            ("Draw an arrow to Settings", Arrow, "Settings"),
            ("高亮显示搜索", Highlight, "搜索"),
            ("Highlight 'Sign In'", Highlight, "Sign In"),
            ("点击“发送”", Click, "发送"),
            ("点击“取消”", Click, "取消"),
            ("点击“Save As”", Click, "Save As"),
            ("请点击保存按钮。", Click, "保存"),
            ("Click Save", Click, "Save"),
            (
                "  PLEASE  click ON the \"Save As\" button! ",
                Click,
                "Save As",
            ),
            ("把鼠标移到“应用”", Move, "应用"),
            ("Move the mouse to Save", Move, "Save"),
        ] {
            assert_eq!(
                parse(text),
                Command::Find {
                    label: label.into(),
                    intent
                },
                "{text}"
            );
        }
    }

    #[test]
    fn choices_are_positive_one_based_and_consume_the_entire_request() {
        for text in [
            "第2个",
            "第二个",
            "选 2",
            "请选择第二个",
            "choose 2",
            "Choose  2.",
        ] {
            assert_eq!(parse(text), Command::Choose(2), "{text}");
        }
        assert_eq!(parse("第一个"), Command::Choose(1));
        assert_eq!(parse("第十个"), Command::Choose(10));
        for text in [
            "选",
            "第0个",
            "选 0",
            "choose -1",
            "choose +2",
            "第2个和第3个",
            "choose 2 or 3",
            "选第二个然后点击",
            "choose 9999999999999999999999999",
        ] {
            assert_eq!(parse(text), Command::Unknown, "{text}");
        }
    }

    #[test]
    fn controls_are_standalone() {
        for (text, expected) in [
            ("请清除标注", Command::Clear),
            ("/clear", Command::Clear),
            ("Clear all annotations", Command::Clear),
            ("帮助", Command::Help),
            ("怎么开始", Command::Help),
            ("help", Command::Help),
            ("新任务", Command::Reset),
            ("/reset", Command::Reset),
            ("/new", Command::Reset),
            ("clear then click Save", Command::Unknown),
            ("hello", Command::Unknown),
        ] {
            assert_eq!(parse(text), expected, "{text}");
        }
    }

    #[test]
    fn safety_checks_apply_to_both_actions_in_both_languages() {
        for verb in ["点击", "点一下", "单击", "把鼠标移到", "移动鼠标到"] {
            for prefix in ["请勿", "不要", "别", "帮我找一下", "可以", "只教我怎么"]
            {
                let text = format!("{prefix}{verb}保存");
                assert!(
                    !matches!(
                        parse(&text),
                        Command::Find {
                            intent: Move | Click,
                            ..
                        }
                    ),
                    "{text}"
                );
            }
            for tail in [
                "它",
                "看看",
                "保存么",
                "先别",
                "A再点B",
                "A跟B",
                "A按B",
                "A或B",
                "A和B",
                "保存后退出",
                "“保存”然后退出",
                "保存；继续",
                "“A” “B”",
            ] {
                let text = format!("{verb}{tail}");
                assert_eq!(parse(&text), Command::Unknown, "{text}");
            }
        }
        for verb in ["click", "click on", "move the mouse to", "move cursor to"] {
            for prefix in ["Please don't", "do not", "never", "how do I", "could you"] {
                let text = format!("{prefix} {verb} Save");
                assert_eq!(parse(&text), Command::Unknown, "{text}");
            }
            for tail in [
                "again",
                "that",
                "nothing",
                "not Save",
                "Save or Close",
                "\"Save\" then exit",
                "Save, close",
                "\"Save\" \"Close\"",
                "Save?",
            ] {
                let text = format!("{verb} {tail}");
                assert_eq!(parse(&text), Command::Unknown, "{text}");
            }
        }
    }

    #[test]
    fn rejects_ambiguous_actions_even_if_the_first_label_is_quoted() {
        for text in [
            "不要点击“保存”",
            "请别把鼠标移到保存",
            "先别点击",
            "怎么点击保存",
            "点击哪里",
            "点击“发送”吗",
            "点击保存？",
            "点击保存不要提交",
            "点击保存然后退出",
            "点击保存后关闭",
            "点击保存两次",
            "点击保存和发送",
            "点击第2个",
            "Click 2",
            "点击“保存”再点“发送”",
            "点击“保存”和“取消”",
            "把鼠标移到保存并点击",
            "移动鼠标到搜索框双击",
            "把鼠标移到保存，点击",
            "鼠标移到保存按钮不要点",
            "Don't click Save",
            "Please do not click Save",
            "Click not Save",
            "Click Save?",
            "Click Save As",
            "Click on",
            "Click the button",
            "Click it",
            "Click Save and close",
            "Click “Save” or “Send”",
            "Move the mouse to Save then click",
            "move mouse to \"Save\" without clicking",
            "Click Save; click Send",
            "Click Save\nClick Send",
            "Click Save\u{2028}Click Send",
            "clickable Save",
            "点击",
            "点击按钮",
            "点击“”",
            "点击“保存",
            "点击「保存”",
            "点击“保存”“发送”",
            "Click \"Save\" now",
            "圈出“保存”然后点击",
            "找一下「」",
        ] {
            assert_eq!(parse(text), Command::Unknown, "{text:?}");
        }
    }

    fn line(text: &str) -> Line {
        Line {
            text: text.into(),
            x: 0,
            y: 0,
            w: 10,
            h: 10,
            confidence: 0.9,
        }
    }

    #[test]
    fn preserves_all_exact_ties_in_ocr_order() {
        let lines = ["Save As", " SAVE ", "Other", "save", "AutoSave"].map(line);
        for intent in [Circle, Point, Arrow, Highlight, Move, Click] {
            assert_eq!(matches("Save", &lines, intent), [1, 3]);
            assert!(matches("  ", &lines, intent).is_empty());
        }
        assert_eq!(matches("save   as", &lines, Click), [0]);
    }

    #[test]
    fn only_marks_can_fall_back_to_substrings() {
        let lines = ["另存为", "保存副本", "取消", "自动保存"].map(line);
        for intent in [Circle, Point, Arrow, Highlight] {
            assert_eq!(matches("保存", &lines, intent), [1, 3]);
        }
        for intent in [Move, Click] {
            assert!(matches("保存", &lines, intent).is_empty());
            assert!(matches("Save", &[line("Save!"), line("Save As")], intent).is_empty());
        }
    }
}
