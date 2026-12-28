//! Match explicitly named OCR labels. Build the index on the Vision worker;
//! caption updates probe it using only substrings of the short utterance.
use std::collections::HashMap;

use super::{context, Annotation, AnnotationKind, Line, Point, ID};

const MAX_LABEL: usize = 32;
const MAX_COPIES: usize = 32;

const GUIDANCE: &[&str] = &[
    "圈出",
    "圈一下",
    "圆圈",
    "标注",
    "标出",
    "标记",
    "高亮",
    "位置",
    "哪里",
    "在哪",
    "找到",
    "找一下",
];
const ACTIONS: &[&str] = &["点击", "点一下", "选择", "打开", "点开", "帮我点", "请点"];

fn normalize(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut space = false;
    for c in s.chars() {
        if c.is_whitespace() {
            space = true;
            continue;
        }
        if space && c.is_ascii_alphanumeric() && out.ends_with(|c: char| c.is_ascii_alphanumeric())
        {
            out.push(' ');
        }
        space = false;
        out.push(if c == '’' {
            '\''
        } else {
            c.to_ascii_lowercase()
        });
    }
    out
}

fn contains(text: &str, phrases: &[&str]) -> bool {
    phrases.iter().any(|s| text.contains(s))
}

fn words(text: &str) -> impl Iterator<Item = &str> {
    text.split(|c: char| !c.is_ascii_alphanumeric() && c != '\'')
        .filter(|s| !s.is_empty())
}

// Strip only a trailing restriction on input after an explicit request for
// visual guidance. Never strip a withdrawal of the mark itself.
pub(super) fn caption(text: &str) -> Option<String> {
    if text.len() > 512 || context::private(text) {
        return None;
    }
    let lower = normalize(text);
    let mut text = lower.trim_end_matches(['。', '，', ',', '.', '！', '!', '?', '？', ' ']);
    let visual = contains(text, GUIDANCE)
        || text.contains("show me")
        || words(text).any(|w| {
            matches!(
                w,
                "where" | "circle" | "highlight" | "mark" | "find" | "locate"
            )
        });
    if visual {
        for suffix in [
            "不要点击",
            "不要操作",
            "别点击",
            "do not click",
            "don't click",
        ] {
            if let Some(head) = text.strip_suffix(suffix) {
                text = head.trim_end_matches(['，', ',', ' ']);
                text = text.strip_suffix(" and").unwrap_or(text);
                break;
            }
        }
    }
    const EXCLUSIONS: &[&str] = &[
        "无需",
        "禁止",
        "停下",
        "停止",
        "停手",
        "算了",
        "取消标",
        "取消圈",
        "取消点击",
        "取消高亮",
        "清除标",
        "撤销",
        "排除",
        "除了",
        "除外",
        "还是",
        "以及",
        "然后",
        "都圈",
        "全部",
        "other than",
        "anything but",
        "cancel the highlight",
        "cancel the circle",
        "cancel clicking",
        "never mind",
        "right now",
    ];
    const NEGATIVE_OR_MULTIPLE: &[&str] = &[
        "no",
        "not",
        "never",
        "dont",
        "stop",
        "without",
        "except",
        "exclude",
        "excluding",
        "avoid",
        "skip",
        "instead",
        "and",
        "or",
        "then",
        "both",
        "all",
        "neither",
    ];
    if text.contains(['不', '别', '勿', '没', '或', '和', '、'])
        || contains(text, EXCLUSIONS)
        || words(text).any(|w| NEGATIVE_OR_MULTIPLE.contains(&w) || w.ends_with("n't"))
    {
        return None;
    }
    let intent = visual
        || text.contains("按钮")
        || contains(text, ACTIONS)
        || text.starts_with('点')
        || words(text)
            .any(|w| matches!(w, "button" | "click" | "select" | "open" | "tap" | "press"));
    intent.then(|| text.to_owned())
}

#[derive(Clone, Copy)]
struct Rect {
    left: i32,
    top: i32,
    right: i32,
    bottom: i32,
}

impl Rect {
    fn new(line: &Line) -> Option<Self> {
        if !(0.5..=1.).contains(&line.confidence) || line.w < 2 || line.h < 2 {
            return None;
        }
        Some(Self {
            left: line.x.try_into().ok()?,
            top: line.y.try_into().ok()?,
            right: line.x.checked_add(line.w - 1)?.try_into().ok()?,
            bottom: line.y.checked_add(line.h - 1)?.try_into().ok()?,
        })
    }

    fn highlight(self) -> Annotation {
        Annotation {
            id: ID.into(),
            kind: AnnotationKind::Highlight,
            points: vec![
                Point::new(self.left, self.top),
                Point::new(self.right, self.bottom),
            ],
            color: "#4BCFB1".into(),
            ttl_ms: 2800,
            ..Default::default()
        }
    }
}

#[derive(Default)]
pub struct Labels(HashMap<String, Option<Vec<Rect>>>);

struct Mention<'a> {
    name: &'a str,
    boxes: &'a [Rect],
    start: usize,
    end: usize,
}

impl Labels {
    pub(super) fn new(lines: &[Line]) -> Self {
        const GENERIC: &[&str] = &[
            "按钮",
            "点击",
            "哪里",
            "选择",
            "button",
            "click",
            "select",
            "the",
            "where",
            "circle",
            "highlight",
            "show",
            "find",
            "please",
        ];
        let mut labels = Self::default();
        for line in lines {
            let name = normalize(&line.text);
            if !(2..=MAX_LABEL).contains(&name.chars().count())
                || GENERIC.contains(&name.as_str())
                || GUIDANCE.contains(&name.as_str())
                || name != "打开" && ACTIONS.contains(&name.as_str())
                || context::private(&name)
            {
                continue;
            }
            // An unreliable duplicate must not promote its neighbor to the
            // requested position, e.g. the "second" of three visible items.
            let entry = labels.0.entry(name).or_insert_with(|| Some(Vec::new()));
            if let Some(boxes) = entry {
                match Rect::new(line) {
                    Some(rect) if boxes.len() < MAX_COPIES => boxes.push(rect),
                    _ => *entry = None,
                }
            }
        }
        labels
    }

    fn mentions(&self, text: &str) -> Option<Vec<Mention<'_>>> {
        let mut found = Vec::new();
        let word = |c: char| c.is_ascii_alphanumeric() || c == '_';
        for (start, first) in text.char_indices() {
            if first == ' ' || word(first) && text[..start].ends_with(word) {
                continue;
            }
            for (offset, last) in text[start..].char_indices().take(MAX_LABEL).skip(1) {
                let end = start + offset + last.len_utf8();
                if last == ' ' || word(last) && text[end..].starts_with(word) {
                    continue;
                }
                if let Some((name, boxes)) = self.0.get_key_value(&text[start..end]) {
                    // "Open the file" doesn't name an Open button. Keep a
                    // literal "Open" in "circle the second Open" available.
                    if matches!(name.as_str(), "open" | "打开")
                        && matches!(
                            text[..start].trim(),
                            "" | "please" | "请" | "帮我" | "请帮我"
                        )
                        && !text[end..].trim_start().starts_with("button")
                        && !text[end..].starts_with("按钮")
                    {
                        continue;
                    }
                    if found.len() >= 2 {
                        return None;
                    }
                    found.push(Mention {
                        name,
                        boxes: boxes.as_deref()?,
                        start,
                        end,
                    });
                }
            }
        }
        Some(found)
    }

    pub(super) fn resolve(&self, text: &str) -> Option<(&str, usize, Annotation)> {
        let found = self.mentions(text)?;
        let (label, rect) = match found.as_slice() {
            [label] => {
                let before = &text[..label.start];
                let after = &text[label.end..];
                let context = format!("{before} {after}");
                if relation(&context).is_some() || missing_reference(before, after) {
                    return None; // Missing neighbor or incomplete dictation.
                }
                (label, choose(&context, label.boxes)?)
            }
            [a, b] if a.end <= b.start && a.name != b.name => {
                let between = &text[a.end..b.start];
                let outside = format!("{} {}", &text[..a.start], &text[b.end..]);
                if ordinal(&outside)?.0 != 0
                    || ordinal(between)?.0 != 0
                    || !sides(&outside).is_empty()
                    || relation(&outside).is_some()
                {
                    return None;
                }
                let (relation, anchor_first) = named_relation(between)?;
                let (label, anchor) = if anchor_first { (b, a) } else { (a, b) };
                let [reference] = anchor.boxes else {
                    return None;
                };
                (label, neighbor(relation, *reference, label.boxes)?)
            }
            _ => return None,
        };
        Some((label.name, label.boxes.len(), rect.highlight()))
    }
}

// “圈出草稿右边的删除” must not degrade to “圈出右边的删除” when
// OCR misses 草稿. Conversely, never select 草稿 when 删除 is missing.
fn missing_reference(before: &str, after: &str) -> bool {
    // A possessive with one unread label must not select the remaining
    // word, e.g. “项目的下载按钮” with only 项目 or only 下载 visible.
    let before = before.trim_end_matches(['“', '‘', '"', '\'', ' ', '「']);
    let after = after.trim_start_matches(['”', '’', '"', '\'', ' ', '」']);
    if let Some(rest) = after.strip_prefix('的') {
        if ![
            "按钮", "位置", "菜单", "链接", "选项", "图标", "标签", "入口",
        ]
        .iter()
        .any(|s| rest.starts_with(s))
        {
            return true;
        }
    }
    if let Some(head) = before.strip_suffix('的') {
        if sides(head).is_empty() && !head.contains('第') && !head.ends_with("屏幕上") {
            return true;
        }
    }
    [
        "左边", "右边", "左侧", "右侧", "上方", "下方", "上面", "下面", "上边", "下边",
    ]
    .iter()
    .any(|direction| {
        if let Some((head, _)) = before.split_once(direction) {
            let head = head.trim_end_matches([' ', '的']);
            let positions = [
                "最", "靠", "从", "在", "位于", "屏幕", "窗口", "界面", "页面", "点",
            ];
            return !head.is_empty()
                && !positions
                    .iter()
                    .chain(GUIDANCE)
                    .chain(ACTIONS)
                    .any(|word| head.ends_with(word));
        }
        after
            .split_once(direction)
            .is_some_and(|(_, rest)| rest.starts_with('的'))
    })
}

#[derive(Clone, Copy, PartialEq)]
enum Side {
    Left,
    Right,
    Top,
    Bottom,
}

impl Side {
    // Intervals in reading order starting at the requested edge.
    fn interval(self, r: Rect) -> (i32, i32) {
        match self {
            Self::Left => (r.left, r.right),
            Self::Right => (-r.right, -r.left),
            Self::Top => (r.top, r.bottom),
            Self::Bottom => (-r.bottom, -r.top),
        }
    }
}

fn sides(text: &str) -> Vec<Side> {
    use Side::*;
    let mut sides = Vec::new();
    for (side, zh, en) in [
        (
            Left,
            &["左侧", "左边", "最左", "靠左", "从左", "左上", "左下"][..],
            &["left", "leftmost"][..],
        ),
        (
            Right,
            &["右侧", "右边", "最右", "靠右", "从右", "右上", "右下"],
            &["right", "rightmost"],
        ),
        (
            Top,
            &[
                "上方", "上边", "上面", "最上", "靠上", "从上", "顶部", "左上", "右上",
            ],
            &["top", "upper", "topmost", "uppermost"],
        ),
        (
            Bottom,
            &[
                "下方", "下边", "下面", "最下", "靠下", "从下", "底部", "左下", "右下",
            ],
            &["bottom", "lower", "bottommost", "lowermost"],
        ),
    ] {
        if contains(text, zh) || words(text).any(|w| en.contains(&w)) {
            sides.push(side);
        }
    }
    sides
}

// Zero means no ordinal. A malformed or conflicting ordinal fails closed.
fn ordinal(text: &str) -> Option<(usize, bool)> {
    let mut rank = 0;
    let reverse = contains(text, &["倒数", "最后"]) || words(text).any(|w| w == "last");
    if let Some((_, tail)) = text.split_once('第') {
        if tail.contains('第') {
            return None;
        }
        let number = tail
            .trim_start()
            .split(|c: char| !c.is_ascii_digit() && !"一二三四五六七八九十".contains(c))
            .next()?;
        rank = ["一", "二", "三", "四", "五", "六", "七", "八", "九", "十"]
            .iter()
            .position(|s| *s == number)
            .map(|i| i + 1)
            .or_else(|| number.parse().ok())?;
        if rank == 0 {
            return None;
        }
    }
    for word in words(text) {
        let n = [
            "first", "second", "third", "fourth", "fifth", "sixth", "seventh", "eighth", "ninth",
            "tenth",
        ]
        .iter()
        .position(|s| *s == word)
        .map(|i| i + 1)
        .or_else(|| {
            let n = word.trim_end_matches(char::is_alphabetic);
            matches!(&word[n.len()..], "st" | "nd" | "rd" | "th")
                .then(|| n.parse().ok())
                .flatten()
        });
        if let Some(n) = n {
            if rank != 0 || n == 0 {
                return None;
            }
            rank = n;
        }
    }
    if text.contains("倒数") && rank == 0 {
        return None;
    }
    if reverse && rank == 0 {
        rank = 1;
    }
    Some((rank, reverse))
}

fn choose(text: &str, boxes: &[Rect]) -> Option<Rect> {
    use Side::*;
    let (rank, reverse) = ordinal(text)?;
    let sides = sides(text);
    if sides.contains(&Left) && sides.contains(&Right)
        || sides.contains(&Top) && sides.contains(&Bottom)
        || contains(
            text,
            &["right click", "left click", "right-click", "left-click"],
        )
    {
        return None;
    }
    if sides.is_empty() && rank == 0 {
        return match boxes {
            [only] => Some(*only),
            _ => None,
        };
    }
    if rank == 0 {
        // A corner has to win both axes. Treat overlapping intervals as
        // ties, including small OCR jitter between rows in the same column.
        let mut candidates = boxes.iter().filter(|r| {
            sides.iter().all(|side| {
                let (start, _) = side.interval(**r);
                boxes.iter().all(|other| start <= side.interval(*other).1)
            })
        });
        let winner = *candidates.next()?;
        return candidates.next().is_none().then_some(winner);
    }
    let side = match sides.as_slice() {
        [] => {
            // Unqualified ordinals need a single row or column. A grid or
            // a diagonal needs an explicit reading direction.
            let row = boxes.iter().map(|r| r.top).max()? <= boxes.iter().map(|r| r.bottom).min()?;
            let column =
                boxes.iter().map(|r| r.left).max()? <= boxes.iter().map(|r| r.right).min()?;
            if !row && !column {
                return None;
            }
            match (row, reverse) {
                (true, false) => Left,
                (true, true) => Right,
                (false, false) => Top,
                (false, true) => Bottom,
            }
        }
        [side] if !reverse && (text.contains('从') || words(text).any(|w| w == "from")) => *side,
        _ => return None,
    };
    let mut sorted = boxes.to_vec();
    sorted.sort_unstable_by_key(|r| side.interval(*r).0);
    if sorted
        .windows(2)
        .any(|pair| side.interval(pair[0]).1 >= side.interval(pair[1]).0)
    {
        return None;
    }
    sorted.get(rank - 1).copied()
}

#[derive(Clone, Copy)]
enum Relation {
    Near,
    Row,
    At(Side),
    Associated,
}

// Only a bare possessive may imply an association. A stated direction
// always has to hold, even when some other label happens to be closer.
fn named_relation(text: &str) -> Option<(Relation, bool)> {
    let clean = text.trim_matches(['“', '”', '‘', '’', '"', '\'', ' ', '「', '」']);
    if clean == "的" {
        return Some((Relation::Associated, true));
    }
    let clean = clean
        .strip_prefix("按钮")
        .unwrap_or(clean)
        .trim_matches('的');
    let side = match clean {
        "左侧" | "左边" | "左方" => Side::Left,
        "右侧" | "右边" | "右方" => Side::Right,
        "上方" | "上面" | "上边" => Side::Top,
        "下方" | "下面" | "下边" => Side::Bottom,
        _ => return relation(text),
    };
    Some((Relation::At(side), true))
}

// In “草稿旁边的保存” the reference comes first. In “Save next to Draft”
// it comes last. A second label by itself is never evidence of proximity.
fn relation(text: &str) -> Option<(Relation, bool)> {
    use Relation::*;
    if contains(text, &["旁边", "附近", "边上", "旁的", "相邻"]) {
        Some((Near, true))
    } else if contains(
        text,
        &[
            "这一行",
            "那一行",
            "这行",
            "那行",
            "同一行",
            "所在行",
            "行的",
        ],
    ) {
        Some((Row, true))
    } else if contains(text, &["same row as", "on the row with", "in the row with"]) {
        Some((Row, false))
    } else if contains(text, &["next to", "adjacent to"])
        || words(text).any(|w| matches!(w, "beside" | "near" | "alongside" | "by"))
    {
        Some((Near, false))
    } else if text.contains("left of") {
        Some((At(Side::Left), false))
    } else if text.contains("right of") {
        Some((At(Side::Right), false))
    } else if words(text).any(|w| w == "above") {
        Some((At(Side::Top), false))
    } else if words(text).any(|w| w == "below") {
        Some((At(Side::Bottom), false))
    } else {
        None
    }
}

fn neighbor(relation: Relation, reference: Rect, boxes: &[Rect]) -> Option<Rect> {
    let mut distances = Vec::new();
    let height = i64::from(reference.bottom - reference.top) + 1;
    for &r in boxes {
        let dx = i64::from(
            (r.left - reference.right)
                .max(reference.left - r.right)
                .max(0),
        );
        let dy = i64::from(
            (r.top - reference.bottom)
                .max(reference.top - r.bottom)
                .max(0),
        );
        let matches = match relation {
            Relation::Associated => true,
            Relation::Near => dx + dy <= 16 * height,
            Relation::Row => dy == 0,
            Relation::At(side) => {
                let aligned = match side {
                    Side::Left | Side::Right => dy == 0,
                    Side::Top | Side::Bottom => dx == 0,
                };
                aligned && side.interval(r).1 < side.interval(reference).0
            }
        };
        if matches && dx + dy > 0 {
            distances.push((dx + dy, r));
        }
    }
    distances.sort_unstable_by_key(|(gap, _)| *gap);
    let &(gap, winner) = distances.first()?;
    if matches!(relation, Relation::Associated) {
        // With no explicit direction require close alignment on one axis,
        // plus a clear gap to the runner-up. Use glyph size, not pixels.
        let aligned = |a: i32, b: i32, c: i32, d: i32| {
            let overlap = i64::from(b.min(d) - a.max(c)) + 1;
            2 * overlap > i64::from((b - a).min(d - c))
        };
        let size = height.min(i64::from(winner.bottom - winner.top) + 1);
        if gap > 4 * size
            || !aligned(reference.top, reference.bottom, winner.top, winner.bottom)
                && !aligned(reference.left, reference.right, winner.left, winner.right)
            || distances
                .get(1)
                .is_some_and(|(next, _)| *next - gap < size.max(gap / 2))
        {
            return None;
        }
    }
    if let Some((other, _)) = distances.get(1) {
        if matches!(relation, Relation::Row) || *other - gap < height / 2 {
            return None;
        }
    }
    Some(winner)
}
