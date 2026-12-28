//! An in-memory note for an explicit, one-time restart. Capture only after
//! the direct gateway has paused the task, before ending the old session.
//! Show the note first. Take it out of the UI only on explicit continuation.
//! This module neither sends a command nor restores a session or an approval.

use crate::{Mode, Speaker, State};
use kotodama_proto::{app::TaskNote, ActionStatus};

// Only whole requests handled as controls by the gateway. A mode switch,
// pause or resume may keep the retry shortcut but needs its own task stamp.
pub(crate) fn preserves_note(text: &str) -> bool {
    kotodama_proto::clear_annotations_request(text)
        || kotodama_proto::captions::parse(text).is_some()
        || matches!(
            text.trim(),
            "/speed fast" | "/speed balanced" | "/speed thorough"
        )
}

/// Deliberately neither Clone nor serializable. No audio, session ID,
/// action payload, model output or review data crosses the session boundary.
#[derive(Debug, PartialEq, Eq)]
pub struct Handoff {
    goal: String,
    corrections: Vec<String>,
    executed_steps: u64,
}

impl Handoff {
    pub fn goal(&self) -> &str {
        &self.goal
    }

    pub fn corrections(&self) -> &[String] {
        &self.corrections
    }

    /// Successful executor receipts, including navigation. Never an item count.
    pub fn executed_steps(&self) -> u64 {
        self.executed_steps
    }

    /// The app receives execution receipts but no proof of the resulting UI.
    /// An unknown *execution* outcome disqualifies the entire note instead.
    pub const fn needs_verification(&self) -> bool {
        true
    }

    pub fn summary(&self) -> String {
        let mut text = format!("原目标：{}", self.goal);
        for correction in &self.corrections {
            text.push_str("\n修正：");
            text.push_str(correction);
        }
        text.push_str(&format!(
            "\n已执行 {} 步，结果未核实。步数可能包含翻页，不代表完成项数。\n\
             先读取新画面，核对是否仍是同一任务。已完成或结果不明的操作不要重做。",
            self.executed_steps
        ));
        text
    }

    /// Consume the reviewed note to form a new *user request*, never a retry
    /// control or a replay of the previous session's actions.
    pub fn into_request(self) -> String {
        format!(
            "请继续以下本地任务，修正优先，保留其余约束。\n{}\n\
             根据新画面重新判断，只做能核实尚未完成的部分。\
             无法核实时停下询问。旧会话的许可不沿用。",
            self.summary()
        )
    }
}

// The gateway identifies the exact user messages in its paused dialogue.
// A generic error, a draft, a matching title, free-form model text or an
// older session cannot stand in for the pause and its receipt count.
pub fn capture(state: &State) -> Option<Handoff> {
    let note = state.paused_note.as_ref()?;
    if state.mode != Mode::Live
        || state.sent != state.confirmed_sent
        || state.actions.iter().any(|a| a.status.is_none())
        || !state.handoff_ready()
        || state.retry != 0
        || !state.direct
        || state.teaching
        || !(1..=4).contains(&note.lines.len())
        || note.done == 0
        || u64::from(note.done) > state.input_steps
        || state
            .actions
            .back()
            .is_none_or(|a| a.status != Some(ActionStatus::Done) || a.error.is_some())
    {
        return None;
    }
    let mut history = state
        .conversation
        .iter()
        .skip(state.closed_lines())
        .rev()
        .filter(|l| l.speaker == Speaker::User && l.is_final);
    let mut corrections = Vec::new();
    for &id in note.lines.iter().rev() {
        let line = history.find(|l| TaskNote::index(&l.text) == id)?;
        let text = line.text.trim();
        // A later caption command must not supply a missing user line.
        if text.is_empty()
            || text.len() > 768
            || text.chars().any(char::is_control)
            || text.contains(['@', '/', '\\'])
            || preserves_note(text)
        {
            return None;
        }
        corrections.push(text.to_owned());
    }
    let goal = corrections.pop()?;
    corrections.reverse();
    Some(Handoff {
        goal,
        corrections,
        executed_steps: u64::from(note.done),
    })
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::Event;
    use kotodama_proto::{Action, MouseButton, Point};

    const GOAL: &str = "请帮我逐页勾选所有横版照片，竖版的都不要选，选完保存为本地草稿。";

    fn connected() -> State {
        let mut s = State::default();
        s.starting(Mode::Live, 0);
        s.direct = true;
        s.client_version = Some(env!("CARGO_PKG_VERSION").into());
        s.gateway_version = s.client_version.clone();
        s.event(Event::Connected {
            session_id: "old-session".into(),
        });
        s
    }

    fn submit(s: &mut State, text: &str) {
        let receipt = s.sent + 1;
        s.submitted(receipt, text.into());
        s.event(Event::TextAccepted { receipt });
    }

    fn click() -> Action {
        Action::Click {
            at: Some(Point::new(987, 654)),
            button: MouseButton::Left,
            count: 1,
            modifiers: vec![],
        }
    }

    fn done(s: &mut State, id: &str, action: Action) {
        s.event(Event::Action {
            action_id: id.into(),
            action,
        });
        s.event(Event::ActionResult {
            action_id: id.into(),
            status: ActionStatus::Done,
            error: None,
        });
    }

    fn note(s: &mut State, lines: &[&str], done: u32) {
        s.event(Event::PausedTask {
            message: format!("{}检查画面后继续。", kotodama_proto::DIRECT_TASK_PAUSED),
            note: TaskNote {
                lines: lines.iter().map(|v| TaskNote::index(v)).collect(),
                done,
            },
        });
        s.event(Event::TurnDone);
    }

    pub(crate) fn paused() -> State {
        let mut s = connected();
        submit(&mut s, GOAL);
        done(&mut s, "direct-1", click());
        note(&mut s, &[GOAL], 1);
        s
    }

    #[test]
    fn island_height_is_bounded_and_never_changes_a_paused_task() {
        let mut s = paused();
        let expected = capture(&s).unwrap();
        let stamp = s.paused_note.clone();
        let before = (s.turn, s.status(), s.sent, s.confirmed_sent, s.input_steps);
        assert_eq!(s.island_height, None);
        for (points, height) in [
            (0, None),
            (1, Some(1)),
            (96, Some(96)),
            (4097, Some(96)),
            (4096, Some(4096)),
            (u32::MAX, Some(4096)),
        ] {
            s.event(Event::IslandHeight { points });
            assert_eq!(s.island_height, height);
            assert_eq!(s.paused_note, stamp);
            assert_eq!(capture(&s).unwrap(), expected);
            assert_eq!(
                (s.turn, s.status(), s.sent, s.confirmed_sent, s.input_steps),
                before
            );
        }
        let mut retry = s.clone();
        retry.starting(Mode::Live, 1);
        assert_eq!(retry.island_height, None);
        s.end(None);
        assert_eq!(s.island_height, None);
    }

    #[test]
    fn controls_keep_the_same_note_only_after_ordered_receipts() {
        let mut s = paused();
        let expected = capture(&s).unwrap();
        for text in [
            "/clear",
            "请把标注清掉。",
            "/caption reset",
            "把字幕背景改成蓝色",
            "/speed fast",
        ] {
            let receipt = s.sent + 1;
            s.submitted(receipt, text.into());
            assert!(capture(&s).is_none());
            s.event(Event::TextAccepted {
                receipt: receipt - 1,
            });
            assert!(capture(&s).is_none());
            s.event(Event::TextAccepted { receipt });
            if !kotodama_proto::clear_annotations_request(text) {
                s.event(Event::Preferences {
                    teaching: false,
                    model_speed: kotodama_proto::ModelSpeed::Fast,
                });
                s.event(Event::ModelText {
                    text: "已更新".into(),
                    is_final: true,
                });
                s.event(Event::TurnDone);
            }
            assert_eq!((s.sent, s.confirmed_sent), (receipt, receipt));
            assert_eq!(capture(&s).unwrap(), expected, "{text}");
        }
        s.submitted(7, "/clear".into());
        s.submitted(8, "/caption reset".into());
        for receipt in [8, 7, 7] {
            s.event(Event::TextAccepted { receipt });
            assert!(capture(&s).is_none());
        }
        s.event(Event::TextAccepted { receipt: 8 });
        assert_eq!(capture(&s).unwrap(), expected);
    }

    #[test]
    fn a_control_receipt_cannot_restore_a_revoked_note() {
        let mut waiting = paused();
        waiting.submitted(2, "/clear".into());
        // Each change is transient. By the time the clear is acknowledged,
        // the ordinary retry gates would permit capturing the old task again.
        for change in [
            vec![
                Event::Action {
                    action_id: "new".into(),
                    action: click(),
                },
                Event::ActionResult {
                    action_id: "new".into(),
                    status: ActionStatus::Done,
                    error: None,
                },
            ],
            vec![Event::Working { on: true }, Event::Working { on: false }],
            vec![
                Event::Hearing { speaking: true },
                Event::Hearing { speaking: false },
            ],
            vec![
                Event::Permission {
                    name: crate::Permission::Accessibility,
                    granted: false,
                },
                Event::Permission {
                    name: crate::Permission::Accessibility,
                    granted: true,
                },
            ],
            vec![Event::Connected {
                session_id: "replacement".into(),
            }],
        ] {
            let mut s = waiting.clone();
            for event in change {
                s.event(event);
            }
            s.event(Event::TextAccepted { receipt: 2 });
            assert!(s.can_retry_task());
            assert!(capture(&s).is_none());
        }
        for text in [
            "清除标注再继续",
            "继续执行",
            "/teach",
            "/act",
            "/speed faster",
            "暂停",
        ] {
            let mut s = waiting.clone();
            s.submitted(3, text.into());
            s.event(Event::TextAccepted { receipt: 2 });
            s.event(Event::TextAccepted { receipt: 3 });
            assert!(s.paused_note.is_none(), "{text}");
        }
        waiting.stop_turn("user_stop");
        waiting.event(Event::TextAccepted { receipt: 2 });
        assert!(waiting.paused_note.is_none());
    }

    #[test]
    fn controls_cannot_repair_unverified_history_or_missing_receipts() {
        let mut s = paused();
        let text = "把字幕背景改成蓝色";
        note(&mut s, &[text], 1);
        assert!(capture(&s).is_none());
        submit(&mut s, text);
        assert!(capture(&s).is_none());
        let mut s = paused();
        s.confirmed_sent = 0;
        submit(&mut s, "/clear");
        assert!(capture(&s).is_none());
        let mut s = paused();
        s.said("/clear".into());
        submit(&mut s, "/clear");
        assert!(capture(&s).is_none());
    }

    #[test]
    fn restart_uses_confirmed_user_lines_and_counts_not_actions_answers_or_prompts() {
        let mut s = connected();
        submit(&mut s, "上一次的无关提问");
        s.event(Event::TurnDone);
        s.mic_on = true;
        s.event(Event::UserText {
            text: GOAL.into(),
            is_final: true,
        });
        for i in 0..196 {
            done(&mut s, &format!("direct-{i}"), click());
        }
        let correction = "只勾选海边的照片";
        submit(&mut s, correction);
        submit(&mut s, "顺便问一下，标题是什么？");
        s.event(Event::ModelText {
            text: "不属于任务的标题".into(),
            is_final: true,
        });
        note(&mut s, &[GOAL, correction], 196);
        let n = capture(&s).unwrap();
        assert_eq!(n.goal(), GOAL);
        assert_eq!(n.corrections(), [correction]);
        assert!(n.needs_verification());
        assert_eq!(n.executed_steps(), 196);
        let request = n.into_request();
        assert!(
            request.contains("196 步")
                && request.contains(correction)
                && request.contains("新画面")
        );
        for excluded in [
            "old-session",
            "direct-",
            "987",
            "654",
            "无关提问",
            "标题",
            "检查画面后继续",
        ] {
            assert!(!request.contains(excluded));
        }
        assert!(s.can_retry_task());
        s.stop_turn("user_stop");
        assert!(capture(&s).is_none());
    }

    #[test]
    fn unstamped_pauses_do_not_fall_back_to_inferring_a_task_from_history() {
        let mut s = paused();
        assert!(capture(&s).is_some());
        s.event(Event::Error {
            message: format!("{}请检查画面。", kotodama_proto::DIRECT_TASK_PAUSED),
        });
        assert!(capture(&s).is_none());
        note(&mut s, &["未确认的草稿"], 1);
        assert!(capture(&s).is_none());
        note(&mut s, &[GOAL], 2);
        assert!(capture(&s).is_none());
        s.submitted(2, "还没有回执".into());
        note(&mut s, &[GOAL], 1);
        assert!(capture(&s).is_none());
        s.event(Event::TextAccepted { receipt: 2 });
        assert!(capture(&s).is_none());
    }

    #[test]
    fn only_original_final_words_and_current_receipts_can_be_matched() {
        for word in ["不同的任务", "详细信息", "检查当前屏幕"] {
            let mut s = paused();
            s.event(Event::ModelText {
                text: word.into(),
                is_final: true,
            });
            note(&mut s, &[word], 1);
            assert!(capture(&s).is_none());
            s.event(Event::UserText {
                text: word.into(),
                is_final: false,
            });
            note(&mut s, &[word], 1);
            assert!(capture(&s).is_none());
        }
        for word in ["x@example.invalid", "/tmp/example", "第一行\n第二行"] {
            let mut s = paused();
            submit(&mut s, word);
            note(&mut s, &[word], 1);
            assert!(capture(&s).is_none());
        }
    }

    #[test]
    fn wrong_mode_restart_permission_change_and_pending_actions_invalidate_a_note() {
        let vetoes: [fn(&mut State); 12] = [
            |s| s.teaching = true,
            |s| s.direct = false,
            |s| s.retry = 1,
            |s| s.client_version = None,
            |s| s.gateway_version = None,
            |s| s.mode = Mode::DryRun,
            |s| s.speaking = true,
            |s| s.actions.back_mut().unwrap().status = Some(ActionStatus::Stale),
            |s| {
                s.event(Event::Action {
                    action_id: "pending".into(),
                    action: click(),
                })
            },
            |s| {
                s.starting(Mode::Live, 0);
            },
            |s| s.event(Event::Hearing { speaking: true }),
            |s| s.submitted(2, "继续".into()),
        ];
        for veto in vetoes {
            let mut s = paused();
            veto(&mut s);
            assert!(capture(&s).is_none());
        }
    }
}
