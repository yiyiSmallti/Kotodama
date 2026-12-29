use std::collections::VecDeque;

use kotodama_proto::{Action, ActionStatus, ModelSpeed};

use crate::{Command, Event, Permission};

const HISTORY: usize = 500;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Mode {
    #[default]
    DryRun,
    Live,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Dock {
    Left,
    #[default]
    Center,
    Right,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Status {
    #[default]
    NotRunning,
    Starting,
    Idle,
    Working,
    WaitingForConfirmation,
    Paused,
    Failed,
}

/// The executor may go idle between steps. Only TurnDone ends a model turn,
/// and even that says nothing about whether the user's goal was achieved.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Turn {
    #[default]
    Ready,
    Waiting,
    Replying,
    Ended,
    /// An explicit stop disarmed the turn. Continuing a budget pause can
    /// restore the session, but it cannot restart this work.
    Stopped,
    Interrupted,
    NeedsUser,
    Failed,
}

/// The gateway owns the clock and the allowance. Zero means unlimited.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Usage {
    pub elapsed_s: u64,
    pub budget_s: u64,
    pub actions: u64,
    pub paused: bool,
}

/// Cumulative provider totals arrive separately from the session timer.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TokenUsage {
    /// Zero until the provider reports usage.
    pub tokens: u64,
    /// Zero when the session has no token limit.
    pub budget_tokens: u64,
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

#[derive(Clone, Debug, PartialEq)]
pub struct ToolConfirmation {
    pub number: u64,
    pub name: String,
    pub args: serde_json::Value,
    pub root: String,
    pub timeout_s: u64,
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
    /// Mode of the connection that issued this action. A retry can switch
    /// to dry run while retaining actions from the live connection.
    pub mode: Mode,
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
    pub turn: Turn,
    pub mode: Mode,
    pub dock: Dock,
    /// Last measured height in logical points, scoped to this helper.
    pub island_height: Option<u32>,
    pub retry: usize,
    pub client_version: Option<String>,
    pub gateway_version: Option<String>,
    pub session_id: Option<String>,
    /// Keep the last reading in history until the next session starts.
    pub usage: Option<Usage>,
    pub token_usage: Option<TokenUsage>,
    /// The original allowance added to each exhausted limit on continuation.
    pub extension_minutes: u32,
    pub extension_tokens: u64,
    pub continuing: bool,
    /// Identifies a single opportunity to continue, even across retries
    /// with the same session ID or multiple pauses in one session.
    pub(crate) resume_id: u64,
    pub(crate) resume_mic: bool,
    // Each local Stop gets one Cancel on the ordered client event pipe.
    // A new Say can be written before those echoes have reached the app.
    pending_stops: Vec<&'static str>,
    // A client-side stop can be reported after said() has recorded a
    // follow-up. Only the ordered dispatch receipt can resolve that race.
    typed_since_app_stop: bool,
    // Only the direct gateway interprets a manual pause as a task control.
    pub(crate) direct: bool,
    /// Preferences requested in this session, independent of any unsaved settings.
    pub teaching: bool,
    pub model_speed: ModelSpeed,
    pub error: Option<String>,
    pub permissions: Permissions,
    pub mic_available: bool,
    pub mic_on: bool,
    pub speaking: bool,
    /// Playback is reported by the client independently of capture.
    pub speaker_available: bool,
    pub speaker_on: bool,
    pub confirmations: Vec<Confirmation>,
    pub tools: Vec<ToolConfirmation>,
    /// Delivered drafts. With older helpers only a local write is known.
    /// Survives restarts and cannot be advanced by speech recognition.
    pub sent: u64,
    /// Last delivery confirmed by the gateway, even if a pause followed
    /// before the UI observed the change.
    pub confirmed_sent: u64,
    next_receipt: u64,
    pending_text: VecDeque<(u64, String)>,
    pub(crate) stop_before_resume: bool,
    pub conversation: VecDeque<Line>,
    pub actions: VecDeque<ActionEntry>,
    /// Dispatched actions since the latest user line, including failed and
    /// skipped steps. Independent of the bounded history and success tally.
    pub turn_actions: usize,
    // Prefixes sealed on disconnect. A missing final or receipt in that
    // prefix is permanent, even if the next helper reuses an action ID.
    closed_lines: usize,
    closed_actions: usize,
    /// Acknowledged interaction steps for this connection. Not a claim that
    /// the application accepted the change or that the task is complete.
    pub input_steps: u64,
    pub(crate) paused_note: Option<kotodama_proto::app::TaskNote>,
    pub logs: VecDeque<String>,
    previous_logs: usize,
}

fn push<T>(history: &mut VecDeque<T>, previous: &mut usize, item: T) {
    if history.len() == HISTORY {
        history.pop_front();
        *previous = previous.saturating_sub(1);
    }
    history.push_back(item);
}

impl State {
    pub fn budget_paused(&self) -> bool {
        self.session_id.is_some() && self.usage.is_some_and(|u| u.paused)
    }

    pub(crate) fn cancel_mic_resume(&mut self) {
        self.resume_id = self.resume_id.wrapping_add(1);
        self.resume_mic = false;
    }

    pub(crate) fn can_listen(&self) -> bool {
        self.session_id.is_some()
            && self.mic_available
            && !self.mic_on
            && self.permissions.microphone != Some(false)
    }

    /// Only a successful write of a voice continuation can arm this.
    /// The app must check live permissions again once the client unpauses.
    pub fn mic_resume_ready(&self) -> Option<u64> {
        (self.resume_mic
            && !self.continuing
            && self.usage.is_some_and(|u| !u.paused)
            && self.can_listen())
        .then_some(self.resume_id)
    }

    /// Recheck at the pipe as well as in the UI. A paused client discards
    /// input, so writing a draft then would falsely acknowledge its delivery.
    pub(crate) fn accepts(&self, command: &Command) -> bool {
        match command {
            Command::ContinueBudget => self.budget_paused() && !self.continuing,
            Command::Listen { on: true } => !self.budget_paused() && self.can_listen(),
            // Local playback can change even during a review or budget pause.
            Command::Speaker { .. } => self.session_id.is_some() && self.speaker_available,
            Command::Confirm { action_id, .. } => {
                !self.budget_paused()
                    && self.confirmations.iter().any(|q| q.action_id == *action_id)
            }
            Command::ToolReply { number, .. } => {
                !self.budget_paused() && self.tools.iter().any(|t| t.number == *number)
            }
            Command::Quit | Command::Stop | Command::Listen { on: false } => true,
            _ => !self.budget_paused(),
        }
    }

    pub fn status(&self) -> Status {
        if self.budget_paused() {
            Status::Paused
        } else if self.confirmations.is_empty() && self.tools.is_empty() {
            self.phase
        } else {
            Status::WaitingForConfirmation
        }
    }

    // A retained task outlives temporary UI gates such as a budget pause.
    fn has_retry_notice(&self) -> bool {
        self.error
            .as_deref()
            .and_then(kotodama_proto::direct_pause_summary)
            .is_some()
    }

    fn supports_task_pause(&self) -> bool {
        self.direct && self.has_receipts()
    }

    pub fn can_pause_task(&self) -> bool {
        self.supports_task_pause()
            && self.session_id.is_some()
            && matches!(self.turn, Turn::Waiting | Turn::Replying)
            && matches!(self.status(), Status::Idle | Status::Working)
            && !self.speaking
            && self.pending_stops.is_empty()
    }

    /// This only offers a shortcut. It never extends a budget or grants an
    /// approval. The direct backend rechecks the retained task on receipt.
    pub fn can_retry_task(&self) -> bool {
        self.turn == Turn::Failed
            && self.has_retry_notice()
            && self.session_id.is_some()
            && self.status() == Status::Idle
            && !self.speaking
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
            resume_id: self.resume_id,
            sent: self.sent,
            confirmed_sent: self.confirmed_sent,
            next_receipt: self.next_receipt,
            conversation: std::mem::take(&mut self.conversation),
            actions: std::mem::take(&mut self.actions),
            closed_lines: self.closed_lines,
            closed_actions: self.closed_actions,
            previous_logs: self.logs.len(),
            logs: std::mem::take(&mut self.logs),
            ..Self::default()
        };
        self.log(if retry == 0 {
            "── 新会话 ──".into()
        } else {
            format!("── 第 {retry} 次重连 · 演练 ──")
        });
        mode
    }

    pub(crate) fn end(&mut self, error: Option<String>) {
        self.paused_note = None;
        self.phase = if let Some(message) = &error {
            self.log(message.clone());
            Status::Failed
        } else {
            Status::NotRunning
        };
        self.error = error;
        self.session_id = None;
        self.island_height = None;
        if matches!(self.turn, Turn::Waiting | Turn::Replying) {
            self.turn = Turn::Interrupted;
        }
        self.pending_stops.clear();
        self.pending_text.clear();
        self.stop_before_resume = false;
        self.typed_since_app_stop = false;
        self.continuing = false;
        self.cancel_mic_resume();
        self.mic_available = false;
        self.mic_on = false;
        self.speaking = false;
        self.speaker_available = false;
        self.speaker_on = false;
        self.confirmations.clear();
        self.tools.clear();
        self.closed_lines = self.conversation.len();
        self.closed_actions = self.actions.len();
    }

    /// Non-final messages before this offset were interrupted, not completed.
    pub fn closed_lines(&self) -> usize {
        self.closed_lines
    }

    /// Actions before this offset can no longer receive results.
    pub fn closed_actions(&self) -> usize {
        self.closed_actions
    }

    pub(crate) fn connection_logs(&self) -> impl DoubleEndedIterator<Item = &String> {
        self.logs.iter().skip(self.previous_logs)
    }

    pub(crate) fn log(&mut self, line: String) {
        push(&mut self.logs, &mut self.previous_logs, line);
    }

    fn has_receipts(&self) -> bool {
        let version = Some(env!("CARGO_PKG_VERSION"));
        self.client_version.as_deref() == version && self.gateway_version.as_deref() == version
    }

    pub(crate) fn track(&self, command: Command) -> Command {
        match command {
            Command::Say { text } if self.has_receipts() => Command::Submit {
                text,
                receipt: self.next_receipt + 1,
            },
            other => other,
        }
    }

    pub(crate) fn missed_draft(&mut self) {
        if self.has_receipts() && self.budget_paused() && !self.continuing {
            self.stop_before_resume = true;
            self.interrupt(Turn::Stopped);
        }
    }

    /// A budget pause already satisfies a missed manual pause. On other
    /// backends the same text is ordinary input and must retain its guard.
    pub fn is_task_pause(&self, text: &str) -> bool {
        self.supports_task_pause() && kotodama_proto::pause_request(text)
    }

    pub(crate) fn changes_task(&self, text: &str) -> bool {
        !self.is_task_pause(text)
            && !kotodama_proto::clear_annotations_request(text)
            && !kotodama_proto::resume_request(text)
            && kotodama_proto::captions::parse(text).is_none()
    }

    pub(crate) fn handoff_ready(&self) -> bool {
        self.pending_text.is_empty()
            && self.pending_stops.is_empty()
            && self.confirmations.is_empty()
            && self.tools.is_empty()
            && !self.speaking
            && self.can_retry_task()
            && self.has_receipts()
            && !self.stop_before_resume
            && !self.continuing
            && !self.resume_mic
    }

    pub(crate) fn submitted(&mut self, receipt: u64, text: String) {
        // Keep the original stamp in place, hidden by handoff_ready until
        // all receipts arrive. An intervening action can revoke it forever.
        if self.paused_note.is_some()
            && (!crate::handoff::preserves_note(&text)
                || self.sent != self.confirmed_sent
                || !self.has_receipts())
        {
            self.paused_note = None;
        }
        self.next_receipt = receipt;
        self.pending_text.push_back((receipt, text));
    }

    // The gateway serializes these with pause, Cancel and turn output.
    // A receipt ahead of a local stop echo belongs to the interrupted turn.
    fn accepted(&mut self, receipt: u64) {
        if self
            .pending_text
            .front()
            .is_none_or(|(id, _)| *id != receipt)
        {
            return;
        }
        let (_, text) = self.pending_text.pop_front().unwrap();
        if kotodama_proto::clear_annotations_request(&text) {
            self.sent += 1;
        } else if self.pending_stops.is_empty() {
            self.delivered(text);
        } else {
            self.sent += 1;
            self.record_text(text);
        }
        self.confirmed_sent = self.sent;
    }

    pub(crate) fn said(&mut self, text: String) {
        // A legacy write has no receipt to bind to the paused task.
        self.paused_note = None;
        self.delivered(text);
    }

    fn delivered(&mut self, text: String) {
        // A write to the client can race a budget pause. Only a gateway
        // acknowledgement changes the mode shown by the UI.
        self.sent += 1;
        // Caption and mode replies leave a retained task available for retry.
        let cmd = text.trim();
        let keep_retry = self.has_retry_notice()
            && (matches!(
                cmd,
                "/teach" | "/act" | "/speed fast" | "/speed balanced" | "/speed thorough"
            ) || kotodama_proto::captions::parse(cmd).is_some());
        if !kotodama_proto::clear_annotations_request(cmd) && !keep_retry {
            self.typed_since_app_stop = true;
            self.discard_previews(None);
            self.error = None;
            self.turn = Turn::Waiting;
        }
        self.record_text(text);
    }

    fn record_text(&mut self, text: String) {
        self.turn_actions = 0;
        push(
            &mut self.conversation,
            &mut self.closed_lines,
            Line {
                speaker: Speaker::User,
                text,
                is_final: true,
            },
        );
    }

    pub(crate) fn stop_turn(&mut self, reason: &'static str) {
        self.typed_since_app_stop = false;
        self.expect_cancel(reason);
    }

    fn expect_cancel(&mut self, reason: &'static str) {
        self.stop_before_resume = false;
        self.pending_stops.push(reason);
        self.interrupt(Turn::Stopped);
    }

    fn interrupt(&mut self, next: Turn) {
        self.cancel_mic_resume();
        // Older clients can report a real muted cancellation without an
        // IslandStop first. Only a stop, never a device toggle, ends review.
        if next == Turn::Stopped {
            self.paused_note = None;
            self.confirmations.clear();
            self.tools.clear();
        }
        // Never let a late answer replace a preview from the interrupted turn.
        self.discard_previews(None);
        if next != Turn::Failed && self.has_retry_notice() {
            self.error = None;
        }
        self.turn = next;
    }

    // At most one live preview per speaker. Never touch interrupted history.
    fn discard_previews(&mut self, speaker: Option<Speaker>) {
        for i in (self.closed_lines..self.conversation.len()).rev() {
            let line = &self.conversation[i];
            if !line.is_final && speaker.is_none_or(|who| who == line.speaker) {
                self.conversation.remove(i);
            }
        }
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
            .skip(self.closed_lines)
            .rev()
            .find(|l| l.speaker == speaker && !l.is_final)
        {
            *partial = line;
        } else {
            if speaker == Speaker::User {
                self.turn_actions = 0;
            }
            push(&mut self.conversation, &mut self.closed_lines, line);
        }
    }

    // Service diagnostics are independent of the client's stop receipts.
    pub(crate) fn service_error(&mut self, message: String) {
        self.apply_event(Event::Error { message });
    }

    pub(crate) fn event(&mut self, event: Event) {
        if let Event::PausedTask { message, note } = event {
            // Ordered with the client copy of the pause. Nothing sent by a
            // model as ordinary text can arm an application draft.
            let active = self.session_id.is_some()
                && self.direct
                && self.pending_stops.is_empty()
                && self.pending_text.is_empty()
                && !self.budget_paused()
                && self.turn != Turn::Stopped
                && kotodama_proto::direct_pause_summary(&message).is_some();
            self.event(Event::Error { message });
            if active {
                self.paused_note = Some(note);
            }
            return;
        }
        if !self.pending_stops.is_empty() {
            // The user may already have submitted a new task. Everything
            // before the matching Cancel still belongs to the old one.
            // Keep session state, budget readings and action receipts live.
            match event {
                Event::Cancelled { reason } => {
                    if let Some(i) = self.pending_stops.iter().position(|r| *r == reason) {
                        self.pending_stops.swap_remove(i);
                    }
                    self.log(format!("cancelled: {reason}"));
                    return;
                }
                Event::UserText { .. }
                | Event::ModelText { .. }
                | Event::Confirm { .. }
                | Event::ToolConfirm { .. }
                | Event::Escalated { .. }
                | Event::TurnDone => return,
                // The worker routes session failures separately. Like text,
                // a turn error on this pipe precedes the matching Cancel.
                Event::Error { message } | Event::ModelFailed { message, .. } => {
                    self.log(message);
                    return;
                }
                _ => {}
            }
        }
        self.apply_event(event);
    }

    fn apply_event(&mut self, event: Event) {
        if matches!(
            &event,
            Event::Action { .. }
                | Event::ActionResult { .. }
                | Event::Working { on: true }
                | Event::Permission { granted: false, .. }
                | Event::Preferences { teaching: true, .. }
                | Event::Cancelled { .. }
                | Event::Error { .. }
                | Event::ModelFailed { .. }
                | Event::Confirm { .. }
                | Event::ToolConfirm { .. }
                | Event::UserText { .. }
                | Event::Hearing { speaking: true }
                | Event::Stopped { .. }
                | Event::IslandStop { .. }
                | Event::Connected { .. }
                | Event::Usage { paused: true, .. }
                | Event::Escalated { .. }
        ) {
            self.paused_note = None;
        }
        if matches!(
            event,
            Event::Error { .. } | Event::ModelFailed { .. } | Event::TurnDone
        ) {
            // A step that was denied, aborted or superseded never becomes
            // an answer and must not be replaced by another turn's text.
            self.discard_previews(Some(Speaker::Model));
        }
        if matches!(
            event,
            Event::Connected { .. }
                | Event::Usage { paused: true, .. }
                | Event::Permission { granted: false, .. }
        ) {
            self.cancel_mic_resume();
        }
        match event {
            Event::TextAccepted { receipt } => self.accepted(receipt),
            Event::Preferences {
                teaching,
                model_speed,
            } => {
                self.teaching = teaching;
                self.model_speed = model_speed;
            }
            Event::Dock { position } => {
                self.dock = match position.as_str() {
                    "left" => Dock::Left,
                    "center" => Dock::Center,
                    "right" => Dock::Right,
                    _ => return,
                };
            }
            Event::IslandHeight { points } if (1..=4096).contains(&points) => {
                self.island_height = Some(points);
            }
            Event::BudgetNotice { tokens, percent } => {
                let resource = if tokens { "Token" } else { "时长" };
                self.log(format!("会话{resource}已用 {percent}%"));
            }
            Event::TokenUsage {
                tokens,
                budget_tokens,
            } => {
                self.token_usage = Some(TokenUsage {
                    tokens,
                    budget_tokens,
                });
            }
            Event::Usage {
                elapsed_s,
                budget_s,
                actions,
                paused,
            } => {
                self.usage = Some(Usage {
                    elapsed_s,
                    budget_s,
                    actions,
                    paused,
                });
                self.continuing = false;
                if paused {
                    // No receipt before this boundary means the command did
                    // not reach the gateway. Never resume behind a lost edit.
                    if self
                        .pending_text
                        .iter()
                        .any(|(_, text)| self.changes_task(text))
                    {
                        self.missed_draft();
                    }
                    self.pending_text.clear();
                    self.discard_previews(None);
                    self.confirmations.clear();
                    self.tools.clear();
                    self.mic_on = false;
                    self.speaking = false;
                    self.phase = Status::Idle;
                }
            }
            Event::Confirm { .. }
            | Event::ToolConfirm { .. }
            | Event::Working { on: true }
            | Event::UserText { .. }
            | Event::ModelText {
                is_final: false, ..
            } if self.budget_paused() => {}
            Event::Connected { session_id } => {
                self.session_id = Some(session_id);
                self.phase = Status::Idle;
            }
            Event::Working { on } => {
                self.phase = if on { Status::Working } else { Status::Idle };
            }
            Event::UserText { text, is_final } => {
                self.error = None;
                self.turn = Turn::Waiting;
                self.words(Speaker::User, text, is_final);
            }
            Event::ModelText { .. }
                if self.turn == Turn::Stopped
                    || self.budget_paused() && self.turn == Turn::Ended => {}
            Event::ModelText { text, is_final } => {
                if !matches!(
                    self.turn,
                    Turn::Failed | Turn::NeedsUser | Turn::Interrupted
                ) {
                    self.turn = Turn::Replying;
                }
                self.words(Speaker::Model, text, is_final);
            }
            Event::TurnDone => {
                if matches!(self.turn, Turn::Waiting | Turn::Replying) {
                    self.turn = Turn::Ended;
                }
            }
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
            Event::ToolConfirm {
                number,
                name,
                args,
                root,
                timeout_s,
            } => {
                self.tools.retain(|t| t.number != number);
                self.tools.push(ToolConfirmation {
                    number,
                    name,
                    args,
                    root,
                    timeout_s,
                });
            }
            Event::ToolSettled { number } => self.tools.retain(|t| t.number != number),
            Event::Action { action_id, action } => {
                self.turn_actions = self.turn_actions.saturating_add(1);
                push(
                    &mut self.actions,
                    &mut self.closed_actions,
                    ActionEntry {
                        action_id,
                        action,
                        mode: self.mode,
                        status: None,
                        error: None,
                    },
                );
            }
            Event::ActionResult {
                action_id,
                status,
                error,
            } => {
                if let Some(a) = self
                    .actions
                    .iter_mut()
                    .skip(self.closed_actions)
                    .rev()
                    .find(|a| a.action_id == action_id)
                {
                    if a.status.is_none()
                        && status == ActionStatus::Done
                        && !matches!(a.action, Action::Wait { .. } | Action::MouseMove { .. })
                    {
                        self.input_steps = self.input_steps.saturating_add(1);
                    }
                    a.status = Some(status);
                    a.error = error;
                }
            }
            Event::Mic { available, on } => {
                // A delayed mute receipt still belongs to the same pause.
                // Revoke pending capture without invalidating ContinueBudget.
                if available && !on {
                    self.resume_mic = false;
                } else {
                    self.cancel_mic_resume();
                }
                self.mic_available = available;
                self.mic_on = available && on && !self.budget_paused();
                self.speaking &= self.mic_on;
            }
            Event::Speaker { available, on } => {
                self.speaker_available = available;
                self.speaker_on = available && on;
            }
            Event::Hearing { speaking } => {
                self.speaking = self.mic_on && speaking && !self.budget_paused();
            }
            Event::Permission { name, granted } => match name {
                Permission::Screen => self.permissions.screen = Some(granted),
                Permission::Accessibility => self.permissions.accessibility = Some(granted),
                Permission::Microphone => {
                    self.permissions.microphone = Some(granted);
                    if !granted {
                        self.speaking = false;
                    }
                }
            },
            Event::Stopped { by } => {
                self.expect_cancel("physical_takeover");
                self.log(format!("stopped by {by:?}"));
            }
            Event::IslandStop { muted } => {
                self.expect_cancel(if muted {
                    kotodama_proto::STOP_MUTED
                } else {
                    "user_stop"
                });
            }
            Event::TextDispatched if self.turn == Turn::Stopped && self.typed_since_app_stop => {
                // Do not pop pending_stops: older text/confirmations must
                // still be ignored through the corresponding Cancel.
                self.turn = Turn::Waiting;
            }
            Event::EscapeOnce => self.log("Press Esc again to stop".into()),
            Event::Cancelled { reason } => {
                let next = match reason.as_str() {
                    // Stop can win the race with the budget interrupt. A
                    // matching TurnDone may still end an unfinished turn.
                    "budget" => self.turn,
                    _ if self.turn == Turn::Stopped => Turn::Stopped,
                    "mode_change" if self.has_retry_notice() => self.turn,
                    // A typed correction is already in the transcript.
                    "new_user_text" | "mode_change" => Turn::Waiting,
                    "barge_in" => Turn::Ready,
                    "user_stop" | "physical_takeover" | kotodama_proto::STOP_MUTED => Turn::Stopped,
                    _ => Turn::Interrupted,
                };
                self.interrupt(next);
                self.log(format!("cancelled: {reason}"));
            }
            Event::Escalated { reason } => {
                if self.turn != Turn::Stopped {
                    self.turn = Turn::NeedsUser;
                }
                self.log(format!("escalated: {reason}"));
            }
            Event::Error { message } | Event::ModelFailed { message, .. } => {
                // A late direct pause cannot re-arm stopped work or reject
                // a subsequent request to resume just the session.
                if self.turn == Turn::Stopped
                    && kotodama_proto::direct_pause_summary(&message).is_some()
                {
                    self.log(message);
                    return;
                }
                self.cancel_mic_resume();
                if self.turn != Turn::Stopped {
                    self.turn = Turn::Failed;
                }
                self.continuing = false;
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

    fn cancel(reason: &str) -> Event {
        Event::Cancelled {
            reason: reason.into(),
        }
    }

    fn checkpoint(paused: bool) -> Event {
        Event::Usage {
            elapsed_s: 30,
            budget_s: 60,
            actions: 2,
            paused,
        }
    }

    #[test]
    fn pause_requires_current_helpers_and_a_turn_without_voice_or_review() {
        let mut s = State::default();
        event(&mut s, r#"{"type":"connected","session_id":"s"}"#);
        s.said("整理相册".into());
        s.direct = true;
        assert!(!s.can_pause_task());
        assert!(!s.is_task_pause("暂停"));
        s.direct = false;
        s.gateway_version = Some(env!("CARGO_PKG_VERSION").into());
        s.client_version = s.gateway_version.clone();
        assert!(!s.can_pause_task());
        s.direct = true;
        assert!(s.can_pause_task());
        assert!(s.is_task_pause("暂停"));
        s.speaking = true;
        assert!(!s.can_pause_task());
        s.speaking = false;
        s.event(question("check"));
        assert!(!s.can_pause_task());
        s.event(Event::Settled {
            action_id: "check".into(),
        });
        s.event(Event::Working { on: true });
        assert!(s.can_pause_task());
        s.event(checkpoint(true));
        assert!(!s.can_pause_task());
        s.event(checkpoint(false));
        s.event(Event::TurnDone);
        assert!(!s.can_pause_task());
    }

    #[test]
    fn retained_failure_survives_preference_replies_and_annotation_clear() {
        use ModelSpeed::{Balanced, Fast, Thorough};

        for detail in ["HTTP 503", "invalid model reply"] {
            let mut s = State::default();
            event(&mut s, r#"{"type":"connected","session_id":"s"}"#);
            let message = format!(
                "{}请检查后继续。\n{detail}",
                kotodama_proto::DIRECT_TASK_PAUSED
            );
            s.event(Event::Error {
                message: message.clone(),
            });
            s.event(Event::TurnDone);
            for (cmd, teaching, speed) in [
                ("/teach", true, Balanced),
                ("/speed fast", true, Fast),
                ("/speed thorough", true, Thorough),
                (" /act ", false, Thorough),
                ("/speed balanced", false, Balanced),
                ("/clear", false, Balanced),
                ("请清除标注。", false, Balanced),
            ] {
                let previous = (s.teaching, s.model_speed);
                s.said(cmd.into());
                assert!(s.can_retry_task());
                assert_eq!((s.teaching, s.model_speed), previous);
                if teaching != s.teaching {
                    s.event(cancel("mode_change"));
                    assert!(s.can_retry_task());
                }
                if !kotodama_proto::clear_annotations_request(cmd) {
                    s.event(Event::Preferences {
                        teaching,
                        model_speed: speed,
                    });
                    s.event(Event::ModelText {
                        text: "已切换".into(),
                        is_final: true,
                    });
                }
                s.event(Event::TurnDone);
                assert_eq!((s.teaching, s.model_speed), (teaching, speed));
                assert_eq!(s.mode, Mode::DryRun);
                assert_eq!(s.error.as_ref(), Some(&message));
                assert!(s.can_retry_task());
            }
            assert_eq!(s.sent, 7);
            s.event(question("review"));
            s.said("/teach".into());
            s.event(cancel("mode_change"));
            assert!(!s.can_retry_task());
            assert_eq!(s.confirmations[0].action_id, "review");
            s.event(Event::Settled {
                action_id: "review".into(),
            });
            assert!(s.can_retry_task());

            for text in [
                "继续执行",
                "新任务",
                "/reset",
                "/speed faster",
                "/teach x",
                "/clear x",
                "click clear annotations",
                "清除标注再继续",
                "make captions red and save",
            ] {
                let mut next = s.clone();
                next.said(text.into());
                assert_eq!(next.turn, Turn::Waiting);
                assert!(next.error.is_none() && !next.can_retry_task());
            }
            // A transcript is planner input, even when it looks like a control.
            s.event(Event::UserText {
                text: "/act".into(),
                is_final: true,
            });
            assert!(s.error.is_none() && !s.can_retry_task());
        }
    }

    #[test]
    fn caption_receipt_and_reply_preserve_the_retry_notice() {
        for text in ["/caption reset", "把字幕背景改成蓝色", "make captions red"] {
            let mut s = State::default();
            s.event(Event::Connected {
                session_id: "s".into(),
            });
            let notice = format!("{}请检查后继续。", kotodama_proto::DIRECT_TASK_PAUSED);
            s.event(Event::Error {
                message: notice.clone(),
            });
            s.event(Event::TurnDone);
            s.submitted(1, text.into());
            assert!(s.can_retry_task());
            assert_eq!((s.sent, s.confirmed_sent), (0, 0));

            s.event(Event::TextAccepted { receipt: 1 });
            assert_eq!((s.sent, s.confirmed_sent), (1, 1));
            assert_eq!(s.conversation.back().unwrap().text, text);
            assert!(s.can_retry_task(), "lost retry on receipt of {text}");
            s.event(Event::ModelText {
                text: "字幕配色已更新".into(),
                is_final: true,
            });
            assert!(s.can_retry_task(), "lost retry on reply to {text}");
            s.event(Event::TurnDone);
            assert_eq!(s.conversation.back().unwrap().text, "字幕配色已更新");
            assert_eq!(s.error.as_ref(), Some(&notice));
            assert!(s.can_retry_task());
        }
    }

    #[test]
    fn retry_shortcut_never_grants_budget_or_revives_stopped_work() {
        let mut s = State::default();
        s.event(Event::Connected {
            session_id: "test".into(),
        });
        let pause = format!(
            "{}请检查当前画面后继续。\nTechnical detail",
            kotodama_proto::DIRECT_TASK_PAUSED
        );
        s.event(Event::Error {
            message: "No permission".into(),
        });
        assert!(!s.can_retry_task());
        s.event(Event::ModelFailed {
            message: pause.clone(),
            turn: true,
        });
        s.event(Event::TurnDone);
        assert!(s.can_retry_task());
        assert!(s.logs.back().unwrap().contains("Technical detail"));
        assert!(!kotodama_proto::direct_pause_summary(&pause)
            .unwrap()
            .contains("Technical"));
        s.speaking = true;
        assert!(!s.can_retry_task());
        s.speaking = false;
        s.event(cancel("budget"));
        event(
            &mut s,
            r#"{"type":"usage","elapsed_s":12,"budget_s":12,"actions":1,"paused":true}"#,
        );
        assert!(!s.can_retry_task());
        event(
            &mut s,
            r#"{"type":"usage","elapsed_s":12,"budget_s":24,"actions":1,"paused":false}"#,
        );
        assert!(s.can_retry_task());
        s.event(Event::Cancelled {
            reason: "user_stop".into(),
        });
        assert!(!s.can_retry_task());
        assert!(s.error.is_none());
        s.event(Event::ModelFailed {
            message: pause,
            turn: true,
        });
        assert!(!s.can_retry_task() && s.error.is_none());
        s.said("新任务".into());
        assert_eq!(s.turn, Turn::Waiting);
        assert!(!s.can_retry_task());
    }

    #[test]
    fn checkpoint_auto_mute_keeps_the_turn_until_a_matching_boundary() {
        for (answer, done) in [(false, false), (false, true), (true, true)] {
            let mut s = State::default();
            event(&mut s, r#"{"type":"connected","session_id":"s"}"#);
            event(&mut s, r#"{"type":"mic","available":true,"on":true}"#);
            s.said("检查清单".into());
            s.event(cancel("budget"));
            event(&mut s, r#"{"type":"mic","available":true,"on":false}"#);
            s.event(checkpoint(true));
            assert!(s.budget_paused() && !s.mic_on);
            assert_eq!(s.turn, Turn::Waiting);
            if answer {
                event(
                    &mut s,
                    r#"{"type":"model_text","text":"已检查","final":true}"#,
                );
                assert_eq!(s.conversation.back().unwrap().text, "已检查");
                assert_eq!(s.turn, Turn::Replying);
            }
            if done {
                s.event(Event::TurnDone);
                event(
                    &mut s,
                    r#"{"type":"model_text","text":"过期","final":true}"#,
                );
                assert_eq!(s.turn, Turn::Ended);
                assert_ne!(s.conversation.back().unwrap().text, "过期");
            }
            assert!(s.budget_paused() && s.accepts(&Command::ContinueBudget));
            s.event(checkpoint(false));
            assert_eq!(s.turn, if done { Turn::Ended } else { Turn::Waiting });
            assert!(!s.mic_on);
            s.event(Event::TurnDone);
            assert_eq!(s.turn, Turn::Ended);
        }
    }

    #[test]
    fn a_billed_failure_still_needs_explicit_retry_after_unpause() {
        let mut s = State::default();
        event(&mut s, r#"{"type":"connected","session_id":"s"}"#);
        s.said("整理清单".into());
        s.event(cancel("budget"));
        s.event(checkpoint(true));
        s.event(Event::Error {
            message: kotodama_proto::DIRECT_TASK_PAUSED.into(),
        });
        s.event(Event::TurnDone);
        assert!(s.budget_paused() && !s.can_retry_task());
        s.event(checkpoint(false));
        assert!(s.can_retry_task());
        assert_eq!(s.sent, 1);
    }

    #[test]
    fn stopped_checkpoint_only_resumes_the_session_in_either_event_order() {
        for stop in [
            cancel("user_stop"),
            cancel("physical_takeover"),
            cancel("muted"),
            Event::Stopped {
                by: kotodama_proto::app::StopBy::Escape,
            },
        ] {
            for stop_first in [true, false] {
                let mut s = State::default();
                event(&mut s, r#"{"type":"connected","session_id":"s"}"#);
                s.said("检查清单".into());
                if stop_first {
                    s.event(stop.clone());
                }
                s.event(cancel("budget"));
                s.event(checkpoint(true));
                if !stop_first {
                    s.event(stop.clone());
                }
                assert_eq!(s.turn, Turn::Stopped);
                event(&mut s, r#"{"type":"mic","available":true,"on":false}"#);
                event(
                    &mut s,
                    r#"{"type":"user_text","text":"旧转写","final":true}"#,
                );
                event(
                    &mut s,
                    r#"{"type":"model_text","text":"旧回复","final":true}"#,
                );
                s.event(Event::TurnDone);
                s.event(Event::Error {
                    message: kotodama_proto::DIRECT_TASK_PAUSED.into(),
                });
                s.event(Event::TokenUsage {
                    tokens: 101,
                    budget_tokens: 100,
                });
                assert_eq!(s.turn, Turn::Stopped);
                assert_eq!(s.conversation.len(), 1);
                assert!(s.error.is_none() && s.budget_paused());
                assert!(s.accepts(&Command::ContinueBudget));
                s.event(checkpoint(false));
                assert_eq!(s.turn, Turn::Stopped);
                assert!(!s.can_retry_task() && !s.mic_on);
                s.said("新任务".into());
                assert_eq!(s.turn, Turn::Waiting);
            }
        }
    }

    #[test]
    fn progress_replaces_previous_step_and_is_not_left_as_a_final_answer() {
        let mut s = State::default();
        s.said("prepare".into());
        for text in ["step one", "step two"] {
            s.event(Event::ModelText {
                text: text.into(),
                is_final: false,
            });
        }
        assert_eq!(s.conversation.len(), 2);
        assert_eq!(s.conversation.back().unwrap().text, "step two");
        s.event(Event::TurnDone);
        assert_eq!(s.conversation.len(), 1);
        s.event(Event::ModelText {
            text: "complete".into(),
            is_final: true,
        });
        s.event(Event::TurnDone);
        assert_eq!(s.conversation.back().unwrap().text, "complete");
    }

    #[test]
    fn turn_actions_follow_user_lines_without_losing_steps_during_dictation() {
        let mut s = State::default();
        let step = || Event::Action {
            action_id: "a".into(),
            action: Action::Wait { duration_ms: 20 },
        };
        s.said("看看这里".into());
        s.event(step());
        s.event(Event::TurnDone);
        assert_eq!(s.turn_actions, 1);
        s.said("看看别处".into());
        assert_eq!(s.turn_actions, 0);
        s.event(step());
        s.event(Event::UserText {
            text: "往下".into(),
            is_final: false,
        });
        assert_eq!(s.turn_actions, 0);
        s.event(step());
        s.event(Event::UserText {
            text: "往下滚".into(),
            is_final: true,
        });
        s.end(None);
        assert_eq!(s.turn_actions, 1);
        assert_eq!(s.closed_actions(), 3);
    }

    #[test]
    fn progress_only_counts_matching_completed_inputs_once() {
        let mut s = State::default();
        s.starting(Mode::DryRun, 0);
        for (id, action, status) in [
            (
                "first",
                Action::TypeText {
                    text: "short".into(),
                },
                ActionStatus::Done,
            ),
            (
                "delay",
                Action::Wait { duration_ms: 10 },
                ActionStatus::Done,
            ),
            (
                "rejected",
                Action::TypeText {
                    text: "ignored".into(),
                },
                ActionStatus::Blocked,
            ),
        ] {
            s.event(Event::Action {
                action_id: id.into(),
                action,
            });
            for _ in 0..2 {
                s.event(Event::ActionResult {
                    action_id: id.into(),
                    status,
                    error: None,
                });
            }
        }
        s.event(Event::ActionResult {
            action_id: "missing".into(),
            status: ActionStatus::Done,
            error: None,
        });
        assert_eq!(s.input_steps, 1);
        s.starting(Mode::DryRun, 1);
        assert_eq!(s.input_steps, 0);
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
    fn speaker_follows_the_output_device_without_requiring_a_microphone() {
        let mut s = State::default();
        let enable = Command::Speaker { on: true };
        event(&mut s, r#"{"type":"speaker","available":true,"on":false}"#);
        assert!(!s.accepts(&enable));
        event(&mut s, r#"{"type":"connected","session_id":"s"}"#);
        assert!(s.speaker_available && !s.speaker_on && s.accepts(&enable));
        event(&mut s, r#"{"type":"speaker","available":true,"on":true}"#);
        s.event(checkpoint(true));
        assert!(s.speaker_on && !s.mic_available && !s.mic_on);
        assert!(s.accepts(&Command::Speaker { on: false }));
        event(&mut s, r#"{"type":"speaker","available":false,"on":true}"#);
        assert!(!s.speaker_available && !s.speaker_on && !s.accepts(&enable));
        event(&mut s, r#"{"type":"speaker","available":true,"on":true}"#);
        s.end(None);
        assert!(!s.speaker_available && !s.speaker_on);
    }

    #[test]
    fn device_receipts_leave_both_reviews_live_until_an_actual_stop() {
        for stop in [
            Event::IslandStop { muted: true },
            cancel(kotodama_proto::STOP_MUTED),
            cancel("user_stop"),
        ] {
            let mut s = State::default();
            event(&mut s, r#"{"type":"connected","session_id":"s"}"#);
            s.said("整理文档".into());
            s.event(question("review"));
            event(&mut s, TOOL);
            for on in [true, false, true] {
                s.event(Event::Mic {
                    available: true,
                    on,
                });
                s.event(Event::Speaker {
                    available: true,
                    on: !on,
                });
                assert_eq!(s.turn, Turn::Waiting);
                assert_eq!(s.status(), Status::WaitingForConfirmation);
                assert_eq!(s.confirmations[0].action_id, "review");
                assert_eq!(s.tools[0].number, 7);
                assert_eq!(s.mic_on, on);
                assert_eq!(s.speaker_on, !on);
            }
            s.event(stop);
            assert_eq!(s.turn, Turn::Stopped);
            assert!(s.confirmations.is_empty() && s.tools.is_empty());
        }
    }

    #[test]
    fn accepted_clear_preserves_progress_and_approvals_until_the_next_typed_task() {
        let mut s = State::default();
        s.said("check the draft".into());
        s.event(Event::ModelText {
            text: "checking".into(),
            is_final: false,
        });
        s.event(question("pending"));
        event(&mut s, TOOL);
        s.submitted(1, "把刚才的标注清掉".into());
        s.submitted(2, "clear annotations and stop".into());
        s.event(Event::TextAccepted { receipt: 1 });
        s.event(Event::TextAccepted { receipt: 1 });
        assert_eq!((s.sent, s.confirmed_sent), (2, 2));
        assert_eq!(s.turn, Turn::Replying);
        assert_eq!(s.conversation.len(), 2);
        assert!(!s.conversation.back().unwrap().is_final);
        assert_eq!(s.confirmations[0].action_id, "pending");
        assert_eq!(s.tools[0].number, 7);

        s.event(Event::TextAccepted { receipt: 2 });
        assert_eq!((s.sent, s.confirmed_sent), (3, 3));
        assert_eq!(s.turn, Turn::Waiting);
        assert_eq!(
            s.conversation.back().unwrap().text,
            "clear annotations and stop"
        );
    }

    #[test]
    fn a_physical_stop_discards_old_approvals_but_not_the_next_request() {
        let mut s = State::default();
        s.event(question("old"));
        event(&mut s, TOOL);
        s.event(Event::Stopped {
            by: kotodama_proto::app::StopBy::Escape,
        });
        s.said("next".into());
        s.event(question("late"));
        event(&mut s, TOOL);
        s.event(checkpoint(false));
        assert!(s.confirmations.is_empty() && s.tools.is_empty());
        assert_eq!(s.usage.unwrap().actions, 2);
        s.event(cancel("physical_takeover"));
        assert_eq!(s.turn, Turn::Waiting);
        s.event(question("new"));
        assert_eq!(s.confirmations[0].action_id, "new");
        s.stop_turn("user_stop");
        s.starting(Mode::DryRun, 1);
        s.event(question("reconnected"));
        assert_eq!(s.confirmations[0].action_id, "reconnected");
    }

    #[test]
    fn physical_stop_fences_old_errors_until_cancel_even_after_clear_and_typing() {
        for failure in [
            Event::Error {
                message: "busy".into(),
            },
            Event::ModelFailed {
                message: "busy".into(),
                turn: true,
            },
        ] {
            let mut s = State::default();
            s.said("old".into());
            s.event(cancel("interrupted"));
            assert_eq!(s.turn, Turn::Interrupted);
            s.event(Event::Stopped {
                by: kotodama_proto::app::StopBy::Mouse,
            });
            s.said(" /clear ".into());
            assert_eq!(s.turn, Turn::Stopped);
            s.said("next".into());
            s.event(Event::TextDispatched);
            s.event(failure.clone());
            assert_eq!(s.turn, Turn::Waiting);
            assert!(s.error.is_none());
            assert_eq!(s.logs.back().unwrap(), "busy");
            s.event(cancel("physical_takeover"));
            s.event(failure);
            assert_eq!(s.turn, Turn::Failed);
            assert_eq!(s.error.as_deref(), Some("busy"));
        }
    }

    #[test]
    fn dock_moves_only_on_a_known_anchor_and_resets_for_a_new_island() {
        let mut s = State::default();
        assert_eq!(s.dock, Dock::Center);
        for (position, expected) in [
            ("left", Dock::Left),
            ("center", Dock::Center),
            ("right", Dock::Right),
            ("other", Dock::Right),
        ] {
            event(
                &mut s,
                &format!(r#"{{"type":"dock","position":"{position}"}}"#),
            );
            assert_eq!(s.dock, expected);
        }
        assert_eq!(s.sent, 0);
        s.starting(Mode::DryRun, 0);
        assert_eq!(s.dock, Dock::Center);
    }

    #[test]
    fn budget_notices_only_add_log_entries() {
        let mut s = State::default();
        event(&mut s, r#"{"type":"connected","session_id":"s"}"#);
        event(
            &mut s,
            r#"{"type":"usage","elapsed_s":12,"budget_s":60,"actions":3,"paused":false}"#,
        );
        let usage = s.usage;
        event(
            &mut s,
            r#"{"type":"budget_notice","tokens":false,"percent":20}"#,
        );
        event(
            &mut s,
            r#"{"type":"budget_notice","tokens":true,"percent":70}"#,
        );
        assert!(s.logs[0].contains("时长") && s.logs[0].contains("20%"));
        assert!(s.logs[1].contains("Token") && s.logs[1].contains("70%"));
        assert_eq!(s.status(), Status::Idle);
        assert_eq!(s.usage, usage);
        assert!(s.token_usage.is_none() && s.conversation.is_empty());
    }

    #[test]
    fn token_totals_do_not_add_up_twice_or_change_the_pause_state() {
        let mut s = State::default();
        event(&mut s, r#"{"type":"connected","session_id":"s"}"#);
        event(
            &mut s,
            r#"{"type":"token_usage","tokens":0,"budget_tokens":1500}"#,
        );
        assert!(s.usage.is_none());
        assert_eq!(s.token_usage.unwrap().budget_tokens, 1500);
        for tokens in [900, 900, 1510] {
            s.event(Event::TokenUsage {
                tokens,
                budget_tokens: 1500,
            });
            assert_eq!(s.token_usage.unwrap().tokens, tokens);
        }
        // Only the gateway's pause flag can pause or resume work.
        assert_eq!(s.status(), Status::Idle);
        event(
            &mut s,
            r#"{"type":"usage","elapsed_s":12,"budget_s":0,"actions":1,"paused":true}"#,
        );
        assert_eq!(s.token_usage.unwrap().tokens, 1510);
        s.continuing = true;
        s.event(Event::TokenUsage {
            tokens: 1510,
            budget_tokens: 3000,
        });
        assert!(s.continuing && s.budget_paused());
        assert_eq!(s.usage.unwrap().elapsed_s, 12);
        event(
            &mut s,
            r#"{"type":"usage","elapsed_s":12,"budget_s":0,"actions":1,"paused":false}"#,
        );
        assert_eq!(s.status(), Status::Idle);
        assert_eq!(s.token_usage.unwrap().budget_tokens, 3000);
        s.end(None);
        assert_eq!(s.token_usage.unwrap().tokens, 1510);
        s.starting(Mode::DryRun, 0);
        assert!(s.token_usage.is_none());
    }

    #[test]
    fn budget_waits_for_a_gateway_reading_and_drops_stale_approvals() {
        let mut s = State::default();
        event(&mut s, r#"{"type":"connected","session_id":"a"}"#);
        event(&mut s, r#"{"type":"mic","available":true,"on":true}"#);
        event(
            &mut s,
            r#"{"type":"usage","elapsed_s":55,"budget_s":60,"actions":8,"paused":false}"#,
        );
        assert!(!s.accepts(&Command::ContinueBudget));
        s.event(question("old"));
        event(&mut s, TOOL);
        event(
            &mut s,
            r#"{"type":"usage","elapsed_s":60,"budget_s":60,"actions":9,"paused":true}"#,
        );
        assert_eq!(s.status(), Status::Paused);
        assert_eq!(s.usage.unwrap().actions, 9);
        assert!(s.mic_available && !s.mic_on);
        assert!(s.accepts(&Command::Stop) && s.accepts(&Command::Quit));
        assert!(s.accepts(&Command::ContinueBudget));
        assert!(!s.accepts(&Command::Say {
            text: "/act".into()
        }));
        assert!(!s.accepts(&Command::Listen { on: true }));
        assert!(!s.accepts(&Command::Confirm {
            action_id: "old".into(),
            approved: true
        }));
        s.continuing = true;
        assert!(!s.accepts(&Command::ContinueBudget));
        s.event(Event::Working { on: true });
        s.event(question("late"));
        event(&mut s, TOOL);
        assert!(s.confirmations.is_empty() && s.tools.is_empty());
        assert_eq!(s.status(), Status::Paused);
        event(
            &mut s,
            r#"{"type":"usage","elapsed_s":60,"budget_s":120,"actions":9,"paused":false}"#,
        );
        assert!(!s.continuing && !s.mic_on);
        assert!(s.accepts(&Command::Say {
            text: "draft".into()
        }));
        assert_eq!(s.status(), Status::Idle);
        s.end(None);
        assert_eq!(s.usage.unwrap().budget_s, 120);
        s.starting(Mode::DryRun, 0);
        assert!(s.usage.is_none());
    }

    #[test]
    fn mode_requires_gateway_acknowledgement_and_never_answers_a_question() {
        let mut s = State::default();
        s.event(question("a"));
        s.said("/teach".into());
        s.said("/speed thorough".into());
        s.said("/clear".into());
        assert!(!s.teaching);
        assert_eq!(s.model_speed, ModelSpeed::Balanced);
        event(
            &mut s,
            r#"{"type":"preferences","teaching":true,"model_speed":"thorough"}"#,
        );
        s.event(Event::UserText {
            text: "/act".into(),
            is_final: true,
        });
        assert!(s.teaching);
        assert_eq!(s.model_speed, ModelSpeed::Thorough);
        assert_eq!(s.sent, 3);
        s.said("/act".into());
        s.said("/speed fast".into());
        assert!(s.teaching);
        assert_eq!(s.model_speed, ModelSpeed::Thorough);
        event(
            &mut s,
            r#"{"type":"preferences","teaching":false,"model_speed":"fast"}"#,
        );
        assert!(!s.teaching);
        assert_eq!(s.model_speed, ModelSpeed::Fast);
        assert_eq!(s.confirmations[0].action_id, "a");
    }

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
    fn action_modes_survive_dry_run_reconnects_and_reused_ids() {
        let mut s = State::default();
        for (retry, mode) in [(0, Mode::Live), (1, Mode::DryRun)] {
            s.starting(Mode::Live, retry);
            s.event(Event::Connected {
                session_id: format!("connection-{retry}"),
            });
            s.event(Event::Action {
                action_id: "same-id".into(),
                action: Action::Key {
                    combo: "tab".into(),
                    repeat: 1,
                },
            });
            assert_eq!(s.actions.back().unwrap().mode, mode);
            s.event(Event::ActionResult {
                action_id: "same-id".into(),
                status: ActionStatus::Done,
                error: None,
            });
        }
        s.end(None);
        assert_eq!(s.closed_actions(), 2);
        assert_eq!(s.actions[0].mode, Mode::Live);
        assert_eq!(s.actions[1].mode, Mode::DryRun);
        for entry in &s.actions {
            assert_eq!(entry.status, Some(ActionStatus::Done));
        }
    }

    #[test]
    fn disconnect_seals_partial_speech_replies_and_unknown_actions() {
        let mut s = State::default();
        s.starting(Mode::Live, 0);
        let action = || Event::Action {
            action_id: "shared".into(),
            action: Action::Key {
                combo: "tab".into(),
                repeat: 1,
            },
        };
        let result = || Event::ActionResult {
            action_id: "shared".into(),
            status: ActionStatus::Done,
            error: None,
        };
        s.event(Event::Connected {
            session_id: "first".into(),
        });
        s.event(Event::UserText {
            text: "partial speech".into(),
            is_final: false,
        });
        s.event(Event::ModelText {
            text: "partial reply".into(),
            is_final: false,
        });
        s.event(action());
        assert_eq!((s.closed_lines(), s.closed_actions()), (0, 0));
        s.end(Some("disconnected".into()));
        assert_eq!(s.turn, Turn::Interrupted);
        assert_eq!((s.closed_lines(), s.closed_actions()), (2, 1));
        assert!(s.conversation.iter().all(|l| !l.is_final));
        assert_eq!(s.actions[0].status, None);
        assert!(!s.logs.iter().any(|line| line.contains("partial")));

        s.starting(Mode::Live, 1);
        s.event(Event::Connected {
            session_id: "second".into(),
        });
        s.event(result());
        assert_eq!(s.input_steps, 0);
        s.event(action());
        s.event(result());
        assert_eq!(s.input_steps, 1);
        assert_eq!(s.actions[0].status, None);
        assert_eq!(s.actions[1].status, Some(ActionStatus::Done));
        s.words(Speaker::Model, "new reply".into(), true);
        s.words(Speaker::User, "new speech".into(), true);
        s.words(Speaker::Model, "discard me".into(), false);
        s.event(Event::TurnDone);
        s.said("follow-up".into());
        assert_eq!((s.closed_lines(), s.closed_actions()), (2, 1));
        let rows: Vec<_> = s
            .conversation
            .iter()
            .map(|l| (l.text.as_str(), l.is_final))
            .collect();
        assert_eq!(
            rows,
            [
                ("partial speech", false),
                ("partial reply", false),
                ("new reply", true),
                ("new speech", true),
                ("follow-up", true)
            ]
        );
        s.starting(Mode::Live, 0);
        assert_eq!((s.closed_lines(), s.closed_actions()), (0, 0));
        assert!(s.conversation.is_empty() && s.actions.is_empty());
    }

    #[test]
    fn connection_boundaries_follow_bounded_history_eviction() {
        let mut s = State::default();
        s.starting(Mode::Live, 0);
        let append = |s: &mut State, i: usize| {
            s.words(Speaker::User, i.to_string(), true);
            s.event(Event::Action {
                action_id: i.to_string(),
                action: Action::Wait { duration_ms: 1 },
            });
            s.log(format!("client: {i}"));
        };
        for i in 0..HISTORY {
            append(&mut s, i);
        }
        s.starting(Mode::Live, 1);
        assert_eq!(s.connection_logs().count(), 1);
        for i in 1..=HISTORY + 1 {
            append(&mut s, i);
            let closed = HISTORY.saturating_sub(i);
            assert_eq!((s.closed_lines(), s.closed_actions()), (closed, closed));
            assert_eq!(s.connection_logs().count(), (i + 1).min(HISTORY));
        }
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
        event(&mut s, TOOL);
        event(&mut s, r#"{"type":"settled","action_id":"b"}"#);
        assert!(s.confirmations.is_empty());
        assert_eq!(s.tools[0].args["path"], "a");
        assert_eq!(s.status(), Status::WaitingForConfirmation);
        event(&mut s, r#"{"type":"tool_settled","number":7}"#);
        assert_eq!(s.status(), Status::Working);
        s.event(Event::Working { on: false });
        assert_eq!(s.status(), Status::Idle);
        s.event(question("c"));
        event(&mut s, TOOL);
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
    fn interrupted_previews_cannot_replace_words_in_a_new_turn() {
        let mut s = State::default();
        s.said("first".into());
        s.words(Speaker::Model, "pending".into(), false);
        s.words(Speaker::User, "aborted speech".into(), false);
        s.said("correction".into());
        s.event(Event::Cancelled {
            reason: "new_user_text".into(),
        });
        s.words(Speaker::Model, "updated".into(), true);
        s.words(Speaker::User, "next".into(), true);
        assert_eq!(
            s.conversation
                .iter()
                .map(|line| line.text.as_str())
                .collect::<Vec<_>>(),
            ["first", "correction", "updated", "next"]
        );
    }

    #[test]
    fn only_the_turn_boundary_ends_a_reply_and_does_not_resolve_an_approval() {
        let mut s = State::default();
        event(&mut s, r#"{"type":"connected","session_id":"a"}"#);
        s.said("看看".into());
        assert_eq!(s.turn, Turn::Waiting);
        event(
            &mut s,
            r#"{"type":"model_text","text":"先打开","final":true}"#,
        );
        s.event(Event::Working { on: true });
        s.event(Event::Working { on: false });
        assert_eq!(s.turn, Turn::Replying);
        s.event(question("a"));
        let answer = Command::Confirm {
            action_id: "a".into(),
            approved: true,
        };
        assert!(s.accepts(&answer));
        s.event(Event::TurnDone);
        assert_eq!(s.turn, Turn::Ended);
        assert_eq!(s.status(), Status::WaitingForConfirmation);
        s.event(Event::Settled {
            action_id: "a".into(),
        });
        assert!(!s.accepts(&answer));
        event(&mut s, TOOL);
        let reply = Command::ToolReply {
            number: 7,
            approved: false,
        };
        assert!(s.accepts(&reply));
        s.event(Event::ToolSettled { number: 7 });
        assert!(!s.accepts(&reply));
    }

    #[test]
    fn a_late_boundary_cannot_turn_a_stop_or_error_into_a_normal_end() {
        let mut s = State::default();
        s.said("one".into());
        s.event(Event::Cancelled {
            reason: "user_stop".into(),
        });
        s.event(Event::TurnDone);
        assert_eq!(s.turn, Turn::Stopped);
        s.said("two".into());
        s.event(Event::Cancelled {
            reason: "new_user_text".into(),
        });
        assert_eq!(s.turn, Turn::Waiting);
        s.event(Event::Error {
            message: "busy".into(),
        });
        s.event(Event::TurnDone);
        assert_eq!(s.turn, Turn::Failed);
        s.said("three".into());
        s.event(Event::Escalated {
            reason: "manual".into(),
        });
        s.event(Event::TurnDone);
        assert_eq!(s.turn, Turn::NeedsUser);
    }

    #[test]
    fn a_muted_or_missing_device_cannot_display_late_speech() {
        let mut s = State::default();
        for (available, on) in [(true, false), (false, true)] {
            s.event(Event::Mic {
                available: true,
                on: true,
            });
            s.event(Event::Hearing { speaking: true });
            assert!(s.speaking);
            s.event(Event::Mic { available, on });
            assert!(!s.speaking);
            s.event(Event::Hearing { speaking: true });
            assert!(!s.speaking && !s.mic_on);
        }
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
