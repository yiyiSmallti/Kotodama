//! In-process scripted "model" for demos and end-to-end tests.
//!
//! It watches the video stream (tracking the newest frame) and turns typed
//! commands into actions, emitted one by one with a configurable delay so that
//! streaming, safety checks and barge-in can be exercised without a real model.
//!
//! Grammar (commands separated by `;`):
//! ```text
//! click X Y [right|middle] [x2|x3]    move X Y          drag X1 Y1 X2 Y2
//! scroll up|down|left|right N [X Y]   type TEXT         key COMBO [N]
//! wait MS                             say TEXT
//! ```

use std::collections::VecDeque;
use std::time::Duration;

use kotodama_proto::{Action, ModelInput, ModelOutput, MouseButton, Point, ScrollDirection};
use tokio::time::Instant;

use super::{BackendEnd, ModelEvent, ModelIn};

#[derive(Clone, Debug)]
pub struct MockConfig {
    /// Delay before the first output and between outputs of one plan.
    pub step_delay: Duration,
}

impl Default for MockConfig {
    fn default() -> Self {
        Self {
            step_delay: Duration::from_millis(30),
        }
    }
}

fn num(s: Option<&str>) -> Result<i32, String> {
    s.ok_or("missing number")?
        .parse()
        .map_err(|_| format!("not a number: {s:?}"))
}

/// Parses a command line into outputs (without ids).
pub fn parse_commands(line: &str) -> Result<Vec<Result<Action, String>>, String> {
    let mut out = Vec::new();
    for cmd in line.split(';').map(str::trim).filter(|c| !c.is_empty()) {
        let (head, rest) = cmd.split_once(' ').unwrap_or((cmd, ""));
        let mut it = rest.split_whitespace();
        let item = match head.to_ascii_lowercase().as_str() {
            "click" | "dclick" => {
                let at = Point::new(num(it.next())?, num(it.next())?);
                let mut button = MouseButton::Left;
                let mut count = if head.eq_ignore_ascii_case("dclick") {
                    2
                } else {
                    1
                };
                for t in it {
                    match t {
                        "right" => button = MouseButton::Right,
                        "middle" => button = MouseButton::Middle,
                        "x2" => count = 2,
                        "x3" => count = 3,
                        other => return Err(format!("unknown click option {other}")),
                    }
                }
                Ok(Action::Click {
                    at: Some(at),
                    button,
                    count,
                    modifiers: vec![],
                })
            }
            "move" => Ok(Action::MouseMove {
                to: Point::new(num(it.next())?, num(it.next())?),
            }),
            "drag" => Ok(Action::Drag {
                from: Point::new(num(it.next())?, num(it.next())?),
                to: Point::new(num(it.next())?, num(it.next())?),
                modifiers: vec![],
            }),
            "scroll" => {
                let direction = match it.next() {
                    Some("up") => ScrollDirection::Up,
                    Some("down") => ScrollDirection::Down,
                    Some("left") => ScrollDirection::Left,
                    Some("right") => ScrollDirection::Right,
                    other => return Err(format!("bad scroll direction {other:?}")),
                };
                let amount = num(it.next())?.max(1) as u32;
                let at = match (it.next(), it.next()) {
                    (Some(x), Some(y)) => Some(Point::new(num(Some(x))?, num(Some(y))?)),
                    _ => None,
                };
                Ok(Action::Scroll {
                    at,
                    direction,
                    amount,
                })
            }
            "type" => Ok(Action::TypeText {
                text: rest.to_string(),
            }),
            "key" => {
                let combo = it.next().ok_or("missing key")?.to_string();
                let repeat = it
                    .next()
                    .map(|n| num(Some(n)))
                    .transpose()?
                    .unwrap_or(1)
                    .max(1) as u32;
                Ok(Action::Key { combo, repeat })
            }
            "wait" => Ok(Action::Wait {
                duration_ms: num(it.next())?.max(0) as u64,
            }),
            "say" => Err(rest.to_string()), // Err(text) = speak, not an action
            other => return Err(format!("unknown command {other:?}")),
        };
        out.push(item);
    }
    Ok(out)
}

pub fn spawn(cfg: MockConfig, start: ModelInput, end: BackendEnd) {
    tokio::spawn(run(cfg, start, end));
}

async fn run(cfg: MockConfig, start: ModelInput, end: BackendEnd) {
    let BackendEnd {
        mut input,
        video,
        events,
    } = end;
    let session = match &start {
        ModelInput::SessionStart { session_id, .. } => session_id.clone(),
        _ => "unknown".into(),
    };
    let mut plan: VecDeque<ModelOutput> = VecDeque::new();
    let mut due: Option<Instant> = None;
    let mut last_frame: Option<u32> = None;
    let mut next_id = 0u64;
    let mut speech_started_us = 0u64;

    let send = |o: ModelOutput| {
        let events = events.clone();
        async move { events.send(ModelEvent::Output(o)).await.is_ok() }
    };

    loop {
        let sleep_until = due.unwrap_or_else(|| Instant::now() + Duration::from_secs(3600));
        tokio::select! {
            m = input.recv() => {
                let Some(m) = m else { break };
                let ModelIn::Control(c) = m else { continue }; // audio: no ASR in the mock
                match c {
                    ModelInput::UserText { text, .. } => {
                        match parse_commands(&text) {
                            Ok(items) => {
                                for item in items {
                                    plan.push_back(match item {
                                        Ok(action) => {
                                            next_id += 1;
                                            ModelOutput::Action { action_id: format!("{session}-m{next_id}"), action, frame_seq: last_frame }
                                        }
                                        Err(say) => ModelOutput::Text { text: say, is_final: true },
                                    });
                                }
                                plan.push_back(ModelOutput::TurnDone);
                            }
                            Err(e) => {
                                plan.push_back(ModelOutput::Text { text: format!("mock model: {e}"), is_final: true });
                                plan.push_back(ModelOutput::TurnDone);
                            }
                        }
                        due.get_or_insert(Instant::now() + cfg.step_delay);
                    }
                    ModelInput::SpeechStart { ts_us } => speech_started_us = ts_us,
                    ModelInput::SpeechEnd { ts_us } => {
                        let ms = ts_us.saturating_sub(speech_started_us) / 1000;
                        plan.push_back(ModelOutput::Text { text: format!("(mock model heard {ms} ms of speech; it has no ASR, type commands instead)"), is_final: true });
                        plan.push_back(ModelOutput::TurnDone);
                        due.get_or_insert(Instant::now() + cfg.step_delay);
                    }
                    ModelInput::Interrupt { .. } => {
                        plan.clear();
                        due = None;
                    }
                    ModelInput::SessionEnd => break,
                    _ => {}
                }
            }
            v = video.take() => {
                match v {
                    Some((frame, _)) => last_frame = Some(frame.seq),
                    None => break,
                }
            }
            _ = tokio::time::sleep_until(sleep_until), if due.is_some() => {
                if let Some(mut o) = plan.pop_front() {
                    if let ModelOutput::Action { frame_seq, .. } = &mut o {
                        *frame_seq = last_frame.or(*frame_seq);
                    }
                    if !send(o).await { return; }
                }
                due = if plan.is_empty() { None } else { Some(Instant::now() + cfg.step_delay) };
            }
        }
    }
    let _ = events.send(ModelEvent::Closed(None)).await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_batch() {
        let v = parse_commands(
            "click 10 20; type hello world; key ctrl+s 2; say done; scroll down 3 5 6",
        )
        .unwrap();
        assert_eq!(v.len(), 5);
        assert_eq!(
            v[0],
            Ok(Action::Click {
                at: Some(Point::new(10, 20)),
                button: MouseButton::Left,
                count: 1,
                modifiers: vec![]
            })
        );
        assert_eq!(
            v[1],
            Ok(Action::TypeText {
                text: "hello world".into()
            })
        );
        assert_eq!(
            v[2],
            Ok(Action::Key {
                combo: "ctrl+s".into(),
                repeat: 2
            })
        );
        assert_eq!(v[3], Err("done".into()));
        assert_eq!(
            v[4],
            Ok(Action::Scroll {
                at: Some(Point::new(5, 6)),
                direction: ScrollDirection::Down,
                amount: 3
            })
        );
        assert!(parse_commands("fly 1 2").is_err());
        assert!(parse_commands("click 1").is_err());
    }
}
