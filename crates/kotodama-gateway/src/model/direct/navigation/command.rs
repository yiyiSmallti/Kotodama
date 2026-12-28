//! Parse the entire command. No free-form noun captures, substring matches,
//! provider-supplied counts, or accepting a prefix of a longer utterance.
use super::{context, ScrollDirection, Step, Turn, VecDeque, MAX_STEPS};
use std::collections::HashSet;

pub(super) fn normalize(text: &str) -> String {
    let mut out = String::new();
    let mut space = false;
    for c in text.chars() {
        if c.is_whitespace() {
            space = true;
            continue;
        }
        let c = match c {
            '０'..='９' => char::from(b'0' + (c as u32 - '０' as u32) as u8),
            '，' => ',',
            '／' => '/',
            _ => c.to_ascii_lowercase(),
        };
        // Dictation/OCR may insert spaces between Han characters. Preserve
        // English word boundaries. Do not synthesize an English verb or name.
        if space
            && !out.is_empty()
            && (c.is_ascii_alphabetic()
                || out.ends_with(|p: char| p.is_ascii_alphabetic())
                || c.is_ascii() && out.ends_with(|p: char| p.is_ascii()))
        {
            out.push(' ');
        }
        space = false;
        out.push(c);
    }
    out
}

fn clean(text: &str) -> Option<String> {
    if text.is_empty()
        || text.len() > 512
        || text.contains(char::is_control)
        || text.contains(['\u{2028}', '\u{2029}', '?', '？'])
    {
        return None;
    }
    let text = normalize(text);
    let text = text
        .strip_suffix(['。', '.', '！', '!'])
        .unwrap_or(&text)
        .trim_end();
    if context::guidance(text) || context::action_on_hold(text) || crate::safety::review_goal(text)
    {
        return None;
    }
    Some(text.to_owned())
}

fn take<'a>(s: &'a str, prefixes: &[&str]) -> Option<&'a str> {
    prefixes.iter().find_map(|p| {
        let rest = s.strip_prefix(p)?;
        if p.ends_with(|c: char| c.is_ascii_alphabetic())
            && rest.starts_with(|c: char| c.is_ascii_alphanumeric())
        {
            return None;
        }
        Some(rest.trim_start())
    })
}

fn optional<'a>(s: &'a str, prefixes: &[&str]) -> &'a str {
    take(s, prefixes).unwrap_or(s)
}

fn without<'a>(s: &'a str, endings: &[&str]) -> Option<&'a str> {
    endings
        .iter()
        .find_map(|p| s.strip_suffix(p))
        .map(str::trim_end)
}

fn zh_count(s: &str) -> Option<usize> {
    fn digit(s: &str) -> Option<usize> {
        ["一", "二", "三", "四", "五", "六", "七", "八", "九"]
            .iter()
            .position(|&word| word == s)
            .map(|i| i + 1)
    }
    if matches!(s, "两" | "兩") {
        return Some(2);
    }
    let (base, rest) = match s.strip_prefix("一百") {
        Some("") => return Some(100),
        Some(rest) => {
            if let Some(one) = rest.strip_prefix('零') {
                return Some(100 + digit(one)?);
            }
            (100, rest)
        }
        None => (0, s),
    };
    // Reject abbreviated hundreds such as 一百二 (102 or 120) and
    // sequences of individual digits. Require the place value explicitly.
    if let Some((tens, ones)) = rest.split_once('十') {
        let tens = match (base, tens) {
            (0, "") => 1,
            (0, "一") => return None,
            _ => digit(tens)?,
        };
        Some(base + 10 * tens + if ones.is_empty() { 0 } else { digit(ones)? })
    } else if base == 0 {
        digit(rest)
    } else {
        None
    }
}

fn en_count(s: &str) -> Option<usize> {
    const SMALL: &[&str] = &[
        "one",
        "two",
        "three",
        "four",
        "five",
        "six",
        "seven",
        "eight",
        "nine",
        "ten",
        "eleven",
        "twelve",
        "thirteen",
        "fourteen",
        "fifteen",
        "sixteen",
        "seventeen",
        "eighteen",
        "nineteen",
    ];
    const TENS: &[&str] = &[
        "twenty", "thirty", "forty", "fifty", "sixty", "seventy", "eighty", "ninety",
    ];
    if s == "one hundred" {
        return Some(100);
    }
    let (base, rest) = s.strip_prefix("one hundred ").map_or((0, s), |r| (100, r));
    if let Some(i) = SMALL.iter().position(|&word| word == rest) {
        return Some(base + i + 1);
    }
    let (tens, ones) = match rest.split_once([' ', '-']) {
        None => (rest, 0),
        Some((t, u)) => (t, 1 + SMALL[..9].iter().position(|&word| word == u)?),
    };
    Some(base + 10 * (2 + TENS.iter().position(|&word| word == tens)?) + ones)
}

fn count(s: &str) -> Option<usize> {
    let n = if s.bytes().all(|b| b.is_ascii_digit()) && !s.starts_with('0') {
        s.parse().ok()?
    } else if s.is_ascii() {
        en_count(s)?
    } else {
        zh_count(s)?
    };
    (1..=MAX_STEPS).contains(&n).then_some(n)
}

fn times(s: &str) -> Option<usize> {
    match s {
        "once" => Some(1),
        "twice" => Some(2),
        "thrice" => Some(3),
        _ => count(without(s, &["次", "下", " times", " time"])?),
    }
}

fn pages(s: &str) -> Option<usize> {
    count(without(s, &["页", "頁", " pages", " page"])?)
}

// Numbered views still require their full literal text on screen. These
// are names such as "Section 12", never ordinal indexing into screen rows.
fn numbered_view(name: &str) -> bool {
    let index = take(
        name,
        &["chapter ", "section ", "tab ", "章节", "标签页", "标签"],
    )
    .or_else(|| without(name.strip_prefix('第')?, &["章", "节", "部分"]));
    index.is_some_and(|n| {
        (n.len() <= 3
            && !n.is_empty()
            && n.bytes().all(|c| c.is_ascii_digit())
            && !n.starts_with('0'))
            || zh_count(n).is_some()
            || n.len() == 1 && n.as_bytes()[0].is_ascii_alphabetic()
    })
}

// Quoting arbitrary text or adding a button suffix never grants authority.
pub(super) fn known_view(name: &str) -> bool {
    const VIEWS: &[&str] = &[
        "概览",
        "总览",
        "概况",
        "概述",
        "摘要",
        "简介",
        "预览",
        "详情",
        "详细信息",
        "明细",
        "信息",
        "说明",
        "描述",
        "介绍",
        "内容",
        "正文",
        "目录",
        "大纲",
        "索引",
        "章节",
        "参数",
        "规格",
        "属性",
        "资料",
        "文档",
        "历史",
        "历史记录",
        "记录",
        "日志",
        "更新日志",
        "更新记录",
        "使用统计",
        "操作历史",
        "操作记录",
        "访问记录",
        "版本",
        "版本历史",
        "统计",
        "分析",
        "数据",
        "图表",
        "趋势",
        "报告",
        "状态",
        "进度",
        "活动",
        "评价",
        "评论",
        "图片",
        "照片",
        "相册",
        "封面",
        "缩略图",
        "地图",
        "路线",
        "位置",
        "帮助",
        "关于",
        "首页",
        "原文",
        "译文",
        "overview",
        "summary",
        "preview",
        "details",
        "detail",
        "info",
        "information",
        "description",
        "introduction",
        "contents",
        "outline",
        "index",
        "chapters",
        "specs",
        "specifications",
        "parameters",
        "properties",
        "documentation",
        "docs",
        "history",
        "activity",
        "logs",
        "changelog",
        "versions",
        "version history",
        "statistics",
        "stats",
        "analytics",
        "data",
        "charts",
        "trends",
        "reports",
        "status",
        "progress",
        "reviews",
        "comments",
        "photos",
        "images",
        "gallery",
        "thumbnails",
        "map",
        "location",
        "help",
        "about",
        "home",
        "original",
        "translation",
    ];
    let noun = optional(
        name,
        &[
            "基本",
            "基础",
            "详细",
            "商品",
            "产品",
            "项目",
            "文件",
            "文档",
            "版本",
            "页面",
            "图片",
            "照片",
            "作者",
            "内容",
            "技术",
            "basic ",
            "product ",
            "project ",
            "file ",
            "document ",
            "version ",
            "page ",
            "image ",
            "photo ",
            "author ",
            "usage ",
            "technical ",
        ],
    );
    VIEWS.contains(&name)
        || (name.is_ascii() == noun.is_ascii() && VIEWS.contains(&noun))
        || numbered_view(name)
}

fn label(s: &str) -> Option<&str> {
    let s = optional(s, &["the "]);
    let s = without(s, &["按钮", "选项卡", "标签页", "标签", " button", " tab"]).unwrap_or(s);
    let s = if numbered_view(s) {
        s
    } else {
        optional(s, &["按钮", "选项卡", "标签页", "标签"])
    };
    let mut name = s;
    for (left, right) in [
        ('“', '”'),
        ('「', '」'),
        ('『', '』'),
        ('【', '】'),
        ('"', '"'),
        ('\'', '\''),
    ] {
        if let Some(rest) = s.strip_prefix(left) {
            name = rest.strip_suffix(right)?.trim();
            break;
        }
    }
    (Turn::label(name).is_some() || known_view(name)).then_some(name)
}

fn scroll(s: &str) -> Option<(Step, usize)> {
    let (dir, rest) = if let Some(rest) = take(s, &["scroll down", "scroll up"]) {
        let dir = if s.starts_with("scroll down") {
            ScrollDirection::Down
        } else {
            ScrollDirection::Up
        };
        (dir, optional(rest, &["by "]))
    } else if let Some(rest) = s.strip_prefix("scroll ") {
        let n = without(rest, &[" down", " up"])?;
        (
            if rest.ends_with(" down") {
                ScrollDirection::Down
            } else {
                ScrollDirection::Up
            },
            n,
        )
    } else {
        let (dir, rest) = if let Some(rest) = take(s, &["向下", "往下", "下"]) {
            (ScrollDirection::Down, rest)
        } else {
            (ScrollDirection::Up, take(s, &["向上", "往上", "上"])?)
        };
        let rest = take(
            optional(rest, &["连续", "连"]),
            &["滚动", "滾動", "滚", "滾"],
        )?;
        (dir, rest)
    };
    let n = match rest {
        "" | "页面" | "网页" | "文档" => 1,
        _ => times(rest)
            .or_else(|| pages(rest))
            .or_else(|| count(without(rest, &["屏", " screens", " screen"])?))?,
    };
    Some((Step::Scroll(dir), n))
}

fn turn(s: &str) -> Option<(Step, usize)> {
    let (direction, rest) = if let Some(rest) = take(s, &["向上", "往上", "上"]) {
        (
            Turn::Back,
            take(optional(rest, &["连续", "连"]), &["翻动", "翻"])?,
        )
    } else if let Some(rest) = take(s, &["go back ", "turn back ", "page back "]) {
        (Turn::Back, rest)
    } else if let Some(rest) = take(
        s,
        &["go forward ", "turn forward ", "turn ", "page forward "],
    ) {
        (Turn::Forward, rest)
    } else {
        let rest = optional(s, &["向下", "往下", "下"]);
        (
            Turn::Forward,
            take(optional(rest, &["连续", "连"]), &["翻动", "翻"])?,
        )
    };
    let n = pages(rest).or_else(|| times(take(rest, &["页", "頁"])?))?;
    Some((Step::Page(direction), n))
}

const CLICK: &[&str] = &[
    "点击一下",
    "点击",
    "点开",
    "点按",
    "点一下",
    "点",
    "打开",
    "切换到",
    "切到",
    "切换至",
    "切换",
    "click on ",
    "click ",
    "open ",
    "switch to ",
    "go to ",
];

fn click(s: &str, bare: bool) -> Option<(Step, usize)> {
    let mut target = take(s, CLICK).or_else(|| bare.then_some(s))?;
    let mut n = 1;
    if let Some((t, repetitions)) = target.rsplit_once(' ').filter(|(_, r)| times(r).is_some()) {
        n = times(repetitions)?;
        target = t;
    } else if let Some((times, t)) = target.split_once('次') {
        if t.is_empty() {
            let at = times
                .trim_end_matches(|c: char| {
                    c.is_ascii_digit() || "一二三四五六七八九十百零两兩".contains(c)
                })
                .len();
            n = count(&times[at..])?;
            target = &times[..at];
        } else {
            n = count(times)?;
            target = t;
        }
    } else if let Some(rest) = target.strip_suffix(" times") {
        let (t, repetitions) = rest
            .match_indices(' ')
            .find_map(|(i, _)| Some((&rest[..i], count(&rest[i + 1..])?)))?;
        n = repetitions;
        target = t;
    }
    let name = label(target.trim())?;
    (n == 1 || Turn::label(name).is_some()).then(|| (Step::Click(name.to_owned()), n))
}

fn unit(s: &str, bare: bool) -> Option<(Step, usize)> {
    let command = optional(s, &["连续", "连着", "连"]);
    let (step, n) = scroll(command)
        .or_else(|| turn(command))
        .or_else(|| click(command, bare))?;
    (command == s || n >= 2).then_some((step, n))
}

fn unique(steps: &VecDeque<Step>) -> bool {
    let mut names = HashSet::new();
    steps.iter().all(|step| match step {
        Step::Click(name) if step.turn().is_none() => names.insert(name),
        _ => true,
    })
}

pub(super) fn steps(text: &str) -> Option<VecDeque<Step>> {
    let text = clean(text)?;
    if context::private(&text) {
        return None;
    }
    let text = optional(&text, &["麻烦你", "麻烦", "请你", "请", "please "]);
    let text = optional(text, &["帮我", "替我", "为我"]);
    let text = optional(text, &["首先", "先", "first "]);
    let ordered = take(text, &["按顺序", "依次", "逐个", "in order "]);
    let text = ordered.unwrap_or(text);
    let text = without(
        text,
        &[
            "供我阅读",
            "以便我阅读",
            "方便我阅读",
            "以便阅读",
            "让我阅读",
            " for reading",
            " so i can read",
        ],
    )
    .map(|s| s.strip_suffix(',').unwrap_or(s))
    .unwrap_or(text);
    let mut result = VecDeque::new();
    // A missing verb is permitted only in an explicitly ordered enumeration
    // of named controls. Every clause must be consumed, including the tail.
    for part in text.split([',', '、', ';', '；', '。']) {
        let mut rest = part.trim();
        loop {
            let mut inherit = ordered.is_some();
            if !result.is_empty() {
                if let Some(after) = take(
                    rest,
                    &[
                        "然后再",
                        "然后",
                        "随后",
                        "接着",
                        "最后再",
                        "最后",
                        "再",
                        "and then ",
                        "then ",
                    ],
                ) {
                    inherit = true;
                    rest = after;
                } else {
                    rest = optional(rest, &["和", "并", "and "]);
                }
            }
            let end = [
                "然后", "接着", "随后", "最后", "再", "并", " then ", " and ", "和",
            ]
            .iter()
            .filter_map(|glue| rest.find(glue))
            .min()
            .unwrap_or(rest.len());
            let (clause, tail) = rest.split_at(end);
            let bare = inherit && matches!(result.back(), Some(Step::Click(_)));
            let (step, n) = unit(clause.trim_end(), bare)?;
            if n > MAX_STEPS - result.len() {
                return None;
            }
            result.extend(std::iter::repeat_n(step, n));
            if tail.is_empty() {
                break;
            }
            rest = tail.trim_start();
        }
    }
    unique(&result).then_some(result)
}

pub(super) fn click_intent(step: &Step, intent: &str) -> bool {
    if matches!(intent, "click" | "navigate" | "click_button") {
        return true;
    }
    match step.turn() {
        Some(Turn::Forward) => matches!(
            intent,
            "next_page" | "go_to_next_page" | "click_next_page" | "turn_page"
        ),
        Some(Turn::Back) => matches!(
            intent,
            "previous_page" | "go_to_previous_page" | "click_previous_page" | "turn_page"
        ),
        None => match intent {
            "open_preview" | "preview" | "view_preview" | "click_preview" => {
                step.matches_label("预览") || step.matches_label("preview")
            }
            "open_details" | "view_details" | "click_details" => {
                step.matches_label("详情") || step.matches_label("details")
            }
            "switch_tab" | "switch_to_tab" | "open_tab" | "click_tab" | "select_tab"
            | "open_view" | "view" | "open" => true,
            _ => false,
        },
    }
}

pub(super) fn caption(step: &Step, text: &str) -> bool {
    if text.is_empty() {
        return true;
    }
    let Some(text) = clean(text) else {
        return false;
    };
    if context::private(&text) {
        return false;
    }
    if let Some(turn) = step.turn() {
        if (turn == Turn::Forward && matches!(text.as_str(), "下一步" | "next page"))
            || Turn::label(&text) == Some(turn)
        {
            return true;
        }
    }
    let cmd = optional(&text, &["先", "查看", "前往", "翻到", "view "]);
    unit(cmd, true).is_some_and(|(candidate, n)| {
        n == 1 && (candidate == *step || step.turn().is_some() && step.turn() == candidate.turn())
    })
}

fn skip<'a>(rest: &VecDeque<Step>, target: &'a str) -> Option<(usize, &'a str)> {
    let name = label(optional(target, CLICK))?;
    let mut matches = rest
        .iter()
        .enumerate()
        .filter(|(_, step)| step.matches_label(name));
    let (index, _) = matches.next()?;
    matches.next().is_none().then_some((index, name))
}

pub(super) fn skip_correction(rest: &VecDeque<Step>, text: &str) -> Option<String> {
    let text = clean(text)?;
    let target = take(optional(&text, &["请"]), &["跳过"])?;
    let (_, name) = skip(rest, target)?;
    Some(format!("略过{name}"))
}

const SKIP: &[&str] = &["跳过", "略过", "skip "];
const REPLACE: &[&str] = &[
    "下一步改成",
    "下一步改为",
    "下一步换成",
    "下一步换为",
    "change the next step to ",
    "replace the next step with ",
];

fn shortened_run(text: &str) -> Option<&str> {
    let cmd = optional(
        text,
        &["剩下的", "剩下", "剩余的", "剩余", "接下来", "后面"],
    );
    let cmd = take(cmd, &["只需要", "只要", "只", "仅", "only ", "just "])?;
    Some(optional(cmd, &["再"]))
}

// A failed edit must not be handed to single-step inference as permission
// to start a new sequence. This broader match can only veto input.
pub(super) fn edit_attempt(text: &str) -> bool {
    let text = normalize(text);
    let text = optional(&text, &["请", "please "]);
    take(text, SKIP).is_some()
        || take(optional(text, &["把", "将"]), REPLACE).is_some()
        || shortened_run(text).is_some_and(|s| {
            take(
                s,
                &[
                    "翻", "保留", "向下", "向上", "往上", "往下", "滚", "turn ", "scroll ",
                ],
            )
            .is_some()
                || take(s, CLICK).is_some()
                || s.ends_with('页')
                || s.ends_with(" pages")
        })
}

pub(super) fn revise(rest: &mut VecDeque<Step>, text: &str) -> Option<()> {
    let text = clean(text)?;
    let text = optional(&text, &["请", "please "]);
    if let Some(target) = take(text, SKIP) {
        let (index, _) = skip(rest, target)?;
        rest.remove(index)?;
        return Some(());
    }
    if context::private(text) {
        return None;
    }
    let replacement = optional(text, &["把", "将"]);
    if let Some(cmd) = take(replacement, REPLACE) {
        let (step, 1) = unit(cmd, true)? else {
            return None;
        };
        *rest.front_mut()? = step;
        return unique(rest).then_some(());
    }

    // Shrink a run without changing its direction, target, or input kind.
    let cmd = shortened_run(text)?;
    let n = if let Some(n) = pages(optional(cmd, &["翻", "保留"])) {
        rest.retain(|step| step.turn().is_some());
        n
    } else if let Some(n) = take(cmd, &["滚动", "滚"]).and_then(times) {
        rest.retain(|step| matches!(step, Step::Scroll(_)));
        n
    } else {
        let (step, n) = unit(cmd, false)?;
        let first = rest.front()?;
        if step != *first && (step.turn().is_none() || step.turn() != first.turn()) {
            return None;
        }
        n
    };
    let first = rest.front()?;
    if n > rest.len() || !rest.iter().all(|step| step == first) {
        return None;
    }
    rest.truncate(n);
    Some(())
}
