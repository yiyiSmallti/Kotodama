//! Which words stand in the island, and for how long.
//!
//! What the model says is cut into pieces of at most two lines; each stays as long as it takes to
//! read. What the person says shows the newest piece at once.

use std::collections::VecDeque;

/// Room for one piece, in widths of a Chinese character.
const ROOM: f32 = 54.0;
/// What the person said stays at least this long before an answer replaces it.
const HEARD: f64 = 0.6;
/// Rest after the last word.
const AFTER: f64 = 0.9;
/// A usage reminder expires even if the island has more important things to show.
const REMINDER: f64 = 20.0;

/// Notices can have the exact same words as a transcript. Keep their origin
/// all the way through layout so only actual speech uses subtitle colours.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Source {
    User,
    Model,
    Notice,
    /// Only the overlay can offer to resume capture after a local mute.
    MicHint,
}

/// Width of a character, measured in Chinese ones.
fn width(c: char) -> f32 {
    match c as u32 {
        0x1100..=0x115f | 0x2e80..=0xa4cf | 0xac00..=0xd7a3 | 0xf900..=0xfaff => 1.0,
        0xfe30..=0xfe6f | 0xff00..=0xff60 | 0xffe0..=0xffe6 | 0x1f300..=0x3fffd => 1.0,
        _ => 0.53,
    }
}

/// Seconds it takes to read `text`.
pub fn reading(text: &str) -> f64 {
    let s: f64 = text
        .chars()
        .map(|c| if width(c) == 1.0 { 0.15 } else { 0.065 })
        .sum();
    s.clamp(1.6, 12.0)
}

/// Cuts `text` into pieces that fit the island, after a sentence if there is one, else after a
/// comma, else between words. Text that only grows at its end keeps its earlier cuts.
pub fn pieces(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    for part in text.split('\n') {
        let mut rest = part.trim();
        while !rest.is_empty() {
            let (mut used, mut end) = (0.0, rest.len());
            // The last good place to cut, by quality: sentence, clause, word.
            let mut cuts = [None; 3];
            let mut chars = rest.char_indices().peekable();
            while let Some((i, c)) = chars.next() {
                used += width(c);
                if used > ROOM {
                    end = i;
                    break;
                }
                let next = i + c.len_utf8();
                let gap = chars.peek().is_none_or(|(_, n)| n.is_whitespace());
                let kind = match c {
                    '。' | '！' | '？' | '；' | '…' => Some(0),
                    '.' | '!' | '?' | ';' if gap => Some(0),
                    '，' | '、' | '：' | '」' | '）' => Some(1),
                    ',' | ':' if gap => Some(1),
                    ' ' => Some(2),
                    _ => None,
                };
                if let Some(k) = kind {
                    if used > ROOM * 0.4 {
                        cuts[k] = Some(next);
                    }
                }
            }
            if end < rest.len() {
                end = cuts.into_iter().flatten().next().unwrap_or(end);
            }
            out.push(rest[..end].trim().to_string());
            rest = rest[end..].trim_start();
        }
    }
    out
}

/// One thing the model says, perhaps still growing.
struct Saying {
    pieces: Vec<String>,
    done: bool,
    /// The piece on show.
    at: usize,
}

#[derive(Default)]
pub struct Words {
    /// The person's words and when they last changed.
    mine: Option<(String, f64)>,
    its: VecDeque<Saying>,
    note: Option<(String, f64)>,
    /// Latest time and token thresholds, with independent expirations.
    budget: [Option<(u8, f64)>; 2],
    /// When the piece on show appeared.
    since: Option<f64>,
    hearing: bool,
    hushed: f64,
    /// When the model's voice was last heard.
    voice: f64,
}

impl Words {
    pub fn hearing(&mut self, now: f64, on: bool) {
        self.hearing = on;
        if on {
            self.drop_its();
            self.mine = None;
            self.note = None;
        } else {
            self.hushed = now;
        }
    }

    /// Partial texts hold everything said so far.
    pub fn mine(&mut self, now: f64, text: &str) {
        // A transcript that comes after the answer has begun is old news.
        if !self.hearing && self.since.is_some_and(|s| s >= self.hushed) {
            return;
        }
        let Some(last) = pieces(text).pop() else {
            return;
        };
        self.drop_its();
        self.note = None;
        if self.mine.as_ref().is_none_or(|m| m.0 != last) {
            self.mine = Some((last, now));
        }
    }

    pub fn its(&mut self, text: &str, done: bool) {
        let p = pieces(text);
        match self.its.back_mut().filter(|s| !s.done) {
            Some(s) => {
                if !p.is_empty() {
                    s.pieces = p;
                    s.at = s.at.min(s.pieces.len() - 1);
                }
                s.done = done;
            }
            None if p.is_empty() => {}
            None => self.its.push_back(Saying {
                pieces: p,
                done,
                at: 0,
            }),
        }
    }

    /// The model will not add anything to what it said.
    pub fn done(&mut self) {
        if let Some(s) = self.its.back_mut() {
            s.done = true;
        }
    }

    pub fn note(&mut self, now: f64, text: &str, secs: f64) {
        self.note = Some((text.to_string(), now + secs));
    }

    pub fn budget_notice(&mut self, now: f64, tokens: bool, percent: u8) {
        if (1..=100).contains(&percent) {
            self.budget[usize::from(tokens)] = Some((percent, now + REMINDER));
        }
    }

    pub fn clear_budget(&mut self) {
        self.budget = [None; 2];
    }

    /// Only consulted when nothing else is on the island. A new threshold
    /// replaces the last one for that allowance instead of queueing old news.
    pub fn reminder(&self, now: f64) -> Option<String> {
        match self
            .budget
            .map(|b| b.filter(|&(_, end)| now < end).map(|(p, _)| p))
        {
            [Some(t), Some(n)] => Some(format!("时长预算已用 {t}% · Token 预算已用 {n}%")),
            [Some(t), None] => Some(format!("时长预算已用 {t}%")),
            [None, Some(n)] => Some(format!("Token 预算已用 {n}%")),
            [None, None] => None,
        }
    }

    /// Forgets everything that was said.
    pub fn clear(&mut self) {
        self.drop_its();
        self.mine = None;
        self.note = None;
    }

    pub fn streaming(&self) -> bool {
        self.its.back().is_some_and(|s| !s.done)
    }

    /// Muting discards dictation without ending an utterance or turning
    /// the page on an answer that is already playing.
    pub fn drop_mine(&mut self) {
        self.hearing = false;
        self.mine = None;
    }

    /// An interruption can arrive after the next user transcript or a
    /// local stop notice. Discard only the model's pending pages.
    pub fn drop_its(&mut self) {
        self.its.clear();
        self.since = None;
    }

    /// What stands there now, and where it came from.
    pub fn step(&mut self, now: f64, sounding: bool) -> Option<(&str, Source)> {
        if sounding {
            self.voice = now;
        }
        if self.note.as_ref().is_some_and(|n| now >= n.1) {
            self.note = None;
        }
        if let Some((text, at)) = &self.mine {
            let until = (self.hushed + 1.6).max(at + reading(text).min(5.0));
            let answered = !self.its.is_empty() && now >= at + HEARD;
            if !self.hearing && (now >= until || answered) {
                self.mine = None;
            }
        }
        if self.mine.is_none() {
            self.turn_pages(now);
        }
        if let Some((text, _)) = &self.note {
            return Some((text, Source::Notice));
        }
        if let Some((text, _)) = &self.mine {
            return Some((text, Source::User));
        }
        let s = self.its.front()?;
        Some((&s.pieces[s.at], Source::Model))
    }

    fn turn_pages(&mut self, now: f64) {
        let more = self.its.len() > 1;
        let Some(s) = self.its.front_mut() else {
            return;
        };
        let since = *self.since.get_or_insert(now);
        if now - since < reading(&s.pieces[s.at]) {
            return;
        }
        if s.at + 1 < s.pieces.len() {
            s.at += 1;
            self.since = Some(now);
        } else if s.done && more {
            self.its.pop_front();
            self.since = Some(now);
        } else if s.done
            && now - since >= reading(&s.pieces[s.at]) + AFTER
            && now - self.voice >= AFTER
        {
            self.drop_its();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn long_text_is_cut_after_a_sentence() {
        let a = "第一句话说的是发票上的开票日期，应该填在表格的第一栏里面，不要和入住日期弄混。";
        let b = "第二句话说的是金额，含税合计一千二百八十六元，小数点后面保留两位数字。";
        assert_eq!(pieces(&format!("{a}{b}")), [a, b]);
        assert_eq!(pieces("好。"), ["好。"]);
        assert_eq!(pieces("  \n "), Vec::<String>::new());
        // Without any punctuation it is cut where the room ends, and nothing gets lost.
        let long = "长".repeat(130);
        let p = pieces(&long);
        assert_eq!(p.len(), 3);
        assert_eq!(p.concat(), long);
        // English is cut between words, and not inside 1,286.00.
        let e = "Then I will put 1,286.00 into the amount field and pick travel as the category "
            .repeat(3);
        for q in pieces(&e) {
            assert!(q.chars().map(width).sum::<f32>() <= ROOM, "{q}");
            assert!(q.split(' ').all(|w| e.split(' ').any(|v| v == w)), "{q}");
        }
    }

    #[test]
    fn growing_text_keeps_its_cuts() {
        let full = "先看左边的发票，再填右边的表格。".repeat(9);
        let all = pieces(&full);
        for n in (0..=full.chars().count()).step_by(5) {
            let part: String = full.chars().take(n).collect();
            let p = pieces(&part);
            if p.len() > 1 {
                assert_eq!(p[..p.len() - 1], all[..p.len() - 1]);
            }
        }
    }

    #[test]
    fn the_newest_words_win() {
        let mut w = Words::default();
        assert_eq!(w.step(0.0, false), None);
        w.hearing(1.0, true);
        assert_eq!(w.step(1.0, false), None);
        w.mine(1.2, "把这张");
        assert_eq!(w.step(1.2, false), Some(("把这张", Source::User)));
        w.mine(2.0, "把这张发票填进去");
        w.hearing(2.1, false);
        w.its("好，", false);
        assert_eq!(w.step(2.2, false), Some(("把这张发票填进去", Source::User)));
        w.its("好，先填日期。", true);
        assert_eq!(w.step(2.7, false), Some(("好，先填日期。", Source::Model)));
        // A transcript that turns up late does not push the answer away.
        w.mine(2.8, "把这张发票填进去。");
        assert_eq!(w.step(2.9, false), Some(("好，先填日期。", Source::Model)));
        // It stays while the voice still speaks, and a moment longer.
        assert!(w.step(9.0, true).is_some());
        assert!(w.step(9.5, false).is_some());
        assert_eq!(w.step(10.0, false), None);
        // Whoever starts to talk clears the island.
        w.its("还有，", false);
        assert!(w.step(11.0, false).is_some());
        w.hearing(11.1, true);
        assert_eq!(w.step(11.1, false), None);
    }

    #[test]
    fn pages_turn_at_reading_speed() {
        let mut w = Words::default();
        let (a, b) = ("先把日期填好。".repeat(7), "再把金额填好。".repeat(5));
        w.its(&format!("{a}{b}"), false);
        w.its("完了。", true); // still the same saying: partial texts replace each other
        assert_eq!(w.step(0.0, false), Some(("完了。", Source::Model)));
        w.clear();
        w.its(&format!("{a}{b}"), true);
        w.its("完了。", true);
        let (mut t, mut seen) = (0.0, Vec::<(String, f64)>::new());
        while let Some((s, _)) = w.step(t, false) {
            if seen.last().is_none_or(|l| l.0 != s) {
                seen.push((s.to_string(), t));
            }
            t += 0.02;
        }
        assert_eq!(seen.len(), 3, "{seen:?}");
        assert_eq!(seen[2].0, "完了。");
        assert!((seen[1].1 - reading(&seen[0].0)).abs() < 0.05);
        assert!(
            (t - seen[2].1 - 2.5).abs() < 0.05,
            "1.6 s to read, 0.9 s after"
        );
    }

    #[test]
    fn usage_thresholds_expire_independently_after_twenty_seconds() {
        let mut w = Words::default();
        w.budget_notice(0.0, false, 10);
        w.budget_notice(3.0, false, 20);
        w.budget_notice(10.0, true, 30);
        w.budget_notice(15.0, true, 255);
        assert_eq!(
            w.reminder(22.99).as_deref(),
            Some("时长预算已用 20% · Token 预算已用 30%")
        );
        assert_eq!(w.reminder(23.0).as_deref(), Some("Token 预算已用 30%"));
        assert!(w.reminder(30.0).is_none());
    }

    #[test]
    fn a_note_covers_the_rest_for_a_while() {
        let mut w = Words::default();
        w.its("我在填金额。", false);
        w.note(0.0, "你来，我停手了。", 2.0);
        assert_eq!(
            w.step(1.0, false),
            Some(("你来，我停手了。", Source::Notice))
        );
        w.clear();
        assert_eq!(w.step(1.0, false), None);
    }
}
