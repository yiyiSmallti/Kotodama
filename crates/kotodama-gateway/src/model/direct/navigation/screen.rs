//! Evidence from one full stream image. The previous observation may veto a
//! step, but only the new observation can supply its point.
use std::hash::{DefaultHasher, Hash, Hasher};

use kotodama_ocr::Line;
use kotodama_proto::{Action, MouseButton, Point, ScrollDirection, Size, VideoFrame};

use super::super::{preview, vision};
use super::{command::normalize, context, Reply, Stamp, Step, Turn};
use std::sync::{mpsc::Receiver, Arc};

pub(super) struct Screen {
    pub stamp: Stamp,
    size: Size,
    lines: Vec<Line>,
}

pub(super) enum Progress {
    Navigated,
    Scrolled(Point),
}

const CONFIDENT: f32 = 0.70;
// On macOS Vision often scores a correctly recognized line at exactly 0.5.
// Such a line can corroborate another observation, never authorize a new
// target by itself.
const CORROBORATED: f32 = 0.50;

fn suspect(text: &str) -> bool {
    crate::safety::review_goal(text)
        || context::private(text)
        || [
            "弹窗",
            "对话框",
            "警告",
            "请稍",
            "加载中",
            "正在加载",
            "出错",
            "失败",
            "是否",
            "确定",
            "取消",
            "关闭",
            "保存",
            "删除",
            "继续",
            "提交",
            "登录",
            "审批",
            "权限",
            "授权",
            "教程",
            "购买",
            "安装",
            "执行",
            "下一步",
            "禁用",
            "不可用",
            "无法使用",
            "不可点",
            "遮挡",
            "模糊",
            "拒绝",
            "访问受限",
            "需验证",
            "已锁定",
            "无法点击",
            "已到末页",
            "已到首页",
            "確定",
            "確認",
            "儲存",
            "刪除",
            "繼續",
            "允許",
            "登入",
            "載入中",
            "權限",
            "are you sure",
            "please wait",
            "sign in",
            "log in",
            "try again",
            "not responding",
            "access denied",
            "access required",
            "sign out",
        ]
        .iter()
        .any(|fragment| text.contains(fragment))
        || text.split(|c: char| !c.is_ascii_alphabetic()).any(|w| {
            matches!(
                w,
                "ok" | "okay"
                    | "cancel"
                    | "close"
                    | "continue"
                    | "accept"
                    | "agree"
                    | "deny"
                    | "save"
                    | "delete"
                    | "remove"
                    | "install"
                    | "apply"
                    | "retry"
                    | "loading"
                    | "error"
                    | "failed"
                    | "warning"
                    | "alert"
                    | "dialog"
                    | "modal"
                    | "popup"
                    | "login"
                    | "tutorial"
                    | "proceed"
                    | "unlock"
                    | "dismiss"
                    | "disabled"
                    | "unavailable"
                    | "blocked"
                    | "obscured"
                    | "denied"
                    | "restricted"
                    | "locked"
            )
        })
        || matches!(
            text,
            "是" | "否" | "提示" | "知道了" | "好的" | "yes" | "no"
        )
}

fn center(line: &Line) -> Point {
    Point::new((line.x + line.w / 2) as i32, (line.y + line.h / 2) as i32)
}

fn contains(line: &Line, p: Point) -> bool {
    let (Ok(x), Ok(y)) = (u32::try_from(p.x), u32::try_from(p.y)) else {
        return false;
    };
    (line.x..line.x + line.w).contains(&x) && (line.y..line.y + line.h).contains(&y)
}

fn aligned(a: &Line, b: &Line) -> bool {
    let h = a.h.max(b.h);
    a.h.abs_diff(b.h) <= h / 3
        && (center(a).y.abs_diff(center(b).y) <= h / 2 + 2
            || center(a).x.abs_diff(center(b).x) <= h / 2 + 2)
}

fn meaningful(line: &Line) -> bool {
    line.confidence >= CORROBORATED
        && line
            .text
            .chars()
            .filter(|c| c.is_alphabetic())
            .take(3)
            .count()
            >= 3
        && Turn::label(&line.text).is_none()
}

#[derive(Clone, Copy)]
struct Page {
    number: u32,
    total: Option<u32>,
    labelled: bool,
}

impl Page {
    fn parse(text: &str) -> Option<Self> {
        // Only complete, labelled page indices or page fractions, never a
        // number inside some other text (timestamps, order IDs, etc.).
        let en = text.strip_prefix("page ");
        let zh = text.strip_prefix('第');
        let text = en.or(zh).unwrap_or(text);
        let pair = text
            .split_once(" of ")
            .or_else(|| en.and_then(|s| s.split_once("of")))
            .or_else(|| text.split_once('/'))
            .or_else(|| text.split_once(",共"))
            .or_else(|| text.split_once("共"));
        let (position, total) = if let Some((a, b)) = pair {
            let b = b.trim();
            (a, Some(b.strip_prefix('共').unwrap_or(b)))
        } else if en.is_some() || zh.is_some() && text.ends_with(['页', '頁']) {
            (text, None)
        } else {
            return None;
        };
        fn number(s: &str) -> Option<u32> {
            let s = s.trim();
            let s = s.strip_suffix(['页', '頁']).unwrap_or(s).trim_end();
            if s.is_empty() || s.len() > 5 || !s.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            s.parse().ok().filter(|n| *n > 0)
        }
        let position = number(position)?;
        let total = match total {
            Some(s) => Some(number(s)?),
            None => None,
        };
        total.is_none_or(|n| position <= n).then_some(Self {
            number: position,
            total,
            labelled: en.is_some() || text.contains(['页', '頁']),
        })
    }

    fn destination(self, turn: Turn) -> Option<u32> {
        match turn {
            Turn::Forward if Some(self.number) != self.total => Some(self.number + 1),
            Turn::Back if self.number > 1 => Some(self.number - 1),
            _ => None,
        }
    }
}

impl Screen {
    pub(super) fn scan(frame: &Arc<VideoFrame>) -> Option<Receiver<Option<Self>>> {
        let frame = frame.clone();
        vision::start_scan(&preview::SLOT, move || Self::recognize(&frame))
    }

    fn recognize(frame: &VideoFrame) -> Option<Self> {
        if !frame.jpeg.starts_with(&[0xff, 0xd8]) || !frame.jpeg.ends_with(&[0xff, 0xd9]) {
            return None;
        }
        let lines =
            kotodama_ocr::recognize(&frame.jpeg, frame.width.into(), frame.height.into()).ok()?;
        Self::new(frame, lines)
    }

    pub(super) fn new(frame: &VideoFrame, mut lines: Vec<Line>) -> Option<Self> {
        let size = Size::new(frame.width.into(), frame.height.into());
        if size.width < 160 || size.height < 120 || !(2..=512).contains(&lines.len()) {
            return None;
        }
        for line in &mut lines {
            if !(0.0..=1.0).contains(&line.confidence)
                || line.w == 0
                || line.h == 0
                || line.w > size.width.saturating_sub(line.x)
                || line.h > size.height.saturating_sub(line.y)
                || line.text.len() > 4096
                || line.text.contains(char::is_control)
            {
                return None;
            }
            line.text = normalize(&line.text);
            if line.text.is_empty() || suspect(&line.text) {
                return None;
            }
        }
        Some(Self {
            stamp: Stamp::of(frame),
            size,
            lines,
        })
    }

    // A cursor, clock or re-encoded JPEG can hide a return to a page. Keep
    // a second, order-independent fingerprint of the reading area. Include
    // vertical position so coherent scrolling of the same rows is progress.
    pub fn view_id(&self) -> u64 {
        let mut rows: Vec<_> = self
            .lines
            .iter()
            .filter(|l| self.body(l))
            .map(|l| (center(l).y / 6, &l.text))
            .collect();
        rows.sort_unstable();
        let mut hash = DefaultHasher::new();
        rows.hash(&mut hash);
        self.page()
            .map(|(p, _)| (p.number, p.total))
            .hash(&mut hash);
        hash.finish()
    }

    fn page(&self) -> Option<(Page, &Line)> {
        let mut markers = self
            .lines
            .iter()
            .filter_map(|l| Some((Page::parse(&l.text)?, l)));
        let (page, line) = markers.next()?;
        (markers.next().is_none() && line.confidence >= CORROBORATED && self.clear(line, 0))
            .then_some((page, line))
    }

    fn clear(&self, line: &Line, margin: u32) -> bool {
        !self.lines.iter().any(|other| {
            !std::ptr::eq(line, other)
                && line.x < other.x + other.w + margin
                && other.x < line.x + line.w + margin
                && line.y < other.y + other.h + margin
                && other.y < line.y + line.h + margin
        })
    }

    // Low-confidence duplicates and overlapping text are ambiguity, not
    // something to discard before counting matches.
    fn target(&self, step: &Step) -> Option<&Line> {
        // Decorations cannot authorize a click, but a second decorated
        // variant makes the literal label ambiguous.
        let mut matches = self.lines.iter().filter(|l| {
            let plain = l
                .text
                .trim_matches([' ', '›', '‹', '»', '«', '→', '←', '>', '<', '…']);
            step.matches_label(plain)
                || step
                    .turn()
                    .is_some_and(|turn| Turn::label(plain) == Some(turn))
        });
        let line = matches.next()?;
        let len = line.text.chars().count() as u32;
        let margin = (line.h / 4).max(3);
        if !step.matches_label(&line.text)
            || matches.next().is_some()
            || line.confidence < CORROBORATED
            || !(8..=self.size.height / 8).contains(&line.h)
            || line.w < 8
            || line.w > self.size.width / 3
            || line.w * 6 < len * line.h
            || line.w > len * line.h * 2
            || line.x < margin
            || line.y < (self.size.height / 32).max(margin)
            || line.x + line.w + margin > self.size.width
            || line.y + line.h + margin > self.size.height
            || !self.clear(line, margin)
        {
            return None;
        }
        if let Some(turn) = step.turn() {
            let (page, marker) = self.page()?;
            page.destination(turn)?;
            if !self.headings().any(|l| l.confidence >= CORROBORATED) {
                return None;
            }
            // An unlabelled ratio could just be a selection count. Accept it
            // only between opposing controls on a pagination strip.
            if !aligned(marker, line)
                || !page.labelled
                    && !self.lines.iter().any(|peer| {
                        let x = center(marker).x;
                        peer.confidence >= CORROBORATED
                            && Turn::label(&peer.text).is_some_and(|other| other != turn)
                            && aligned(peer, marker)
                            && (center(peer).x.min(center(line).x)
                                ..center(peer).x.max(center(line).x))
                                .contains(&x)
                    })
            {
                return None;
            }
        }
        Some(line)
    }

    fn body(&self, line: &Line) -> bool {
        let p = center(line);
        meaningful(line)
            && Page::parse(&line.text).is_none()
            && (self.size.height / 8..self.size.height * 7 / 8).contains(&(p.y as u32))
            && (self.size.width / 8..self.size.width * 7 / 8).contains(&(p.x as u32))
    }

    fn reading_point(&self) -> Option<Point> {
        let mut body = self
            .lines
            .iter()
            .filter(|l| self.body(l) && self.clear(l, 0));
        let first = body.next()?;
        let second = body.find(|l| l.y.abs_diff(first.y) > first.h)?;
        [first, second]
            .into_iter()
            .chain(body)
            .map(center)
            .min_by_key(|p| {
                p.x.abs_diff(self.size.width as i32 / 2) + p.y.abs_diff(self.size.height as i32 / 2)
            })
    }

    pub fn witness(&self, step: &Step, action: &Action) -> bool {
        match action {
            Action::Click { at: Some(p), .. } => self
                .target(step)
                .is_some_and(|l| l.confidence >= CONFIDENT && contains(l, *p)),
            Action::Scroll { at, .. } => {
                self.reading_point().is_some()
                    && at.is_none_or(|p| {
                        let (w, h) = (self.size.width as i32, self.size.height as i32);
                        (w / 8..w * 7 / 8).contains(&p.x) && (h / 8..h * 7 / 8).contains(&p.y)
                    })
            }
            _ => false,
        }
    }

    fn same_place(&self, a: &Line, b: &Line) -> bool {
        center(a).x.abs_diff(center(b).x) <= self.size.width / 24
            && center(a).y.abs_diff(center(b).y) <= self.size.height / 32
            && a.h.abs_diff(b.h) <= a.h.max(b.h) / 3
    }

    fn anchor(&self, line: &Line) -> bool {
        line.confidence >= CORROBORATED
            && line.text.chars().filter(|c| c.is_alphabetic()).count() >= 2
            && self.lines.iter().any(|old| {
                old.text == line.text
                    && old.confidence >= CORROBORATED
                    && self.same_place(old, line)
            })
    }

    // The counter and its toolbar are shared by unrelated documents. Require
    // independent heading evidence even for the final page. If a document
    // cannot be identified, leave its navigation to ordinary single steps.
    fn headings(&self) -> impl Iterator<Item = &Line> {
        self.lines.iter().filter(|l| {
            l.y + l.h / 2 <= self.size.height / 4
                && l.y + l.h / 2 >= self.size.height / 32
                && l.text.chars().filter(|c| c.is_alphabetic()).count() >= 2
                && Turn::label(&l.text).is_none()
                && Page::parse(&l.text).is_none()
                && !super::command::known_view(&l.text)
        })
    }

    fn same_document(&self, new: &Self) -> bool {
        let same = |a: &Self, b: &Self| {
            a.headings().all(|l| {
                l.confidence >= CORROBORATED
                    && b.headings().any(|other| {
                        other.confidence >= CORROBORATED
                            && other.text == l.text
                            && a.same_place(l, other)
                    })
            })
        };
        self.headings().next().is_some() && same(self, new) && same(new, self)
    }

    fn control(&self, old: &Self, step: &Step) -> Option<&Line> {
        let target = self.target(step)?;
        let repeated = old.lines.iter().any(|l| step.matches_label(&l.text));
        if repeated {
            let prior = old.target(step)?;
            if prior.text != target.text || !self.same_place(prior, target) {
                return None;
            }
        } else if target.confidence < CONFIDENT {
            return None;
        }
        // Even a stationary occurrence inside body text isn't a button. Look
        // for a neighbouring control on a stable navigation strip, or the
        // aligned page counter already checked by target().
        let peer = self.lines.iter().any(|l| {
            let distance = center(l).y.abs_diff(center(target).y);
            !std::ptr::eq(l, target)
                && aligned(l, target)
                && distance <= self.size.height / 4
                && old.anchor(l)
                && (Turn::label(&l.text).is_some() || super::command::known_view(&l.text))
        });
        (peer || repeated && step.turn().is_some()).then_some(target)
    }

    pub fn propose(
        &self,
        step: &Step,
        old: &Self,
        amount: u32,
        progress: Progress,
    ) -> Option<Reply> {
        let (action, intent, text) = match step {
            Step::Scroll(direction) => {
                let point = match progress {
                    Progress::Scrolled(p) => p,
                    Progress::Navigated => self.reading_point()?,
                };
                (
                    Action::Scroll {
                        at: Some(point),
                        direction: *direction,
                        amount,
                    },
                    "scroll",
                    "",
                )
            }
            Step::Click(_) | Step::Page(_) => {
                let target = self.control(old, step)?;
                (
                    Action::Click {
                        at: Some(center(target)),
                        button: MouseButton::Left,
                        count: 1,
                        modifiers: vec![],
                    },
                    "navigate",
                    target.text.as_str(),
                )
            }
        };
        // Use the ordinary one-action validator even for locally derived inputs.
        let raw = serde_json::json!({"action": action, "intent": intent, "text": text});
        Reply::parse(&raw.to_string(), self.size, false).ok()
    }

    fn same_header(&self, new: &Self) -> bool {
        let mut top = self
            .headings()
            .filter(|l| center(l).y < (self.size.height / 8) as i32)
            .peekable();
        // Body rows can briefly pass through the title band. They need not
        // stay put if an independent document anchor is still present.
        top.peek().is_none() || top.any(|l| self.clear(l, 0) && new.anchor(l))
    }

    fn scrolled(&self, dir: ScrollDirection, new: &Self) -> Option<Point> {
        // Two distinct body rows must translate together in the requested
        // direction. A spinner, header clock, cursor or highlight cannot do so.
        let mut first: Option<(&Line, i32)> = None;
        let mut moved = None;
        for old in self.lines.iter().filter(|l| self.body(l)) {
            if self.lines.iter().filter(|l| l.text == old.text).count() != 1 {
                continue;
            }
            let mut matches = new.lines.iter().filter(|l| l.text == old.text);
            let Some(row) = matches.next() else { continue };
            if matches.next().is_some()
                || !new.body(row)
                || old.x.abs_diff(row.x) > 5
                || old.h.abs_diff(row.h) > 4
                || old.w.abs_diff(row.w) > 8
            {
                continue;
            }
            let dy = center(row).y - center(old).y;
            if dy.unsigned_abs() < (old.h / 2).max(6) {
                continue;
            }
            if !self.clear(old, 0) || !new.clear(row, 0) {
                return None;
            }
            if !matches!(
                (dir, dy.signum()),
                (ScrollDirection::Down, -1) | (ScrollDirection::Up, 1)
            ) {
                return None;
            }
            if let Some((other, offset)) = first {
                if dy.abs_diff(offset) > 5 || old.x >= other.x + other.w || other.x >= old.x + old.w
                {
                    return None;
                }
                // The next wheel event, if any, belongs to this moving
                // column, not a stationary pane nearer the screen centre.
                if old.y.abs_diff(other.y) > old.h {
                    let p = center(row);
                    let middle = self.size.height as i32 / 2;
                    if moved
                        .is_none_or(|prior: Point| p.y.abs_diff(middle) < prior.y.abs_diff(middle))
                    {
                        moved = Some(p);
                    }
                }
            } else {
                first = Some((old, dy));
            }
        }
        moved
    }

    fn changed_rows<'a>(&'a self, other: &'a Self) -> impl Iterator<Item = &'a Line> {
        // Two updating counters still have the same words. Don't count
        // digits, a cursor or punctuation as a replacement of body text.
        fn letters(text: &str) -> impl Iterator<Item = char> + '_ {
            text.chars().filter(|c| c.is_alphabetic())
        }
        self.lines.iter().filter(move |l| {
            self.body(l)
                && self.clear(l, 0)
                && !super::command::known_view(&l.text)
                && !other
                    .lines
                    .iter()
                    .any(|old| letters(&old.text).eq(letters(&l.text)))
        })
    }

    pub fn progress(&self, step: &Step, new: &Self) -> Option<Progress> {
        if !self.same_header(new) {
            return None;
        }
        if let Step::Scroll(dir) = step {
            return self.scrolled(*dir, new).map(Progress::Scrolled);
        }
        if let Some(turn) = step.turn() {
            let (before, a) = self.page()?;
            let (after, b) = new.page()?;
            return (self.same_place(a, b)
                && before.labelled == after.labelled
                && before.total == after.total
                && self.same_document(new)
                && before.destination(turn) == Some(after.number))
            .then_some(Progress::Navigated);
        }
        let Step::Click(name) = step else { return None };
        if !new
            .lines
            .iter()
            .any(|l| self.anchor(l) && !step.matches_label(&l.text))
        {
            return None;
        }
        let mut removed = self.changed_rows(new);
        let mut added = new.changed_rows(self);
        let (old, current) = (removed.next()?, added.next()?);
        // Require a new destination-specific heading, or replacement of
        // multiple separate rows. Merely moving or highlighting a tab fails.
        (current.text.starts_with(name)
            || removed.any(|l| l.y.abs_diff(old.y) > old.h)
                && added.any(|l| l.y.abs_diff(current.y) > current.h))
        .then_some(Progress::Navigated)
    }
}
