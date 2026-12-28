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
//! point X Y                           note X Y TEXT     clear [ID]
//! circle X1 Y1 X2 Y2                  highlight X1 Y1 X2 Y2
//! arrow X1 Y1 X2 Y2                   draw X1 Y1 X2 Y2 [X3 Y3 ...]
//! annotate JSON     annotation object with optional id, color and ttl_ms
//! intent NAME       label the next action, e.g. intent send_message
//! ```
//! Annotations use stream pixels, never move the mouse, and stay until cleared
//! unless a duration is supplied.
//!
//! A separate, offline phrasebook accepts one example per message. Try
//! "怎么开始" or "How do I get started?" in a session. It can only describe a
//! shortcut or mark a named screen region. It never interprets screen content.

mod phrases;

use std::collections::VecDeque;
use std::time::Duration;

use kotodama_proto::{
    Action, Annotation, AnnotationKind, AudioChunk, ModelInput, ModelOutput, MouseButton, Point,
    Rect, ScrollDirection, Size,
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
    Annotation(Annotation),
    Intent(String),
    Say(String),
    /// Milliseconds of speech, and what it says.
    Speak(u32, String),
    /// What the user is supposed to have said.
    Hear(String),
    Crop(Rect),
    Escalate(String),
}

fn split_word(input: &str) -> (&str, &str) {
    input.split_once(char::is_whitespace).unwrap_or((input, ""))
}

fn mark(kind: AnnotationKind, mut args: &str) -> Result<Annotation, String> {
    let mut annotation = Annotation {
        kind,
        ..Default::default()
    };
    if kind == AnnotationKind::Clear {
        if args.contains(char::is_whitespace) {
            return Err("expected clear [ID]".into());
        }
        annotation.id = args.into();
        return Ok(annotation);
    }
    while !args.is_empty() {
        if annotation.points.len() == 128 {
            return Err("too many annotation points".into());
        }
        let (x, tail) = split_word(args);
        let (y, tail) = split_word(tail.trim_start());
        annotation
            .points
            .push(Point::new(num(Some(x))?, num(Some(y))?));
        args = tail.trim_start();
        if kind == AnnotationKind::Note {
            annotation.text = args.into();
            break;
        }
    }
    Ok(annotation)
}

// Let the JSON decoder find the end of the object. A semicolon in a note
// belongs to the note, even when more commands follow the object.
fn raw_annotation(input: &str) -> Result<(Annotation, &str), String> {
    let input = input.trim_start();
    if !input.starts_with('{') {
        return Err("expected annotate { ... }".into());
    }
    let mut objects = serde_json::Deserializer::from_str(input).into_iter::<Annotation>();
    let annotation = objects
        .next()
        .ok_or("missing annotation")?
        .map_err(|e| format!("invalid annotation: {e}"))?;
    let tail = input[objects.byte_offset()..].trim_start();
    let rest = match tail {
        "" => "",
        _ => tail
            .strip_prefix(';')
            .ok_or("unexpected text after annotation")?,
    };
    Ok((annotation, rest))
}

// Standalone parsing has no session geometry. Still enforce the protocol's
// shape, text, style and nonnegative coordinate checks.
const UNBOUNDED: Size = Size::new(u32::MAX, u32::MAX);

/// Parses a command line into plan steps.
pub fn parse_commands(line: &str) -> Result<Vec<Step>, String> {
    parse_for_stream(line, UNBOUNDED)
}

fn parse_for_stream(mut line: &str, size: Size) -> Result<Vec<Step>, String> {
    let mut out = Vec::new();
    while !line.is_empty() {
        let input = line.trim_start();
        let (cmd, tail) = input.split_once(';').unwrap_or((input, ""));
        line = tail;
        if cmd.is_empty() {
            continue;
        }
        let (head, rest) = split_word(cmd.trim_end());
        let mut it = rest.split_whitespace();
        let item: Result<Action, String> = match head.to_ascii_lowercase().as_str() {
            "intent" => {
                let name = rest.trim_start();
                if name.len() > 128
                    || !name.as_bytes().first().is_some_and(u8::is_ascii_lowercase)
                    || !name
                        .bytes()
                        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
                {
                    return Err("expected intent NAME, e.g. intent send_message".into());
                }
                out.push(Step::Intent(name.into()));
                continue;
            }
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
            other => {
                let args = rest.trim_start();
                let annotation = match other {
                    "point" => mark(AnnotationKind::Point, args)?,
                    "circle" => mark(AnnotationKind::Circle, args)?,
                    "arrow" => mark(AnnotationKind::Arrow, args)?,
                    "highlight" => mark(AnnotationKind::Highlight, args)?,
                    "draw" => mark(AnnotationKind::Draw, args)?,
                    "note" => mark(AnnotationKind::Note, args)?,
                    "clear" => mark(AnnotationKind::Clear, args)?,
                    "annotate" => {
                        let (annotation, tail) = raw_annotation(&input[head.len()..])?;
                        line = tail;
                        annotation
                    }
                    _ => return Err(phrases::help(cmd).into()),
                };
                annotation.validate(size)?;
                out.push(Step::Annotation(annotation));
                continue;
            }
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

// References to "it" are resolved at dispatch, after earlier marks actually
// leave the queue. An interrupted plan must not change the remembered mark.
enum Queued {
    Command(Step),
    Example(phrases::Example),
}

async fn run(cfg: MockConfig, start: ModelInput, end: BackendEnd) {
    let BackendEnd {
        mut input,
        video,
        events,
    } = end;
    let (session, size, platform) = match start {
        ModelInput::SessionStart {
            session_id, stream, ..
        } => (session_id, stream.geometry.stream, stream.platform),
        _ => ("unknown".into(), UNBOUNDED, String::new()),
    };
    let mut examples = phrases::Examples::default();
    let mut plan: VecDeque<Queued> = VecDeque::new();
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
                        if let Some(example) = phrases::parse(&text) {
                            plan.push_back(Queued::Example(example));
                        } else {
                            match parse_for_stream(&text, size) {
                                Ok(steps) => plan.extend(steps.into_iter().map(Queued::Command)),
                                Err(e) => plan.push_back(Queued::Command(Step::Say(format!("mock model: {e}")))),
                            }
                        }
                        if waiting_crop.is_none() {
                            due.get_or_insert(Instant::now() + cfg.step_delay);
                        }
                    }
                    ModelInput::SpeechStart { ts_us } => speech_started_us = ts_us,
                    ModelInput::SpeechEnd { ts_us } => {
                        let ms = ts_us.saturating_sub(speech_started_us) / 1000;
                        plan.push_back(Queued::Command(Step::Say(format!("(mock model heard {ms} ms of speech; it has no ASR, type commands instead)"))));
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
                    ModelInput::Interrupt { interrupt_id, reason, .. } => {
                        last_interrupt = interrupt_id;
                        // A correction may refer to a mark already shown. An
                        // explicit stop clears the overlay and ends that context.
                        if !matches!(reason.as_str(), "new_user_text" | "barge_in") {
                            examples.forget();
                        }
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
                let step = match plan.pop_front() {
                    Some(Queued::Example(example)) => {
                        let (mark, text) = examples.reply(example, size, &platform);
                        if let Some(mark) = mark {
                            plan.push_front(Queued::Command(Step::Say(text)));
                            Some(Step::Annotation(mark))
                        } else {
                            Some(Step::Say(text))
                        }
                    }
                    Some(Queued::Command(step)) => {
                        if let Step::Annotation(mark) = &step {
                            examples.script_mark(mark);
                        }
                        Some(step)
                    }
                    None => None,
                };
                let out = match step {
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
                    Some(Step::Annotation(annotation)) => Some(ModelOutput::Annotation {
                        annotation,
                        after_interrupt: last_interrupt,
                    }),
                    Some(Step::Intent(intent)) => Some(ModelOutput::Intent {
                        intent,
                        after_interrupt: last_interrupt,
                    }),
                    Some(Step::Speak(ms, text)) => {
                        if !text.is_empty() && !send(ModelOutput::Text { text, is_final: true }).await {
                            return;
                        }
                        // All at once: speech comes faster than it is spoken.
                        for chunk in hum(ms, next_audio) {
                            next_audio = chunk.seq + 1;
                            if events.send(ModelEvent::Audio { audio_epoch: Some(last_interrupt), chunk }).await.is_err() {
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
    use crate::model::{link_pair, ModelLink};
    use kotodama_proto::{StreamConfig, StreamGeometry, PROTOCOL_VERSION};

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
    fn parses_marks_in_stream_pixels() {
        let steps = parse_commands(
            "POINT 0 1; circle 0 1 2 3; arrow 0 1 2 3; highlight 0 1 2 3; \
             draw 0 1 2 3 4 5; note  0  1   点击  Save Now; clear tip; clear",
        )
        .unwrap();
        let points = [Point::new(0, 1), Point::new(2, 3), Point::new(4, 5)];
        let expected = [
            (AnnotationKind::Point, 1, "", ""),
            (AnnotationKind::Circle, 2, "", ""),
            (AnnotationKind::Arrow, 2, "", ""),
            (AnnotationKind::Highlight, 2, "", ""),
            (AnnotationKind::Draw, 3, "", ""),
            (AnnotationKind::Note, 1, "", "点击  Save Now"),
            (AnnotationKind::Clear, 0, "tip", ""),
            (AnnotationKind::Clear, 0, "", ""),
        ];
        assert_eq!(steps.len(), expected.len());
        for (step, (kind, count, id, text)) in steps.into_iter().zip(expected) {
            assert_eq!(
                step,
                Step::Annotation(Annotation {
                    kind,
                    points: points[..count].to_vec(),
                    id: id.into(),
                    text: text.into(),
                    ..Default::default()
                })
            );
        }
    }

    #[test]
    fn parses_styled_annotation_and_intent() {
        let steps = parse_commands(
            r##"annotate {"kind":"note","id":"tip","points":[{"x":1,"y":2}],
                "text":"保存; clear","color":"#32ABCD","ttl_ms":500}; intent send_message; click 1 2"##,
        )
        .unwrap();
        assert_eq!(steps.len(), 3);
        assert_eq!(
            steps[0],
            Step::Annotation(Annotation {
                kind: AnnotationKind::Note,
                id: "tip".into(),
                points: vec![Point::new(1, 2)],
                text: "保存; clear".into(),
                color: "#32ABCD".into(),
                ttl_ms: 500,
            })
        );
        assert_eq!(steps[1], Step::Intent("send_message".into()));
        assert!(matches!(steps[2], Step::Act(Action::Click { .. })));
    }

    #[test]
    fn rejects_malformed_marks_and_intents() {
        for command in [
            "point 1",
            "point 1 2 3 4",
            "circle 0 0",
            "arrow 1 2 3 4 extra",
            "highlight -1 0 2 3",
            "draw 1 2",
            "draw 1 2 3 4 5",
            "note 1 2   ",
            "clear a b",
            "annotate {",
            "annotate []",
            r#"annotate {"kind":"clear"} extra"#,
            r#"annotate {"kind":"point"}"#,
            r#"annotate {"kind":"clear","color":"red"}"#,
            "intent",
            "intent send message",
            "intent _send",
            "intent Send",
            "intent send!",
            &format!("intent {}", "a".repeat(129)),
            &format!("draw {}", "1 2 ".repeat(129)),
            &format!("note 0 0 {}", "文".repeat(257)),
        ] {
            assert!(parse_commands(command).is_err(), "{command}");
        }
        assert!(parse_commands(&format!("draw {}", "1 2 ".repeat(128))).is_ok());
        let help = parse_commands("请帮我找到保存按钮").unwrap_err();
        assert!(help.contains("设置 → 模型") && help.contains("point"));
    }

    fn mock_session(size: Size, platform: &str) -> ModelLink {
        let (link, end) = link_pair(8);
        let start = ModelInput::SessionStart {
            session_id: "demo".into(),
            protocol: PROTOCOL_VERSION,
            stream: StreamConfig {
                geometry: StreamGeometry::new(Size::new(640, 480), size),
                max_fps: 10.0,
                idle_fps: 1.0,
                audio: None,
                platform: platform.into(),
            },
            instructions: None,
        };
        spawn(
            MockConfig {
                step_delay: Duration::ZERO,
            },
            start,
            end,
        );
        link
    }

    fn user(text: &str) -> ModelIn {
        ModelIn::Control(ModelInput::UserText {
            text: text.into(),
            ts_us: 0,
        })
    }

    async fn next(link: &mut ModelLink) -> ModelOutput {
        match tokio::time::timeout(Duration::from_secs(2), link.events.recv()).await {
            Ok(Some(ModelEvent::Output(output))) => output,
            other => panic!("expected mock output, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn mock_checks_bounds_and_tags_outputs_after_interrupt() {
        let mut link = mock_session(Size::new(32, 24), "");
        // An invalid mark rejects the entire batch, including the earlier action.
        link.input
            .send(user("click 1 1; point 32 0"))
            .await
            .unwrap();
        assert!(matches!(
            next(&mut link).await,
            ModelOutput::Text { is_final: true, .. }
        ));
        assert_eq!(
            next(&mut link).await,
            ModelOutput::TurnDone {
                after_interrupt: Some(0)
            }
        );

        // While waiting for a crop, old marks and intent must stay queued
        // and then be discarded together when the interrupt arrives.
        link.input
            .send(user("crop 0 0 2 2; clear; intent purchase"))
            .await
            .unwrap();
        assert!(matches!(
            next(&mut link).await,
            ModelOutput::RequestCrop { .. }
        ));
        link.input
            .send(ModelIn::Control(ModelInput::Interrupt {
                ts_us: 1,
                reason: "stop".into(),
                interrupt_id: 7,
            }))
            .await
            .unwrap();
        link.input
            .send(user("point 31 23; intent send_message"))
            .await
            .unwrap();
        for output in [
            ModelOutput::Annotation {
                annotation: Annotation {
                    kind: AnnotationKind::Point,
                    points: vec![Point::new(31, 23)],
                    ..Default::default()
                },
                after_interrupt: 7,
            },
            ModelOutput::Intent {
                intent: "send_message".into(),
                after_interrupt: 7,
            },
            ModelOutput::TurnDone {
                after_interrupt: Some(7),
            },
        ] {
            assert_eq!(next(&mut link).await, output);
        }
    }

    // Consume a complete turn, rejecting any action, intent, audio, extra mark
    // or unexpected output, even if it arrives after the explanation.
    async fn phrase(link: &mut ModelLink, text: &str, epoch: u64) -> (Option<Annotation>, String) {
        link.input.send(user(text)).await.unwrap();
        let mut output = next(link).await;
        let mut mark = None;
        if let ModelOutput::Annotation {
            annotation,
            after_interrupt,
        } = output
        {
            assert_eq!(after_interrupt, epoch);
            mark = Some(annotation);
            output = next(link).await;
        }
        let ModelOutput::Text {
            text,
            is_final: true,
        } = output
        else {
            panic!("expected an explanation, got {output:?}");
        };
        assert_eq!(
            next(link).await,
            ModelOutput::TurnDone {
                after_interrupt: Some(epoch)
            }
        );
        (mark, text)
    }

    #[tokio::test]
    async fn follow_up_replaces_only_the_last_emitted_mark() {
        let size = Size::new(321, 179);
        let mut link = mock_session(size, "macOS 15");
        assert!(phrase(&mut link, "把它移到左下角", 0).await.0.is_none());
        let circle = phrase(&mut link, "帮我圈出屏幕右上角", 0).await.0.unwrap();
        assert_eq!(circle.kind, AnnotationKind::Circle);
        assert!(!circle.id.is_empty());
        assert!(circle.points.iter().all(|p| p.x > 240 && p.y < 45));
        let arrow = phrase(&mut link, "用箭头指向屏幕中间", 0).await.0.unwrap();
        assert_eq!(arrow.kind, AnnotationKind::Arrow);
        assert_ne!(arrow.id, circle.id);
        assert_eq!(arrow.points[1], Point::new(160, 89));
        let (mark, tip) = phrase(&mut link, "How do I copy?", 0).await;
        assert!(mark.is_none() && tip.contains("Command+C"));

        // A new mark in an interrupted queue must not become the referent.
        link.input.send(user("crop 0 0 2 2")).await.unwrap();
        assert!(matches!(
            next(&mut link).await,
            ModelOutput::RequestCrop { .. }
        ));
        link.input
            .send(user("Highlight the top left"))
            .await
            .unwrap();
        link.input
            .send(ModelIn::Control(ModelInput::Interrupt {
                ts_us: 1,
                reason: "new_user_text".into(),
                interrupt_id: 3,
            }))
            .await
            .unwrap();
        let moved = phrase(&mut link, "把它移到左下角", 3).await.0.unwrap();
        assert_eq!((&moved.id, moved.kind), (&arrow.id, arrow.kind));
        assert!(moved.points[1].x < 80 && moved.points[1].y > 134);
        let moved_again = phrase(&mut link, "Move it to the upper-right corner.", 3)
            .await
            .0
            .unwrap();
        assert_eq!(moved_again.id, arrow.id);
        assert!(moved_again.points[1].x > 240 && moved_again.points[1].y < 45);
        for mark in [circle, arrow, moved, moved_again] {
            mark.validate(size).unwrap();
        }
        assert_eq!(
            phrase(&mut link, "清除标注", 3).await.0,
            Some(Annotation::default())
        );
        let (mark, tip) = phrase(&mut link, "Move it to the center", 3).await;
        assert!(mark.is_none() && tip.contains("first"));
    }

    #[tokio::test]
    async fn english_examples_keep_the_reference_inside_one_session() {
        let size = Size::new(108, 241);
        let mut link = mock_session(size, "linux");
        let circle = phrase(&mut link, "Circle the top right", 0)
            .await
            .0
            .unwrap();
        let mut other = mock_session(size, "linux");
        assert!(phrase(&mut other, "Move it to the bottom left", 0)
            .await
            .0
            .is_none());
        let moved = phrase(&mut link, "Move it to the bottom left", 0)
            .await
            .0
            .unwrap();
        assert_eq!(moved.id, circle.id);
        assert_eq!(moved.kind, AnnotationKind::Circle);
        assert!(moved.points.iter().all(|p| p.x < 27 && p.y > 180));
        let arrow = phrase(&mut link, "Draw an arrow to the center", 0)
            .await
            .0
            .unwrap();
        assert_eq!(arrow.points[1], Point::new(54, 120));
        link.input
            .send(ModelIn::Control(ModelInput::Interrupt {
                ts_us: 2,
                reason: "user_stop".into(),
                interrupt_id: 1,
            }))
            .await
            .unwrap();
        assert!(phrase(&mut link, "Move it to the center", 1)
            .await
            .0
            .is_none());
        assert!(phrase(&mut link, "Highlight the center", 1)
            .await
            .0
            .is_some());
        assert_eq!(
            phrase(&mut link, "Clear all annotations", 1).await.0,
            Some(Annotation::default())
        );
        assert!(phrase(&mut link, "Move it to the center", 1)
            .await
            .0
            .is_none());
    }

    #[tokio::test]
    async fn offline_help_and_unsupported_tasks_do_not_act() {
        let mut link = mock_session(Size::new(200, 300), "windows");
        let (_, help) = phrase(&mut link, "怎么开始？", 0).await;
        assert!(help.contains("离线") && help.contains("不能") && help.contains("圈出"));
        let (_, help) = phrase(&mut link, "How do I get started?", 0).await;
        assert!(help.contains("offline") && help.contains("cannot") && help.contains("Circle"));
        for request in [
            "帮我圈出保存按钮",
            "帮我圈出屏幕右上角，然后点击",
            "帮我打开浏览器",
            "用箭头指向屏幕中间; click 1 2",
            "怎么复制并发送给同事",
            "Move the mouse to the bottom left",
            "Circle the top right and delete it",
            "Click the save button",
            "How do I save and send it?",
            "Move it to the center; key ctrl+s",
            "Clear annotations; click 10 20",
        ] {
            assert!(phrase(&mut link, request, 0).await.0.is_none(), "{request}");
        }
        let (mark, text) = phrase(&mut link, "怎么保存", 0).await;
        assert!(mark.is_none() && text.contains("Ctrl+S") && !text.contains("Command"));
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
