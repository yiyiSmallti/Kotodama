//! Synthetic page and field transitions, through normal direct dispatch.
use super::*;

const JOB: &str =
    "请在两个应用间切换，逐页查找「水杉」，在本地表格填入「已核对」，将各页标题加粗。";
const SEARCH: &str = r#"{"intent":"focus_search","action":{"type":"click","at":{"x":40,"y":48}}}"#;
const FIND: &str = r#"{"intent":"open_find","action":{"type":"key","combo":"cmd+f"}}"#;
const QUERY: &str = r#"{"intent":"type_query","action":{"type":"type_text","text":"水杉"}}"#;
const SWITCH: &str = r#"{"intent":"switch_app","action":{"type":"key","combo":"cmd+tab"}}"#;
const EDIT: &str = r#"{"intent":"focus_cell","action":{"type":"click","at":{"x":40,"y":48}}}"#;
const FILL: &str = r#"{"intent":"fill_cell","action":{"type":"type_text","text":"已核对"}}"#;
const SELECT: &str =
    r#"{"intent":"select_line","action":{"type":"key","combo":"cmd+shift+right"}}"#;
const BOLD: &str = r#"{"intent":"format_bold","action":{"type":"key","combo":"cmd+b"}}"#;

fn paint(raw: &mut RawFrame, x: u32, y: u32, width: u32, height: u32, shade: u8) {
    for row in y..y + height {
        for col in x..x + width {
            let i = ((row * W + col) * 4) as usize;
            raw.rgba[i..i + 3].fill(shade);
        }
    }
}

// A focus strip, a text-shaped set of strokes, a selection and a
// formatting change. The underlying page remains unchanged.
fn field(seq: u32, index: usize, state: u8) -> VideoFrame {
    let mut raw = sheet(index);
    paint(&mut raw, 16, 40, 64, 16, 115);
    match state {
        1 => (),
        2 => {
            for x in (24..56).step_by(5) {
                paint(&mut raw, x, 44, 3, 8, 240);
            }
        }
        3 => paint(&mut raw, 24, 44, 40, 8, 220),
        4 => paint(&mut raw, 24, 44, 40, 8, 18),
        _ => panic!(),
    }
    image(seq, jpeg(&raw))
}

fn act(s: &mut Session, raw: &str, image: VideoFrame) -> String {
    let done = click(s, raw);
    assert_eq!(done.after_frame_seq, Some(image.seq));
    if s.strict_continuation_step() {
        assert_eq!(done.action_id, format!("direct-check-{}", s.steps));
    }
    assert_eq!(s.next_id, u64::from(s.steps));
    assert_eq!(
        s.step_limit(),
        s.steps.div_ceil(MAX_STEPS) * MAX_STEPS,
        "{raw} at {}",
        s.steps
    );
    assert!(
        s.dialogue.can_resume(),
        "unexpected privacy transition at {} for {raw}",
        s.steps
    );
    let mut out = vec![];
    s.result(done, &mut out).unwrap();
    assert!(out.is_empty());
    vision(s, image)
}

#[test]
fn cross_app_search_fill_and_format_roll_past_192_and_320() {
    let mut s = begin(JOB, 1);
    let mut index = 0;
    for n in 0..330 {
        let seq = n + 2;
        let (action, next) = match n % 10 {
            0 => (
                if n % 20 == 0 { SEARCH } else { FIND },
                field(seq, index, 1),
            ),
            1 => (QUERY, field(seq, index, 2)),
            2 => {
                index += 1;
                (SWITCH, page(seq, index))
            }
            3 | 6 => (EDIT, field(seq, index, 1)),
            4 => (FILL, field(seq, index, 2)),
            5 => {
                index += 1;
                (NEXT, page(seq, index))
            }
            7 => (SELECT, field(seq, index, 3)),
            8 => (BOLD, field(seq, index, 4)),
            _ => {
                index += 1;
                (SCROLL, page(seq, index))
            }
        };
        let prompt = act(&mut s, action, next);
        assert!(
            matches!(&s.continuation.task, Task::Browse(work) if work.mixed),
            "lost step {}",
            n + 1
        );
        assert_eq!(s.dialogue.tally(), (n + 1, 0));
        assert_eq!(s.revision, 1);
        if n == 329 {
            let data: Value = serde_json::from_str(&prompt).unwrap();
            assert_eq!(data["goal"], JOB);
            assert_eq!(data["milestones"]["type_text"]["done"], 66);
            assert!(!data["recent_progress"].to_string().contains("已核对"));
        }
    }
    assert_eq!((s.steps, s.step_limit()), (330, 384));
    finish(&mut s);
}

#[test]
fn page_and_selection_windows_also_roll_and_never_forget_old_cycles() {
    for list in [false, true] {
        let mut s = setup(if list {
            "请逐页勾选所有横版照片"
        } else {
            GOAL
        });
        vision(&mut s, page(1, 0));
        assert_eq!(s.list_task(), list);
        let select = EDIT.replace("focus_cell", "select_item");
        for i in 0..140 {
            let seq = s.steps + 2;
            act(&mut s, if list { &select } else { OPEN }, field(seq, i, 1));
            act(&mut s, NEXT, page(seq + 1, i + 1));
        }
        assert_eq!((s.steps, s.step_limit()), (280, 320));
        let done = click(&mut s, NEXT);
        s.result(done, &mut vec![]).unwrap();
        let mut old = page(282, 3);
        old.jpeg.splice(2..2, [255, 254, 0, 4, 45, 46]);
        vision(&mut s, old);
        blocked(&mut s, NEXT);
    }
}

#[test]
fn only_the_bound_literal_on_this_decision_can_avoid_the_privacy_barrier() {
    let mut s = begin(JOB, 1);
    let value = Action::TypeText {
        text: "已核对".into(),
    };
    assert!(!s.verified_literal(&value));
    act(&mut s, EDIT, field(2, 0, 1));
    assert!(!s.verified_literal(&value));
    s.check_step_limit(2, &value, "type_text", "", false)
        .unwrap();
    assert!(s.verified_literal(&value));
    assert!(!s.verified_literal(&Action::TypeText {
        text: "水杉".into()
    }));
    s.revision += 1;
    assert!(!s.verified_literal(&value));
}

#[test]
fn missing_focus_or_an_unrelated_payload_cannot_authorize_an_edit() {
    for raw in [
        FILL,
        QUERY,
        BOLD,
        SELECT,
        r#"{"intent":"navigate","action":{"type":"key","combo":"tab"}}"#,
    ] {
        let mut s = begin(JOB, 1);
        advance(&mut s, 64, NEXT);
        blocked(&mut s, raw);
    }
    for raw in [
        FILL.replace("已核对", "水杉"),
        FILL.replace("已核对", "核对"),
        FILL.replace("已核对", "已核对\\n"),
        FILL.replace("已核对", "123456"),
        FILL.replace("fill_cell", "sensitive_input"),
        FILL.replace("fill_cell", "navigate"),
        FILL.replace("fill_cell", "fill_cell_and_submit"),
        FILL.replace("fill_cell", "type_query"),
        FILL.replace(r#""intent":"fill_cell","#, ""),
        FILL.replacen(
            '{',
            r#"{"annotations":[{"kind":"point","points":[{"x":3,"y":4}]}],"#,
            1,
        ),
    ] {
        let mut s = begin(JOB, 1);
        advance(&mut s, 63, NEXT);
        act(&mut s, EDIT, field(65, 63, 1));
        blocked(&mut s, &raw);
        assert!(!s.dialogue.can_resume());
    }
}

#[test]
fn typed_text_requires_a_request_for_this_field_and_complete_literal() {
    for (goal, value, allowed) in [
        ("逐页填入「青松」", "青松", true),
        ("将各页的文字填写为「青松」", "青松", true),
        ("Fill 'green' in each row.", "green", true),
        (
            "Fill 'abcdefghijklmnopqrstuvw' in each row.",
            "abcdefghijklmnopqrstuvw",
            false,
        ),
        ("逐页把“青松”写入本地表格", "青松", true),
        (
            "Fill \"North Ridge\" in each local row.",
            "North Ridge",
            true,
        ),
        ("逐页填入青松", "青松", false),
        ("逐页填入「青松」", "青", false),
        ("逐页填入「青松」", "青杉", false),
        ("逐页查找「青松」，编辑本地文档", "青松", false),
        ("将「青松」加粗", "青松", false),
        ("在字段「青松」填入「乔木」", "青松", false),
        ("逐页把账户名填入「青松」", "青松", false),
        ("逐页填入「青松」作为用户名", "青松", false),
        ("在终端逐页填入「退出」", "退出", false),
        (
            "Fill \"North Ridge\" in each email field.",
            "North Ridge",
            false,
        ),
        ("Fill \"sudo reboot\" in each row.", "sudo reboot", false),
        ("Fill \"token\" in each row.", "token", false),
        ("逐页填入「1234」", "1234", false),
        ("逐页填入「甲@example.org」", "甲@example.org", false),
        ("逐页填入「青松\n」", "青松\n", false),
        ("逐页填入「青松\u{200b}」", "青松\u{200b}", false),
        ("逐页填入「青松」并提交表单", "青松", false),
    ] {
        // Inside the initial budget the normal policy may send an action,
        // but only the explicitly bound input can keep the task eligible.
        let mut s = setup(goal);
        vision(&mut s, page(1, 0));
        let done = click(&mut s, EDIT);
        s.result(done, &mut vec![]).unwrap();
        vision(&mut s, field(2, 0, 1));
        let action = Action::TypeText { text: value.into() };
        s.check_step_limit(2, &action, "type_text", "", false)
            .unwrap();
        assert_eq!(s.verified_literal(&action), allowed, "{goal}");
        assert_eq!(s.strict_continuation_step(), allowed, "{goal}");
    }
}

#[test]
fn a_different_field_an_app_switch_or_an_unchanged_result_cannot_authorize_input() {
    for fault in [
        "unrelated",
        "global",
        "unchanged",
        "old_capture",
        "changed_again",
        "review",
        "stale",
        "bad_caption",
    ] {
        let mut s = begin(JOB, 1);
        advance(&mut s, 63, NEXT);
        let mut done = click(&mut s, EDIT);
        let mut frame = field(65, 63, 1);
        let mut input = FILL.to_owned();
        match fault {
            "unrelated" => {
                let mut raw = sheet(63);
                paint(&mut raw, 88, 72, 56, 8, 10);
                frame = image(65, jpeg(&raw));
            }
            "global" => frame = page(65, 127),
            "unchanged" => frame = page(65, 63),
            "old_capture" => frame.ts_us = 64,
            "review" => s.review(&done.action_id),
            "stale" => done.status = ActionStatus::Stale,
            "bad_caption" => input = FILL.replacen('{', r#"{"text":"填写账号","#, 1),
            "changed_again" => (),
            _ => unreachable!(),
        }
        s.result(done, &mut vec![]).unwrap();
        vision(&mut s, frame);
        if fault == "changed_again" {
            s.video.put(page(66, 64));
        }
        blocked(&mut s, &input);
        assert!(!s.dialogue.can_resume(), "{fault}");
    }
}

#[test]
fn keyboard_actions_are_exact_single_shortcuts_and_require_their_own_effect() {
    for (combo, intent, repeat) in [
        ("cmd+return", "switch_app", 1),
        ("cmd+v", "switch_app", 1),
        ("cmd+q", "switch_app", 1),
        ("cmd+w", "switch_app", 1),
        ("cmd+tab", "switch_app", 2),
        ("cmd+tab", "switch_app_and_send", 1),
        ("cmd++tab", "switch_app", 1),
        ("cmd+tab", "navigate", 1),
        ("cmd+a", "select_line", 1),
        ("cmd+b", "format_bold", 1),
        ("return", "find", 1),
        ("delete", "edit_cell", 1),
    ] {
        let mut s = begin(JOB, 1);
        let action = Action::Key {
            combo: combo.into(),
            repeat,
        };
        s.check_step_limit(1, &action, intent, "", false).unwrap();
        assert!(
            matches!(s.continuation.stage, Stage::Off),
            "{combo} {intent}"
        );
    }
    for raw in [
        SWITCH.replace(r#""cmd+tab""#, r#""cmd+tab","follow_up":"return""#),
        FILL.replace(r#""已核对""#, r#""已核对","submit":true"#),
    ] {
        let mut s = begin(JOB, 1);
        assert!(s.check_continuation_fields(&raw).is_err());
    }
    for action in [SWITCH, FIND] {
        let mut s = begin(JOB, 1);
        advance(&mut s, 64, NEXT);
        let after = if action == SWITCH {
            field(66, 64, 1)
        } else {
            page(66, 65)
        };
        act(&mut s, action, after);
        blocked(&mut s, NEXT);
    }
}

#[test]
fn typing_needs_local_confirmation_and_cannot_repeat_or_replay_after_disconnect() {
    for fault in [
        "wrong_region",
        "retype",
        "review",
        "disconnect",
        "budget",
        "busy",
        "stop",
        "replacement",
    ] {
        let mut s = begin(JOB, 1);
        advance(&mut s, 63, NEXT);
        act(&mut s, EDIT, field(65, 63, 1));
        let mut done = click(&mut s, FILL);
        assert_eq!(done.action_id, "direct-check-65");
        let mut out = vec![];
        match fault {
            "review" => s.review(&done.action_id),
            "disconnect" | "budget" => s.interrupt(fault, 1),
            "stop" => {
                s.typed("停手", Some(65), &mut out).unwrap();
            }
            "replacement" => {
                s.typed("/new 请查看第三章", Some(65), &mut out).unwrap();
            }
            "busy" => {
                done.status = ActionStatus::Stale;
                done.after_frame_seq = None;
                done.error = Some(kotodama_proto::ACTION_TARGET_BUSY.into());
            }
            _ => (),
        }
        s.result(done.clone(), &mut out).unwrap();
        s.result(done, &mut out).unwrap();
        assert!(out.iter().all(|o| !matches!(o, ModelOutput::Action { .. })));
        assert_eq!(s.next_id, 65);
        match fault {
            "disconnect" | "budget" | "stop" => {
                s.frame(field(66, 63, 2));
                assert!(s.request().is_none());
                s.typed("继续", Some(66), &mut out).unwrap();
                s.frame(field(67, 63, 2));
                assert!(s.request().is_none());
                assert_eq!(s.step_limit(), MAX_STEPS);
            }
            "replacement" => {
                let prompt = vision(&mut s, page(66, 64));
                assert!(!prompt.contains("已核对"));
                assert_eq!((s.steps, s.step_limit()), (0, MAX_STEPS));
            }
            "wrong_region" => {
                let mut raw = sheet(63);
                paint(&mut raw, 16, 40, 64, 16, 115);
                paint(&mut raw, 88, 72, 56, 8, 10);
                vision(&mut s, image(66, jpeg(&raw)));
                blocked(&mut s, NEXT);
            }
            _ => {
                vision(&mut s, field(66, 63, 2));
                blocked(&mut s, if fault == "retype" { FILL } else { NEXT });
            }
        }
        assert_eq!(s.next_id, 65);
    }
}

#[test]
fn a_strong_history_cannot_cover_a_weak_rolling_window() {
    // Keep the page rate at one in two and make the other half tiny,
    // genuine pixel changes, not repeated bytes or a stale capture.
    let mut s = begin(GOAL, 1);
    advance(&mut s, 192, NEXT);
    assert_eq!(s.step_limit(), 192);
    for n in 0..64 {
        let index = 192 + n / 2;
        let seq = s.steps + 2;
        let next = if n % 2 == 0 {
            let mut raw = sheet(index);
            paint(&mut raw, 0, 32, 1, 1, 0);
            image(seq, jpeg(&raw))
        } else {
            page(seq, index + 1)
        };
        act(&mut s, NEXT, next);
    }
    assert_eq!((s.steps, s.step_limit()), (256, 256));
    blocked(&mut s, NEXT);
    assert_eq!(s.next_id, 256);
    assert!(s.can_resume_step_limit());
}

#[test]
fn a_mixed_selection_needs_the_selected_row_before_focusing_an_editor() {
    let goal = "在两个应用间切换，逐页勾选所有横版照片，再在本地表格填入「已核对」。";
    for correct in [true, false] {
        let mut s = begin(goal, 1);
        advance(&mut s, 63, NEXT);
        act(&mut s, SWITCH, page(65, 64));
        let mut raw = sheet(64);
        paint(&mut raw, 35, if correct { 43 } else { 75 }, 10, 10, 115);
        act(
            &mut s,
            &EDIT.replace("focus_cell", "select_item"),
            image(66, jpeg(&raw)),
        );
        if !correct {
            blocked(&mut s, EDIT);
        } else {
            paint(&mut raw, 16, 40, 64, 16, 78);
            act(&mut s, EDIT, image(67, jpeg(&raw)));
            paint(&mut raw, 24, 44, 40, 8, 180);
            act(&mut s, FILL, image(68, jpeg(&raw)));
            act(&mut s, NEXT, page(69, 65));
            assert_eq!(s.dialogue.tally(), (68, 0));
        }
    }
}

#[test]
fn a_page_switch_does_not_authorize_an_application_switch() {
    let mut s = begin("请逐次切换到下一页并检查所有的条目。", 1);
    advance(&mut s, 64, NEXT);
    blocked(&mut s, SWITCH);
}
