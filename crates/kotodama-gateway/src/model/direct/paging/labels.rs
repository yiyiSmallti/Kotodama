//! Parse complete OCR labels. Don't infer page numbers from selection counts,
//! ranks, row IDs, a bare Next, or text that merely mentions navigation.

use kotodama_ocr::Line;

use super::Rect;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Language {
    Chinese,
    English,
}

#[derive(Clone, Debug)]
pub(super) struct Navigation {
    page: (u32, u32),
    language: Language,
    pub count: Rect,
    pub label: Rect,
}

impl Navigation {
    pub fn agrees(&self, other: &Self) -> bool {
        self.page == other.page
            && self.language == other.language
            // A mixed-script title can change Vision's vertical padding.
            // Its centre stays fixed; verify pixels across the union below.
            && self.count.near(other.count,8.max(self.count.h.min(other.count.h)/2))
            && self.label.near(other.label,8)
    }
}

fn normalized(text: &str) -> String {
    text.trim()
        .chars()
        .map(|c| match c {
            '０'..='９' => (b'0' + (c as u32 - '０' as u32) as u8) as char,
            '／' => '/',
            '，' => ',',
            '：' => ':',
            '頁' => '页',
            _ => c.to_ascii_lowercase(),
        })
        .collect()
}

fn number(s: &str) -> Option<u32> {
    let s = s.trim();
    if s.is_empty() || s.len() > 6 || !s.bytes().all(|c| c.is_ascii_digit()) {
        return None;
    }
    s.parse().ok()
}

// Both numbers must belong to the same page expression. Keep the page
// noun mandatory even next to the button: many lists also display "4/5".
fn pages(text: &str) -> Option<(u32, u32)> {
    let (text, title) = text
        .split_once(['•', '·', '・', '|', '｜'])
        // A comma can separate a subtitle only after the complete 共…页
        // clause. Never drop the comma before the total or infer a digit.
        .or_else(|| {
            text.rsplit_once(',')
                .filter(|(head, _)| head.contains('共') && head.trim_end().ends_with('页'))
        })
        .unwrap_or((text, ""));
    if title.contains(['页', '/', '共', ','])
        || title.contains("page")
        || title.contains("提交")
        || title.contains("下一步")
        || title.contains("submit")
    {
        return None;
    }
    let text = text.trim();
    if text.contains('页') {
        // Removing character spacing must not splice separate numbers.
        let mut parts = text.split_whitespace();
        if parts.clone().zip(parts.by_ref().skip(1)).any(|(a, b)| {
            a.ends_with(|c: char| c.is_ascii_digit()) && b.starts_with(|c: char| c.is_ascii_digit())
        }) {
            return None;
        }
        let s: String = text.split_whitespace().collect();
        let prefix = s.strip_prefix("页码:").or_else(|| s.strip_prefix("页码"));
        let s = prefix.unwrap_or(&s);
        let first = s.strip_prefix('第');
        let s = first.unwrap_or(s);
        if let Some((a, b)) = s.split_once('/') {
            let total = b.strip_prefix('共').unwrap_or(b);
            if prefix.is_none() && first.is_none() && !total.ends_with('页') {
                return None;
            }
            return Some((
                number(a.strip_suffix('页').unwrap_or(a))?,
                number(total.strip_suffix('页').unwrap_or(total))?,
            ));
        }
        let (a, b) = s.split_once('页')?;
        let b = b.strip_prefix(',').unwrap_or(b).strip_prefix('共')?;
        return Some((number(a)?, number(b.strip_suffix('页')?)?));
    }
    let prefix = text.strip_prefix("page");
    let text = prefix.unwrap_or(text).trim_start();
    let text = text.strip_prefix(':').unwrap_or(text).trim_start();
    let suffix = text.strip_suffix(" pages");
    if prefix.is_none() && suffix.is_none() {
        return None;
    }
    let text = suffix.unwrap_or(text);
    let (a, b) = text.split_once('/').or_else(|| text.split_once(" of "))?;
    Some((number(a)?, number(b)?))
}

fn button(text: &str) -> Option<Language> {
    let text = text
        .strip_suffix(['›', '»', '→', '>'])
        .unwrap_or(text)
        .trim_end();
    if text.split_whitespace().eq(["next", "page"]) {
        Some(Language::English)
    } else if text
        .chars()
        .filter(|c| !c.is_whitespace())
        .eq("下一页".chars())
    {
        Some(Language::Chinese)
    } else {
        None
    }
}

// Vision sometimes splits “第 2 页， 共 7 页” into separate observations.
// Pair only a single head and tail with the same language, baseline and scale.
fn split_count(a: (&str, Rect), b: (&str, Rect)) -> Option<((u32, u32), Rect)> {
    let (first, left) = a;
    let (last, right) = b;
    let size = left.h.min(right.h);
    if left.right() > right.x
        || right.x - left.right() > size * 2
        || left.center().1.abs_diff(right.center().1) > size / 3
        || left.h.abs_diff(right.h) > size / 2
    {
        return None;
    }
    Some((pages(&format!("{first} {last}"))?, left.union(right)))
}

pub(super) fn navigation(lines: &[Line]) -> Option<Navigation> {
    // Truncation could hide a duplicate.
    if lines.len() >= 4096 {
        return None;
    }
    let (mut count, mut head, mut tail, mut target) = (None, None, None, None);
    for line in lines {
        let text = normalized(&line.text);
        let area = Rect::from(line);
        let reliable = |min| (min..=1.0).contains(&line.confidence) && (10..=96).contains(&line.h);
        if let Some(language) = button(&text) {
            if target.replace((language, area)).is_some() || !reliable(0.5) {
                return None;
            }
            continue;
        }
        let compact: String = text.split_whitespace().collect();
        if compact.contains("下一页") || compact.contains("nextpage")
            || "下一步 next nextstep 提交 submit 确认 確認 確定 确定 confirm cancel 取消 ok 允许 allow disabled 已禁用 不可用"
                .split_ascii_whitespace().any(|s|s==compact) {
            return None;
        }
        if let Some(page) = pages(&text) {
            // Vision often returns 0.3 on a combined number + title. Demand
            // the same reading and identical pixels again after the checks.
            if count.replace((page, area)).is_some() || !reliable(0.3) {
                return None;
            }
        } else if text.starts_with("page ") || compact.starts_with('第') && compact.contains('页')
        {
            if head.replace((text, area)).is_some() || !reliable(0.5) {
                return None;
            }
        } else if (text.starts_with("of ") || compact.starts_with('共') && compact.contains('页'))
            && (tail.replace((text, area)).is_some() || !reliable(0.5))
        {
            return None;
        }
    }
    let (page, count) = match (count, head, tail) {
        (Some(one), None, None) => one,
        (None, Some((a, l)), Some((b, r))) => split_count((&a, l), (&b, r))?,
        _ => return None,
    };
    let (language, label) = target?;
    (page.0 > 0 && page.0 < page.1 && !label.intersects(count)).then_some(Navigation {
        page,
        language,
        count,
        label,
    })
}

// Only compact selection badges or numeric selection counts may update.
// Avoid retaining arbitrary OCR content across the user's list operation.
#[derive(Clone)]
pub(super) struct Status {
    area: Rect,
    kind: &'static str,
    value: u32,
    total: Option<u32>,
}

fn status(line: &Line) -> Option<Status> {
    if line.w > 10 * line.h || line.h > 64 || !(0.3..=1.0).contains(&line.confidence) {
        return None;
    }
    let text: String = normalized(&line.text).split_whitespace().collect();
    let (kind, value, total) = match text.as_str() {
        "未勾选" | "未勾選" | "未选中" | "unchecked" | "unselected" => ("box", 0, None),
        "已勾选" | "已勾選" | "已选中" | "checked" | "selected" => ("box", 1, None),
        _ => {
            let (kind, n) = ["本页已选", "已选择", "已选", "已選", "selected", "checked"]
                .into_iter()
                .find_map(|prefix| text.strip_prefix(prefix).map(|n| (prefix, n)))
                .or_else(|| text.strip_suffix("selected").map(|n| ("selected", n)))?;
            let n = n
                .trim_start_matches(':')
                .trim_end_matches(['张', '项', '个', '張', '項']);
            let (value, total) =
                if let Some((value, total)) = n.split_once('/').or_else(|| n.split_once("of")) {
                    (number(value)?, Some(number(total)?))
                } else {
                    (number(n)?, None)
                };
            if total.is_some_and(|total| value > total) {
                return None;
            }
            (kind, value, total)
        }
    };
    Some(Status {
        area: Rect::from(line),
        kind,
        value,
        total,
    })
}

pub(super) fn statuses(lines: &[Line]) -> Option<Vec<Status>> {
    let found: Vec<_> = lines.iter().filter_map(status).take(33).collect();
    (found.len() <= 32).then_some(found)
}

pub(super) fn status_changes(before: &[Status], lines: &[Line]) -> Option<Vec<Rect>> {
    let after = statuses(lines)?;
    let mut changes = Vec::new();
    for old in before {
        let a = old.area;
        let mut matches = after.iter().filter(|s| {
            let b = s.area;
            old.kind == s.kind
                && a.x.abs_diff(b.x) <= a.h
                && a.y.abs_diff(b.y) <= 5
                && a.h.abs_diff(b.h) <= 8
                && a.w.abs_diff(b.w) <= a.h
        });
        let Some(new) = matches.next() else { continue };
        if matches.next().is_some()
            || old.total != new.total
            || new.value.checked_sub(old.value)? > 5
        {
            return None;
        }
        if old.value != new.value {
            changes.push(a.union(new.area).padded(3));
        }
    }
    // At most five checks and two counters.
    (changes.len() <= 7).then_some(changes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn page_numbers_require_an_unambiguous_unit_and_two_integers() {
        for (s, expected) in [
            ("第 1 页，共 26 页•标题", (1, 26)),
            ("第２頁 ／ 共 １０頁", (2, 10)),
            ("第 2 / 12 页", (2, 12)),
            ("2页共8页", (2, 8)),
            ("3/6页", (3, 6)),
            ("页码： 4 / 20", (4, 20)),
            ("Page 2 of 12", (2, 12)),
            ("PAGE 4/10", (4, 10)),
            ("2 of 8 pages", (2, 8)),
            ("Page: 2 / 9 | Title", (2, 9)),
        ] {
            assert_eq!(pages(&normalized(s)), Some(expected), "{s}");
        }
        for s in [
            "3/5",
            "本页已选 4/5",
            "第1页",
            "共20页",
            "第2页，共10条",
            "第1期共12页",
            "2 of 6",
            "page 1 of ?",
            "Page 2 of 10 items",
            "Selected 2 of 9 pages",
            "Page 2 of 6 / 7",
            "第l页共8页",
            "Page +1 of 2",
            "第1页共9页提交",
            "Page 3 of 88888888",
        ] {
            assert_eq!(pages(&normalized(s)), None, "{s}");
        }
    }

    #[test]
    fn next_must_name_a_page_and_nothing_else() {
        for s in ["下一页", "下 一 頁", "Next page", "NEXT  PAGE ›"] {
            assert!(button(&normalized(s)).is_some(), "{s}");
        }
        for s in [
            "Next",
            "下一步",
            "下一面",
            "提交",
            "nextpage",
            "Next Page & Submit",
            "下一页并保存",
            "Go to Next Page",
            "不是下一页",
            "Next chapter",
        ] {
            assert!(button(&normalized(s)).is_none(), "{s}");
        }
    }
}
