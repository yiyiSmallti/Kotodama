use std::collections::VecDeque;

use kotodama_proto::{Action, ActionStatus};
use serde::Deserialize;

use crate::{Event, Permission};

const HISTORY: usize = 500;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Mode {
    #[default]
    DryRun,
    Live,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Status {
    #[default]
    NotRunning,
    Starting,
    Idle,
    Working,
    WaitingForConfirmation,
    Failed,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Confirmation {
    pub action_id: String,
    pub action: Action,
    pub reason: String,
    pub question: String,
    pub yes: String,
    pub no: String,
}

#[derive(Clone, Debug, Deserialize, PartialEq)]
pub struct ToolConfirmation {
    pub number: u64,
    pub name: String,
    pub args: serde_json::Value,
    pub root: String,
    pub timeout_s: u64,
}

// The workspace tool messages aren't in kotodama-proto::app yet.
#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(crate) enum ToolEvent {
    ToolConfirm(ToolConfirmation),
    ToolSettled { number: u64 },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Speaker {
    User,
    Model,
}

#[derive(Clone, Debug)]
pub struct Line {
    pub speaker: Speaker,
    pub text: String,
    pub is_final: bool,
}

#[derive(Clone, Debug)]
pub struct ActionEntry {
    pub action_id: String,
    pub action: Action,
    pub status: Option<ActionStatus>,
    pub error: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Permissions {
    pub screen: Option<bool>,
    pub accessibility: Option<bool>,
    pub microphone: Option<bool>,
}

#[derive(Clone, Debug, Default)]
pub struct State {
    phase: Status,
    pub mode: Mode,
    pub retry: usize,
    pub session_id: Option<String>,
    pub error: Option<String>,
    pub permissions: Permissions,
    pub mic_available: bool,
    pub mic_on: bool,
    pub speaking: bool,
    pub confirmations: Vec<Confirmation>,
    pub tools: Vec<ToolConfirmation>,
    /// Say commands written to the client. Unlike the transcript, this
    /// survives restarts and cannot be advanced by speech recognition.
    pub sent: u64,
    pub conversation: VecDeque<Line>,
    pub actions: VecDeque<ActionEntry>,
    pub logs: VecDeque<String>,
}

fn push<T>(history: &mut VecDeque<T>, item: T) {
    if history.len() == HISTORY {
        history.pop_front();
    }
    history.push_back(item);
}

impl State {
    pub fn status(&self) -> Status {
        if self.confirmations.is_empty() && self.tools.is_empty() {
            self.phase
        } else {
            Status::WaitingForConfirmation
        }
    }

    pub(crate) fn starting(&mut self, requested: Mode, retry: usize) -> Mode {
        let mode = if retry == 0 { requested } else { Mode::DryRun };
        if retry == 0 {
            self.conversation.clear();
            self.actions.clear();
        }
        self.end(None);
        *self = Self {
            phase: Status::Starting,
            mode,
            retry,
            sent: self.sent,
            conversation: std::mem::take(&mut self.conversation),
            actions: std::mem::take(&mut self.actions),
            logs: std::mem::take(&mut self.logs),
            ..Self::default()
        };
        mode
    }

    pub(crate) fn end(&mut self, error: Option<String>) {
        self.phase = if let Some(message) = &error {
            self.log(message.clone());
            Status::Failed
        } else {
            Status::NotRunning
        };
        self.error = error;
        self.session_id = None;
        self.mic_available = false;
        self.mic_on = false;
        self.speaking = false;
        self.confirmations.clear();
        self.tools.clear();
        // Nobody will finish these any more.
        for line in &mut self.conversation {
            line.is_final = true;
        }
    }

    pub(crate) fn log(&mut self, line: String) {
        push(&mut self.logs, line);
    }

    pub(crate) fn said(&mut self, text: String) {
        self.sent += 1;
        push(
            &mut self.conversation,
            Line {
                speaker: Speaker::User,
                text,
                is_final: true,
            },
        );
    }

    fn words(&mut self, speaker: Speaker, text: String, is_final: bool) {
        let line = Line {
            speaker,
            text,
            is_final,
        };
        if let Some(partial) = self
            .conversation
            .iter_mut()
            .rev()
            .find(|l| l.speaker == speaker && !l.is_final)
        {
            *partial = line;
        } else {
            push(&mut self.conversation, line);
        }
    }

    pub(crate) fn tool(&mut self, event: ToolEvent) {
        match event {
            ToolEvent::ToolConfirm(tool) => {
                self.tools.retain(|t| t.number != tool.number);
                self.tools.push(tool);
            }
            ToolEvent::ToolSettled { number } => self.tools.retain(|t| t.number != number),
        }
    }

    pub(crate) fn event(&mut self, event: Event) {
        match event {
            Event::Connected { session_id } => {
                self.session_id = Some(session_id);
                self.phase = Status::Idle;
            }
            Event::Working { on } => {
                self.phase = if on { Status::Working } else { Status::Idle };
            }
            Event::UserText { text, is_final } => self.words(Speaker::User, text, is_final),
            Event::ModelText { text, is_final } => self.words(Speaker::Model, text, is_final),
            Event::Confirm {
                action_id,
                action,
                reason,
                question,
                yes,
                no,
            } => {
                self.confirmations.retain(|q| q.action_id != action_id);
                self.confirmations.push(Confirmation {
                    action_id,
                    action,
                    reason,
                    question,
                    yes,
                    no,
                });
            }
            Event::Settled { action_id } => self.confirmations.retain(|q| q.action_id != action_id),
            Event::Action { action_id, action } => push(
                &mut self.actions,
                ActionEntry {
                    action_id,
                    action,
                    status: None,
                    error: None,
                },
            ),
            Event::ActionResult {
                action_id,
                status,
                error,
            } => {
                if let Some(a) = self
                    .actions
                    .iter_mut()
                    .rev()
                    .find(|a| a.action_id == action_id)
                {
                    a.status = Some(status);
                    a.error = error;
                }
            }
            Event::Mic { available, on } => {
                self.mic_available = available;
                self.mic_on = on;
            }
            Event::Hearing { speaking } => self.speaking = speaking,
            Event::Permission { name, granted } => match name {
                Permission::Screen => self.permissions.screen = Some(granted),
                Permission::Accessibility => self.permissions.accessibility = Some(granted),
                Permission::Microphone => self.permissions.microphone = Some(granted),
            },
            Event::Stopped { by } => self.log(format!("stopped by {by:?}")),
            Event::EscapeOnce => self.log("Press Esc again to stop".into()),
            Event::Cancelled { reason } => self.log(format!("cancelled: {reason}")),
            Event::Escalated { reason } => self.log(format!("escalated: {reason}")),
            Event::Error { message } | Event::ModelFailed { message } => {
                self.error = Some(message.clone());
                self.log(message);
            }
            Event::Ended { error } => self.end(error),
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event(state: &mut State, json: &str) {
        state.event(serde_json::from_str(json).unwrap());
    }

    fn question(id: &str) -> Event {
        Event::Confirm {
            action_id: id.into(),
            action: Action::Wait { duration_ms: 1 },
            reason: "why".into(),
            question: "Proceed?".into(),
            yes: "Yes".into(),
            no: "No".into(),
        }
    }

    const TOOL: &str = r#"{"type":"tool_confirm","number":7,"name":"write","args":{"path":"a"},"root":"dir","timeout_s":30}"#;

    #[test]
    fn a_retry_keeps_what_was_said() {
        let mut s = State::default();
        s.starting(Mode::Live, 0);
        s.said("hi".into());
        s.words(Speaker::Model, "hal".into(), false);
        assert_eq!(s.starting(Mode::Live, 1), Mode::DryRun);
        s.words(Speaker::Model, "again".into(), true);
        let texts: Vec<_> = s.conversation.iter().map(|l| l.text.as_str()).collect();
        assert_eq!(texts, ["hi", "hal", "again"]);
        s.starting(Mode::DryRun, 0);
        assert!(s.conversation.is_empty());
        assert_eq!(s.sent, 1);
    }

    #[test]
    fn a_nonfatal_error_is_visible_without_ending_the_session() {
        let mut s = State::default();
        event(&mut s, r#"{"type":"connected","session_id":"s"}"#);
        event(&mut s, r#"{"type":"error","message":"busy"}"#);
        assert_eq!(s.status(), Status::Idle);
        assert_eq!(s.error.as_deref(), Some("busy"));
        assert_eq!(s.logs.back().unwrap(), "busy");
    }

    #[test]
    fn questions_cover_work_until_each_is_settled() {
        let mut s = State::default();
        assert_eq!(s.status(), Status::NotRunning);
        s.starting(Mode::Live, 0);
        assert_eq!(s.status(), Status::Starting);
        assert_eq!(s.mode, Mode::Live);
        event(&mut s, r#"{"type":"connected","session_id":"s"}"#);
        assert_eq!(s.status(), Status::Idle);
        s.event(Event::Working { on: true });
        s.event(question("a"));
        s.event(question("b"));
        s.said("y".into());
        assert_eq!(s.confirmations.len(), 2);
        assert_eq!(s.status(), Status::WaitingForConfirmation);
        event(&mut s, r#"{"type":"settled","action_id":"a"}"#);
        assert_eq!(s.confirmations[0].action_id, "b");
        s.tool(serde_json::from_str(TOOL).unwrap());
        event(&mut s, r#"{"type":"settled","action_id":"b"}"#);
        assert!(s.confirmations.is_empty());
        assert_eq!(s.tools[0].args["path"], "a");
        assert_eq!(s.status(), Status::WaitingForConfirmation);
        s.tool(serde_json::from_str(r#"{"type":"tool_settled","number":7}"#).unwrap());
        assert_eq!(s.status(), Status::Working);
        s.event(Event::Working { on: false });
        assert_eq!(s.status(), Status::Idle);
        s.event(question("c"));
        s.tool(serde_json::from_str(TOOL).unwrap());
        event(&mut s, r#"{"type":"ended","error":"gone"}"#);
        assert_eq!(s.status(), Status::Failed);
        assert_eq!(s.logs.back().unwrap(), "gone");
        assert!(s.confirmations.is_empty() && s.tools.is_empty());
        assert_eq!(s.error.as_deref(), Some("gone"));
        assert_eq!(s.starting(Mode::Live, 1), Mode::DryRun);
        assert!(s.error.is_none());
        assert_eq!(s.mode, Mode::DryRun);
    }

    #[test]
    fn transcript_and_devices() {
        let mut s = State::default();
        for line in [
            r#"{"type":"user_text","text":"a","final":false}"#,
            r#"{"type":"model_text","text":"x","final":false}"#,
            r#"{"type":"user_text","text":"ab","final":true}"#,
            r#"{"type":"model_text","text":"xy","final":false}"#,
            r#"{"type":"model_text","text":"xyz","final":true}"#,
            r#"{"type":"model_text","text":"more","final":true}"#,
            r#"{"type":"mic","available":true,"on":true}"#,
            r#"{"type":"hearing","speaking":true}"#,
            r#"{"type":"permission","name":"accessibility","granted":false}"#,
        ] {
            event(&mut s, line);
        }
        let words: Vec<_> = s.conversation.iter().map(|l| l.text.as_str()).collect();
        assert_eq!(words, ["ab", "xyz", "more"]);
        assert_eq!(s.sent, 0);
        assert!(s.conversation.iter().all(|l| l.is_final));
        assert_eq!(s.permissions.accessibility, Some(false));
        assert_eq!(s.permissions.microphone, None);
        assert!(s.mic_available && s.mic_on && s.speaking);
        s.end(None);
        assert!(!s.mic_available && !s.mic_on && !s.speaking);
    }

    #[test]
    fn history_keeps_the_last_actions_and_their_own_results() {
        let mut s = State::default();
        for i in 0..=HISTORY {
            s.said(i.to_string());
            s.log(i.to_string());
            s.event(Event::Action {
                action_id: i.to_string(),
                action: Action::Wait { duration_ms: 1 },
            });
        }
        event(
            &mut s,
            r#"{"type":"action_result","action_id":"1","status":"failed","error":"busy"}"#,
        );
        assert_eq!(s.actions.len(), HISTORY);
        assert_eq!(s.actions[0].action_id, "1");
        assert_eq!(s.actions[0].status, Some(ActionStatus::Failed));
        assert_eq!(s.actions[0].error.as_deref(), Some("busy"));
        assert!(s.actions[1].status.is_none());
        assert_eq!(s.logs[0], "1");
        assert_eq!(s.conversation[0].text, "1");
    }
}
