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
//! speak MS [TEXT]   hum for that long, as if saying TEXT
//! hear TEXT         pretend the user said TEXT
//! crop X Y W H      request a 1:1 crop of a stream rectangle (waits for it)
//! cclick X Y        click at crop pixels of the last crop received
//! escalate REASON   hand over to the slow brain / a human
//! ```

use std::collections::VecDeque;
use std::time::Duration;

use kotodama_proto::{
    Action, AudioChunk, ModelInput, ModelOutput, MouseButton, Point, Rect, ScrollDirection,
};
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

/// One step of a mock plan.
#[derive(Clone, Debug, PartialEq)]
pub enum Step {
    Act(Action),
    /// An action whose points are crop pixels of the last crop received.
    ActInCrop(Action),
    Say(String),
    /// Milliseconds of speech, and what it says.
    Speak(u32, String),
    /// What the user is supposed to have said.
    Hear(String),
    Crop(Rect),
    Escalate(String),
}

/// Parses a command line into plan steps.
pub fn parse_commands(line: &str) -> Result<Vec<Step>, String> {
    let mut out = Vec::new();
    for cmd in line.split(';').map(str::trim).filter(|c| !c.is_empty()) {
        let (head, rest) = cmd.split_once(' ').unwrap_or((cmd, ""));
        let mut it = rest.split_whitespace();
        let item: Result<Action, String> = match head.to_ascii_lowercase().as_str() {
            "crop" => {
                let (x, y) = (num(it.next())?, num(it.next())?);
                let (w, h) = (num(it.next())?, num(it.next())?);
                out.push(Step::Crop(Rect::new(
                    x,
                    y,
                    w.max(1) as u32,
                    h.max(1) as u32,
                )));
                continue;
            }
            "cclick" => {
                out.push(Step::ActInCrop(Action::Click {
                    at: Some(Point::new(num(it.next())?, num(it.next())?)),
                    button: MouseButton::Left,
                    count: 1,
                    modifiers: vec![],
                }));
                continue;
            }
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
            "say" => {
                out.push(Step::Say(rest.to_string()));
                continue;
            }
            "speak" => {
                let ms = num(it.next())?.clamp(1, 60_000) as u32;
                let text = rest.split_once(' ').map_or("", |(_, t)| t.trim());
                out.push(Step::Speak(ms, text.to_string()));
                continue;
            }
            "hear" => {
                out.push(Step::Hear(rest.to_string()));
                continue;
            }
            "escalate" => {
                out.push(Step::Escalate(rest.to_string()));
                continue;
            }
            other => return Err(format!("unknown command {other:?}")),
        };
        out.push(Step::Act(item?));
    }
    Ok(out)
}

/// Sample rate of the mock's voice; most speech models use this one.
const VOICE_RATE: u32 = 24_000;

/// `ms` of humming in syllables, in chunks of 100 ms like a speech model's.
fn hum(ms: u32, first_seq: u32) -> Vec<AudioChunk> {
    let total = (VOICE_RATE as u64 * ms as u64 / 1000) as usize;
    let samples: Vec<i16> = (0..total)
        .map(|i| {
            let t = i as f32 / VOICE_RATE as f32;
            let left = (total - i) as f32 / VOICE_RATE as f32;
            let tau = std::f32::consts::TAU;
            // Four syllables a second, not all of them equally loud.
            let beat = (0.5 - 0.5 * (tau * 4.0 * t).cos()) * (0.75 + 0.25 * (tau * 0.7 * t).sin());
            let tone = [1.0, 0.5, 0.35, 0.2]
                .iter()
                .enumerate()
                .map(|(n, a)| a * (tau * 180.0 * (n + 1) as f32 * t).sin())
                .sum::<f32>();
            let fade = (t.min(left) / 0.03).min(1.0);
            (tone * beat * fade * 0.25 * i16::MAX as f32) as i16
        })
        .collect();
    samples
        .chunks(VOICE_RATE as usize / 10)
        .enumerate()
        .map(|(i, c)| AudioChunk {
            seq: first_seq + i as u32,
            ts_us: i as u64 * 100_000,
            sample_rate: VOICE_RATE,
            channels: 1,
            samples: c.to_vec(),
        })
        .collect()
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
    let mut plan: VecDeque<Step> = VecDeque::new();
    let mut due: Option<Instant> = None;
    let mut last_frame: Option<u32> = None;
    let mut next_id = 0u64;
    let mut last_interrupt = 0u64;
    let mut next_audio = 0u32;
    let mut speech_started_us = 0u64;
    // A requested crop the plan waits for, and the last crop received.
    let mut waiting_crop: Option<String> = None;
    let mut last_crop: Option<String> = None;

    let send = |o: ModelOutput| {
        let events = events.clone();
        async move { events.send(ModelEvent::Output(o)).await.is_ok() }
    };

    loop {
        let sleep_until = due.unwrap_or_else(|| Instant::now() + Duration::from_secs(3600));
        tokio::select! {
            m = input.recv() => {
                let Some(m) = m else { break };
                let ModelIn::Control(c) = m else { continue }; // audio / crop images: the mock is blind
                match c {
                    ModelInput::UserText { text, .. } => {
                        match parse_commands(&text) {
                            Ok(steps) => plan.extend(steps),
                            Err(e) => plan.push_back(Step::Say(format!("mock model: {e}"))),
                        }
                        if waiting_crop.is_none() {
                            due.get_or_insert(Instant::now() + cfg.step_delay);
                        }
                    }
                    ModelInput::SpeechStart { ts_us } => speech_started_us = ts_us,
                    ModelInput::SpeechEnd { ts_us } => {
                        let ms = ts_us.saturating_sub(speech_started_us) / 1000;
                        plan.push_back(Step::Say(format!("(mock model heard {ms} ms of speech; it has no ASR, type commands instead)")));
                        if waiting_crop.is_none() {
                            due.get_or_insert(Instant::now() + cfg.step_delay);
                        }
                    }
                    ModelInput::Crop(info) if waiting_crop.as_deref() == Some(info.req_id.as_str()) => {
                        waiting_crop = None;
                        last_crop = Some(info.req_id);
                        due = (!plan.is_empty()).then(|| Instant::now() + cfg.step_delay);
                    }
                    ModelInput::CropFailed { req_id, error } if waiting_crop.as_deref() == Some(req_id.as_str()) => {
                        waiting_crop = None;
                        if !send(ModelOutput::Text { text: format!("crop failed: {error}"), is_final: true }).await { return; }
                        due = (!plan.is_empty()).then(|| Instant::now() + cfg.step_delay);
                    }
                    ModelInput::Interrupt { interrupt_id, .. } => {
                        last_interrupt = interrupt_id;
                        plan.clear();
                        due = None;
                        waiting_crop = None;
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
                let out = match plan.pop_front() {
                    Some(step @ (Step::Act(_) | Step::ActInCrop(_))) => {
                        next_id += 1;
                        let (action, crop) = match step {
                            Step::Act(a) => (a, None),
                            Step::ActInCrop(a) => (a, last_crop.clone()),
                            _ => unreachable!(),
                        };
                        Some(ModelOutput::Action { action_id: format!("{session}-m{next_id}"), action, frame_seq: last_frame, crop, after_interrupt: Some(last_interrupt) })
                    }
                    Some(Step::Say(text)) => Some(ModelOutput::Text { text, is_final: true }),
                    Some(Step::Speak(ms, text)) => {
                        if !text.is_empty() && !send(ModelOutput::Text { text, is_final: true }).await {
                            return;
                        }
                        // All at once: speech comes faster than it is spoken.
                        for chunk in hum(ms, next_audio) {
                            next_audio = chunk.seq + 1;
                            if events.send(ModelEvent::Audio(chunk)).await.is_err() {
                                return;
                            }
                        }
                        None
                    }
                    Some(Step::Hear(text)) => Some(ModelOutput::UserTranscript { text, is_final: true }),
                    Some(Step::Escalate(reason)) => Some(ModelOutput::Escalate {
                        reason,
                        context: Some(serde_json::json!({ "frame_seq": last_frame })),
                    }),
                    Some(Step::Crop(rect)) => {
                        next_id += 1;
                        let req_id = format!("{session}-c{next_id}");
                        waiting_crop = Some(req_id.clone());
                        Some(ModelOutput::RequestCrop { req_id, rect, frame_seq: last_frame })
                    }
                    None => None,
                };
                if let Some(o) = out {
                    if !send(o).await { return; }
                }
                due = if waiting_crop.is_some() {
                    None
                } else if plan.is_empty() {
                    // End of the plan: the turn is over.
                    if !send(ModelOutput::TurnDone { after_interrupt: Some(last_interrupt) }).await { return; }
                    None
                } else {
                    Some(Instant::now() + cfg.step_delay)
                };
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
            Step::Act(Action::Click {
                at: Some(Point::new(10, 20)),
                button: MouseButton::Left,
                count: 1,
                modifiers: vec![]
            })
        );
        assert_eq!(
            v[1],
            Step::Act(Action::TypeText {
                text: "hello world".into()
            })
        );
        assert_eq!(
            v[2],
            Step::Act(Action::Key {
                combo: "ctrl+s".into(),
                repeat: 2
            })
        );
        assert_eq!(v[3], Step::Say("done".into()));
        assert_eq!(
            v[4],
            Step::Act(Action::Scroll {
                at: Some(Point::new(5, 6)),
                direction: ScrollDirection::Down,
                amount: 3
            })
        );
        assert_eq!(
            parse_commands("crop 1 2 30 40; cclick 5 6").unwrap(),
            vec![
                Step::Crop(Rect::new(1, 2, 30, 40)),
                Step::ActInCrop(Action::Click {
                    at: Some(Point::new(5, 6)),
                    button: MouseButton::Left,
                    count: 1,
                    modifiers: vec![]
                })
            ]
        );
        assert_eq!(
            parse_commands("hear open the mail; speak 800 On it. ; speak 50").unwrap(),
            vec![
                Step::Hear("open the mail".into()),
                Step::Speak(800, "On it.".into()),
                Step::Speak(50, String::new()),
            ]
        );
        assert!(parse_commands("speak up").is_err());
        assert!(parse_commands("fly 1 2").is_err());
        assert!(parse_commands("click 1").is_err());
    }

    #[test]
    fn hums_in_chunks() {
        let v = hum(250, 7);
        let lens: Vec<usize> = v.iter().map(|c| c.samples.len()).collect();
        assert_eq!(lens, [2400, 2400, 1200]);
        assert_eq!(v.iter().map(|c| c.seq).collect::<Vec<_>>(), [7, 8, 9]);
        assert_eq!(v.iter().map(AudioChunk::duration_us).sum::<u64>(), 250_000);
        let loudest = v.iter().flat_map(|c| &c.samples).map(|s| s.abs()).max();
        assert!((4_000..20_000).contains(&loudest.unwrap()), "{loudest:?}");
        // Neither end clicks.
        assert_eq!(v[0].samples[0], 0);
        assert!(v[2].samples[1199].abs() < 50);
    }
}
