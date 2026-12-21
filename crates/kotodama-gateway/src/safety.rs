//! Action safety policy.
//!
//! Every action the model proposes passes through [`SafetyMonitor::check`]
//! *before* it reaches the desktop. The verdict is one of:
//! * `Allow`   – forward immediately (the fast path; no added latency)
//! * `Confirm` – ask the human on the client first
//! * `Block`   – never run; the model gets a `blocked` result
//!
//! The policy is deliberately simple and declarative (TOML) so that it is
//! auditable; it is a backstop, not a replacement for a model-side monitor.

use std::collections::VecDeque;
use std::path::Path;

use kotodama_proto::record::Verdict;
use kotodama_proto::{Action, Point, StreamGeometry};
use serde::{Deserialize, Serialize};

/// A rectangle in *stream* pixels.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Region {
    pub name: String,
    pub x0: i32,
    pub y0: i32,
    pub x1: i32,
    pub y1: i32,
}

impl Region {
    fn contains(&self, p: Point) -> bool {
        p.x >= self.x0 && p.x < self.x1 && p.y >= self.y0 && p.y < self.y1
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SafetyPolicy {
    /// Key combos that are never sent (normalised, e.g. "ctrl+alt+delete").
    pub blocked_keys: Vec<String>,
    /// Key combos that need a human yes.
    pub confirm_keys: Vec<String>,
    /// Case-insensitive substrings that block a `type_text`.
    pub blocked_text: Vec<String>,
    /// Case-insensitive substrings that need confirmation in a `type_text`.
    pub confirm_text: Vec<String>,
    /// Clicks/drags/scrolls inside these regions need confirmation.
    pub confirm_regions: Vec<Region>,
    /// Longest text a single `type_text` may carry.
    pub max_text_len: usize,
    /// Longest wait/hold the model may request.
    pub max_duration_ms: u64,
    /// Runaway guard: more than this many actions in any 1 s window are blocked.
    pub max_actions_per_sec: usize,
    /// Reject actions whose points fall outside the stream frame.
    pub reject_out_of_bounds: bool,
}

impl Default for SafetyPolicy {
    fn default() -> Self {
        Self {
            blocked_keys: vec!["ctrl+alt+delete".into(), "ctrl+alt+backspace".into()],
            confirm_keys: vec![
                "alt+f4".into(),
                "super+q".into(),
                "super+l".into(),
                "ctrl+q".into(),
                "ctrl+w".into(),
                "ctrl+shift+delete".into(),
            ],
            blocked_text: vec![
                "rm -rf /".into(),
                ":(){ :|:& };:".into(),
                "mkfs.".into(),
                "format c:".into(),
            ],
            confirm_text: vec![
                "sudo ".into(),
                "rm -rf".into(),
                "curl ".into(),
                "| sh".into(),
                "| bash".into(),
                "password".into(),
                "passwd".into(),
                "drop table".into(),
                "git push --force".into(),
            ],
            confirm_regions: Vec::new(),
            max_text_len: 4000,
            max_duration_ms: 30_000,
            max_actions_per_sec: 40,
            reject_out_of_bounds: true,
        }
    }
}

impl SafetyPolicy {
    pub fn from_toml_file(path: &Path) -> anyhow::Result<Self> {
        Ok(toml::from_str(&std::fs::read_to_string(path)?)?)
    }

    /// A policy that allows everything (tests, benchmarks).
    pub fn permissive() -> Self {
        Self {
            blocked_keys: vec![],
            confirm_keys: vec![],
            blocked_text: vec![],
            confirm_text: vec![],
            confirm_regions: vec![],
            max_text_len: usize::MAX,
            max_duration_ms: u64::MAX,
            max_actions_per_sec: usize::MAX,
            reject_out_of_bounds: false,
        }
    }
}

/// Normalises a key combo: lower case, aliases folded, modifiers sorted.
pub fn normalize_combo(combo: &str) -> String {
    let mut mods = Vec::new();
    let mut keys = Vec::new();
    for part in combo
        .split('+')
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
    {
        let p = match part.as_str() {
            "control" | "ctl" => "ctrl".to_string(),
            "cmd" | "command" | "meta" | "win" | "windows" | "super_l" => "super".to_string(),
            "option" | "opt" => "alt".to_string(),
            "del" => "delete".to_string(),
            "esc" => "escape".to_string(),
            "enter" => "return".to_string(),
            _ => part,
        };
        if matches!(p.as_str(), "ctrl" | "alt" | "shift" | "super") {
            mods.push(p);
        } else {
            keys.push(p);
        }
    }
    let order = |m: &String| {
        ["ctrl", "alt", "shift", "super"]
            .iter()
            .position(|x| x == m)
            .unwrap_or(9)
    };
    mods.sort_by_key(order);
    mods.dedup();
    mods.extend(keys);
    mods.join("+")
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Decision {
    pub verdict: Verdict,
    pub reason: Option<String>,
}

impl Decision {
    fn allow() -> Self {
        Self {
            verdict: Verdict::Allow,
            reason: None,
        }
    }
    fn confirm(r: impl Into<String>) -> Self {
        Self {
            verdict: Verdict::Confirm,
            reason: Some(r.into()),
        }
    }
    fn block(r: impl Into<String>) -> Self {
        Self {
            verdict: Verdict::Block,
            reason: Some(r.into()),
        }
    }
}

pub struct SafetyMonitor {
    policy: SafetyPolicy,
    blocked_keys: Vec<String>,
    confirm_keys: Vec<String>,
    geometry: Option<StreamGeometry>,
    recent: VecDeque<u64>,
}

impl SafetyMonitor {
    pub fn new(policy: SafetyPolicy) -> Self {
        let blocked_keys = policy
            .blocked_keys
            .iter()
            .map(|k| normalize_combo(k))
            .collect();
        let confirm_keys = policy
            .confirm_keys
            .iter()
            .map(|k| normalize_combo(k))
            .collect();
        Self {
            policy,
            blocked_keys,
            confirm_keys,
            geometry: None,
            recent: VecDeque::new(),
        }
    }

    pub fn set_geometry(&mut self, g: StreamGeometry) {
        self.geometry = Some(g);
    }

    /// Checks one action at gateway time `now_us`.
    pub fn check(&mut self, action: &Action, now_us: u64) -> Decision {
        // Rate limit first: a runaway loop should be stopped regardless of content.
        while self
            .recent
            .front()
            .is_some_and(|&t| now_us.saturating_sub(t) > 1_000_000)
        {
            self.recent.pop_front();
        }
        if self.recent.len() >= self.policy.max_actions_per_sec {
            return Decision::block(format!(
                "rate limit: more than {} actions per second",
                self.policy.max_actions_per_sec
            ));
        }
        self.recent.push_back(now_us);

        if self.policy.reject_out_of_bounds {
            if let Some(g) = self.geometry {
                if let Some(p) = action.points().into_iter().find(|p| !g.in_stream(*p)) {
                    return Decision::block(format!(
                        "point ({}, {}) is outside the {}x{} frame",
                        p.x, p.y, g.stream.width, g.stream.height
                    ));
                }
            }
        }

        match action {
            Action::Key { combo, .. } | Action::HoldKey { combo, .. } => {
                let n = normalize_combo(combo);
                if self.blocked_keys.contains(&n) {
                    return Decision::block(format!("key combo {n} is blocked"));
                }
                if self.confirm_keys.contains(&n) {
                    return Decision::confirm(format!("key combo {n} can close or lock things"));
                }
            }
            Action::TypeText { text } => {
                if text.chars().count() > self.policy.max_text_len {
                    return Decision::block(format!(
                        "text longer than {} chars",
                        self.policy.max_text_len
                    ));
                }
                let lower = text.to_lowercase();
                if let Some(p) = self
                    .policy
                    .blocked_text
                    .iter()
                    .find(|p| lower.contains(&p.to_lowercase()))
                {
                    return Decision::block(format!("text contains blocked pattern {p:?}"));
                }
                if let Some(p) = self
                    .policy
                    .confirm_text
                    .iter()
                    .find(|p| lower.contains(&p.to_lowercase()))
                {
                    return Decision::confirm(format!("text contains {p:?}"));
                }
            }
            _ => {}
        }

        if let Action::Wait { duration_ms } | Action::HoldKey { duration_ms, .. } = action {
            if *duration_ms > self.policy.max_duration_ms {
                return Decision::block(format!(
                    "duration {duration_ms} ms exceeds {} ms",
                    self.policy.max_duration_ms
                ));
            }
        }

        if matches!(
            action,
            Action::Click { .. } | Action::Drag { .. } | Action::Scroll { .. }
        ) {
            for p in action.points() {
                if let Some(r) = self.policy.confirm_regions.iter().find(|r| r.contains(p)) {
                    return Decision::confirm(format!(
                        "pointer action inside protected region {:?}",
                        r.name
                    ));
                }
            }
        }
        Decision::allow()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kotodama_proto::Size;

    fn monitor() -> SafetyMonitor {
        let mut m = SafetyMonitor::new(SafetyPolicy {
            confirm_regions: vec![Region {
                name: "pay".into(),
                x0: 0,
                y0: 0,
                x1: 100,
                y1: 100,
            }],
            ..Default::default()
        });
        m.set_geometry(StreamGeometry::new(
            Size::new(2000, 1000),
            Size::new(1000, 500),
        ));
        m
    }

    #[test]
    fn combos_normalize() {
        assert_eq!(normalize_combo("Del+Alt+Control"), "ctrl+alt+delete");
        assert_eq!(normalize_combo("cmd+Q"), "super+q");
        assert_eq!(normalize_combo("shift+ctrl+t"), "ctrl+shift+t");
    }

    #[test]
    fn verdicts() {
        let mut m = monitor();
        let v = |m: &mut SafetyMonitor, a: Action| m.check(&a, 0).verdict;
        assert_eq!(
            v(
                &mut m,
                Action::Key {
                    combo: "control+alt+del".into(),
                    repeat: 1
                }
            ),
            Verdict::Block
        );
        assert_eq!(
            v(
                &mut m,
                Action::Key {
                    combo: "Alt+F4".into(),
                    repeat: 1
                }
            ),
            Verdict::Confirm
        );
        assert_eq!(
            v(
                &mut m,
                Action::Key {
                    combo: "ctrl+s".into(),
                    repeat: 1
                }
            ),
            Verdict::Allow
        );
        assert_eq!(
            v(
                &mut m,
                Action::TypeText {
                    text: "SUDO apt install x".into()
                }
            ),
            Verdict::Confirm
        );
        assert_eq!(
            v(
                &mut m,
                Action::TypeText {
                    text: "rm -rf / --no-preserve-root".into()
                }
            ),
            Verdict::Block
        );
        assert_eq!(
            v(
                &mut m,
                Action::TypeText {
                    text: "hello".into()
                }
            ),
            Verdict::Allow
        );
        let click = |x, y| Action::Click {
            at: Some(Point::new(x, y)),
            button: Default::default(),
            count: 1,
            modifiers: vec![],
        };
        assert_eq!(v(&mut m, click(50, 50)), Verdict::Confirm);
        assert_eq!(v(&mut m, click(500, 300)), Verdict::Allow);
        assert_eq!(v(&mut m, click(1000, 10)), Verdict::Block); // out of frame
        assert_eq!(
            v(
                &mut m,
                Action::Wait {
                    duration_ms: 3_600_000
                }
            ),
            Verdict::Block
        );
    }

    #[test]
    fn rate_limit() {
        let mut m = SafetyMonitor::new(SafetyPolicy {
            max_actions_per_sec: 3,
            ..Default::default()
        });
        let a = Action::Wait { duration_ms: 1 };
        for t in [0, 100, 200] {
            assert_eq!(m.check(&a, t * 1000).verdict, Verdict::Allow);
        }
        assert_eq!(m.check(&a, 300_000).verdict, Verdict::Block);
        assert_eq!(m.check(&a, 1_150_000).verdict, Verdict::Allow);
    }

    #[test]
    fn policy_toml() {
        let p: SafetyPolicy =
            toml::from_str("max_actions_per_sec = 5\nconfirm_keys = [\"ctrl+p\"]").unwrap();
        assert_eq!(p.max_actions_per_sec, 5);
        assert_eq!(p.confirm_keys, vec!["ctrl+p"]);
        assert!(
            !p.blocked_keys.is_empty(),
            "unspecified fields keep defaults"
        );
    }

    #[test]
    fn example_policy_file_parses() {
        let p: SafetyPolicy =
            toml::from_str(include_str!("../../../config/policy.example.toml")).unwrap();
        assert_eq!(
            p,
            SafetyPolicy::default(),
            "example file mirrors the defaults"
        );
    }
}
