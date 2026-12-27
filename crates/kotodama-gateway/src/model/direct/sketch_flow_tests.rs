use super::tests::{frame, session};
use super::{ModelInput, ModelOutput, ModelSpeed, Request, Session};
use kotodama_proto::AnnotationKind;
use serde_json::{json, Value};

const SPOKEN: &str = "直接在屏幕上画一只兔子。";
const TYPED: &str = "画一只兔子";
const RABBIT: &str = r#"{"paths":["E50 64 20 16","M40 50 Q20 5 35 10 Q42 14 43 50 Z"]}"#;

fn input(text: &str) -> ModelInput {
    ModelInput::UserText {
        text: text.into(),
        ts_us: 1,
    }
}

#[test]
fn compact_paths_keep_the_same_output_contract_and_standing_rules() {
    for speed in [ModelSpeed::Fast, ModelSpeed::Balanced, ModelSpeed::Thorough] {
        let mut state = session();
        state.speed = speed;
        state.flash = true;
        state.control(input(TYPED), &mut vec![]).unwrap();
        let Some(Request::Sketch { system, .. }) = state.request() else {
            panic!()
        };
        let expected = if speed == ModelSpeed::Thorough {
            super::sketch::SYSTEM
        } else {
            super::sketch::COMPACT
        };
        assert!(system.starts_with(expected));
        assert!(system.contains("Use the staging desktop only"));
        assert!(system.contains(r#"{"paths":[]}"#));
    }
}

fn expect_sketch(state: &mut Session, goal: &str) {
    // Deliberately match every field: even a cached screenshot must stay out.
    let Some(Request::Sketch {
        system,
        user,
        speed,
    }) = state.request()
    else {
        panic!("expected a text-only sketch request for {goal}")
    };
    assert!(system.contains("paths"));
    assert_eq!(user, goal);
    assert_eq!(speed, state.speed);
    assert!(state.request().is_none());
}

#[test]
fn flash_spoken_and_typed_sketch_finish_with_marks_and_no_desktop_input() {
    for (goal, spoken) in [(SPOKEN, true), (TYPED, false)] {
        let mut state = session();
        state.flash = true;
        let mut out = vec![];
        if spoken {
            state.transcript(goal.into(), Some(0.96), &mut out).unwrap();
            assert!(matches!(
                &out[..],
                [ModelOutput::UserTranscript { text, is_final: true }] if text == goal
            ));
            out.clear();
        } else {
            state
                .control(
                    ModelInput::Preferences {
                        teaching: false,
                        model_speed: ModelSpeed::Fast,
                    },
                    &mut out,
                )
                .unwrap();
            state.control(input(goal), &mut out).unwrap();
        }
        expect_sketch(&mut state, goal);
        let Some(super::ModelEvent::DirectSketch {
            annotations,
            after_interrupt: 0,
            english: false,
        }) = state.complete(RABBIT.into(), &mut out).unwrap()
        else {
            panic!("expected a single drawing")
        };
        let [face, ear] = &annotations[..] else {
            panic!("expected two strokes")
        };
        face.validate(state.size).unwrap();
        ear.validate(state.size).unwrap();
        assert_eq!(face.kind, AnnotationKind::Circle);
        assert_eq!(ear.kind, AnnotationKind::Draw);
        assert!(ear.points.len() > 3);
        assert_eq!(ear.points.first(), ear.points.last());
        assert!(matches!(
            &out[..],
            [ModelOutput::TurnDone {
                after_interrupt: Some(0)
            }]
        ));
        state.frame(frame(2));
        assert!(state.request().is_none());
    }
}

#[test]
fn stopping_a_sketch_discards_its_late_reply_and_does_not_restart_on_a_frame() {
    let mut state = session();
    state.flash = true;
    let mut out = vec![];
    state.control(input(TYPED), &mut out).unwrap();
    expect_sketch(&mut state, TYPED);
    let revision = state.revision;
    state
        .control(
            ModelInput::Interrupt {
                interrupt_id: 1,
                reason: "user_stop".into(),
                ts_us: 2,
            },
            &mut out,
        )
        .unwrap();
    assert_ne!(state.revision, revision);
    assert!(state.complete(RABBIT.into(), &mut out).unwrap().is_none());
    state.frame(frame(2));
    assert!(out.is_empty());
    assert!(state.request().is_none());
    assert!(!state.continuing && !state.resumable);
}

#[test]
fn sketch_rejects_an_embedded_action_without_emitting_even_partial_marks() {
    let mut mixed: Value = serde_json::from_str(RABBIT).unwrap();
    let action = json!({
        "action": {"type": "click", "at": {"x": 1, "y": 2}},
        "intent": "submit_form",
    });
    mixed["action"] = action["action"].clone();
    let mut with_intent = mixed.clone();
    with_intent["intent"] = action["intent"].clone();
    // Neither a missing intent nor a valid action envelope may bypass sketch validation.
    for reply in [mixed, with_intent, action] {
        let mut state = session();
        state.flash = true;
        let mut out = vec![];
        state.control(input(TYPED), &mut out).unwrap();
        expect_sketch(&mut state, TYPED);
        assert!(
            state.complete(reply.to_string(), &mut out).is_err(),
            "{reply}"
        );
        assert!(out.is_empty(), "{out:?}");
        state.frame(frame(2));
        assert!(state.request().is_none());
    }
}

#[test]
fn interface_guidance_paint_app_and_non_flash_sketches_still_require_vision() {
    for (flash, goal) in [
        (true, "请圈出保存草稿按钮，不要点击"),
        (true, "画个箭头指向保存按钮"),
        (true, "打开画板画一只兔子"),
        (false, SPOKEN),
        (false, TYPED),
    ] {
        let mut state = session();
        state.flash = flash;
        let mut out = vec![];
        state.control(input(goal), &mut out).unwrap();
        assert!(state.request().is_none(), "{goal}");
        state.frame(frame(7));
        let Some(Request::Vision { image, user, .. }) = state.request() else {
            panic!("expected vision for {goal}")
        };
        assert_eq!(image.seq, 7);
        assert_eq!(serde_json::from_str::<Value>(&user).unwrap()["goal"], goal);
        assert!(out.is_empty());
    }
}
