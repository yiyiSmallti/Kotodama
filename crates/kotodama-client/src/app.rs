//! The app and the terminal speak different languages.

use std::sync::Arc;

use kotodama_client::capture::MicReceiver;
use kotodama_client::takeover::Trip;
use kotodama_client::ui::review_question;
use kotodama_client::watch::Watch;
use kotodama_client::UserInput;
use kotodama_proto::app::{Command, Event, Events, StopBy};
use kotodama_proto::{ActionResult, GatewayMsg, Point};

/// Preserve the island origin through the same FIFO as typed commands.
/// Reporting it on the overlay's UI thread would race the stdin reader.
pub fn island_input(input: UserInput) -> UserInput {
    match input {
        UserInput::Stop => UserInput::IslandStop { muted: false },
        UserInput::Listen(false) => UserInput::IslandStop { muted: true },
        other => other,
    }
}

#[test]
fn only_island_interrupts_get_an_origin_marker() {
    assert_eq!(
        island_input(UserInput::Stop),
        UserInput::IslandStop { muted: false }
    );
    assert_eq!(
        island_input(UserInput::Listen(false)),
        UserInput::IslandStop { muted: true }
    );
    assert_eq!(
        island_input(UserInput::Listen(true)),
        UserInput::Listen(true)
    );
    assert_eq!(input(br#"{"type":"stop"}"#).unwrap(), Some(UserInput::Stop));
    assert_eq!(
        input(br#"{"type":"listen","on":false}"#).unwrap(),
        Some(UserInput::Listen(false))
    );
    assert_eq!(
        input(br#"{"type":"speaker","on":false}"#).unwrap(),
        Some(UserInput::Speaker(false))
    );
    assert_eq!(
        island_input(UserInput::Speaker(true)),
        UserInput::Speaker(true)
    );
}

pub fn input(line: &[u8]) -> anyhow::Result<Option<UserInput>> {
    // Serde also accepts a sequence such as ["quit"] for a tagged enum.
    let line = std::str::from_utf8(line)?;
    anyhow::ensure!(line.trim_start().starts_with('{'), "expected a JSON object");
    Ok(Some(match serde_json::from_str(line)? {
        Command::Say { text } => UserInput::Text(text),
        Command::Submit { text, receipt } => UserInput::Submit { text, receipt },
        Command::Confirm {
            action_id,
            approved,
        } => UserInput::Confirm {
            action_id,
            approved,
        },
        Command::ToolReply { number, approved } => UserInput::WorkspaceReply { number, approved },
        Command::ContinueBudget => UserInput::ContinueBudget,
        Command::Stop => UserInput::Stop,
        Command::Listen { on } => UserInput::Listen(on),
        Command::Speaker { on } => UserInput::Speaker(on),
        Command::Quit => UserInput::Quit,
        Command::Unknown => return Ok(None),
    }))
}

/// Both interfaces see the same session, including changes made on the island.
pub struct App {
    pub island: Arc<dyn Watch>,
    pub events: Events,
}

impl App {
    /// Bind the live source before handing it to the session. The island
    /// and app then observe the same ordered mute and device transitions.
    pub fn bind_mic(&self, input: &mut MicReceiver) {
        let island = self.island.clone();
        let events = self.events.clone();
        input.on_status(move |available, on| {
            report_mic(island.as_ref(), &events, available, on);
        });
    }
}

fn report_mic(island: &dyn Watch, events: &Events, available: bool, on: bool) {
    let on = available && on;
    island.microphone(available, on);
    events.send(Event::Mic { available, on });
}

#[test]
fn binding_reports_real_input_state_before_connecting() {
    #[derive(Default)]
    struct Island(std::sync::Mutex<Vec<bool>>);
    impl Watch for Island {
        fn listening(&self, on: bool) {
            self.0.lock().unwrap().push(on);
        }
    }

    let island = Arc::new(Island::default());
    let app = App {
        island: island.clone(),
        events: Events::default(),
    };
    let (tx, mut input) = kotodama_client::capture::microphone_channel(1);
    tx.opened();
    app.bind_mic(&mut input);
    tx.closed();
    app.bind_mic(&mut input);
    assert_eq!(*island.0.lock().unwrap(), [true, false]);
}

impl Watch for App {
    fn told(&self, msg: &GatewayMsg) {
        self.island.told(msg);
        self.events.send(match msg {
            GatewayMsg::TextAccepted { receipt } => Event::TextAccepted { receipt: *receipt },
            GatewayMsg::BudgetNotice { tokens, percent } => Event::BudgetNotice {
                tokens: *tokens,
                percent: *percent,
            },
            GatewayMsg::Preferences {
                teaching,
                model_speed,
            } => Event::Preferences {
                teaching: *teaching,
                model_speed: *model_speed,
            },
            GatewayMsg::TokenUsage {
                tokens,
                budget_tokens,
            } => Event::TokenUsage {
                tokens: *tokens,
                budget_tokens: *budget_tokens,
            },
            GatewayMsg::Usage {
                elapsed_s,
                budget_s,
                actions,
                paused,
            } => Event::Usage {
                elapsed_s: *elapsed_s,
                budget_s: *budget_s,
                actions: *actions,
                paused: *paused,
            },
            GatewayMsg::Welcome { session_id, .. } => Event::Connected {
                session_id: session_id.clone(),
            },
            GatewayMsg::UserTranscript { text, is_final } => Event::UserText {
                text: text.clone(),
                is_final: *is_final,
            },
            GatewayMsg::AssistantText { text, is_final } => Event::ModelText {
                text: text.clone(),
                is_final: *is_final,
            },
            GatewayMsg::Vad { speaking, .. } => Event::Hearing {
                speaking: *speaking,
            },
            GatewayMsg::Action {
                action_id, action, ..
            } => Event::Action {
                action_id: action_id.clone(),
                action: action.clone(),
            },
            GatewayMsg::ConfirmAction {
                action_id,
                action,
                reason,
            } => {
                let (question, no, yes) = review_question(action, reason);
                Event::Confirm {
                    action_id: action_id.clone(),
                    action: action.clone(),
                    reason: reason.clone(),
                    question,
                    yes: yes.into(),
                    no: no.into(),
                }
            }
            GatewayMsg::Cancel { reason, .. } => Event::Cancelled {
                reason: reason.clone(),
            },
            GatewayMsg::TurnDone => Event::TurnDone,
            GatewayMsg::Escalate { reason, .. } => Event::Escalated {
                reason: reason.clone(),
            },
            GatewayMsg::Error {
                message,
                note: Some(note),
            } if kotodama_proto::direct_pause_summary(message).is_some() => Event::PausedTask {
                message: message.clone(),
                note: note.clone(),
            },
            GatewayMsg::Error { message, .. } => Event::Error {
                message: message.clone(),
            },
            _ => return,
        });
    }

    fn answered(&self, id: &str) {
        self.island.answered(id);
        self.events.send(Event::Settled {
            action_id: id.into(),
        });
    }

    fn microphone(&self, available: bool, on: bool) {
        report_mic(self.island.as_ref(), &self.events, available, on);
    }

    fn speaker(&self, available: bool, on: bool) {
        let on = available && on;
        self.island.speaker(available, on);
        self.events.send(Event::Speaker { available, on });
    }

    fn working(&self, on: bool) {
        self.island.working(on);
        self.events.send(Event::Working { on });
    }

    fn acting(&self, id: &str, action: &kotodama_proto::Action) {
        self.island.acting(id, action);
    }

    fn yielding(&self) {
        self.island.yielding();
    }

    fn result(&self, r: &ActionResult) {
        self.island.result(r);
        self.events.send(Event::ActionResult {
            action_id: r.action_id.clone(),
            status: r.status,
            error: r.error.clone(),
        });
    }

    fn tripped(&self, trip: Trip) {
        self.island.tripped(trip);
        let by = match trip {
            Trip::Escape => StopBy::Escape,
            Trip::MouseMoved { .. } => StopBy::Mouse,
            Trip::Once => return,
        };
        self.events.send(Event::Stopped { by });
    }

    fn spared(&self) {
        self.island.spared();
        self.events.send(Event::EscapeOnce);
    }

    fn mic(&self, level: f32) {
        self.island.mic(level);
    }
    fn voice(&self, level: f32, sounding: bool) {
        self.island.voice(level, sounding);
    }
    fn moved(&self, to: Point) {
        self.island.moved(to);
    }
    fn pressed(&self, at: Point) {
        self.island.pressed(at);
    }
    fn typed(&self) {
        self.island.typed();
    }
    fn make_way(&self, at: Point) -> bool {
        self.island.make_way(at)
    }
    fn passed(&self) {
        self.island.passed();
    }
    fn sent(&self) {
        self.island.sent();
    }
    fn island_stop(&self, muted: bool) {
        self.events.send(Event::IslandStop { muted });
    }
    fn text_after_stop(&self) {
        self.events.send(Event::TextDispatched);
    }
    fn ended(&self) {
        self.island.ended();
    }
}

/// Only look. Opening the devices may ask later, just as in the terminal.
#[cfg(target_os = "macos")]
pub fn permissions(events: &Events) {
    use kotodama_proto::app::Permission;
    use objc2::{class, msg_send, runtime::AnyObject};

    #[link(name = "CoreGraphics", kind = "framework")]
    unsafe extern "C" {
        fn CGPreflightScreenCaptureAccess() -> bool;
    }
    #[link(name = "ApplicationServices", kind = "framework")]
    unsafe extern "C" {
        fn AXIsProcessTrusted() -> u8;
    }
    #[link(name = "AVFoundation", kind = "framework")]
    unsafe extern "C" {
        static AVMediaTypeAudio: &'static AnyObject;
    }

    let report = |name, granted| events.send(Event::Permission { name, granted });
    unsafe {
        report(Permission::Screen, CGPreflightScreenCaptureAccess());
        report(Permission::Accessibility, AXIsProcessTrusted() != 0);
        let status: isize =
            msg_send![class!(AVCaptureDevice), authorizationStatusForMediaType: AVMediaTypeAudio];
        report(Permission::Microphone, status == 3); // AVAuthorizationStatusAuthorized
    }
}
