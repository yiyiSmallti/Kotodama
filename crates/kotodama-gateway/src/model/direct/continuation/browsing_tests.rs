//! Real, locally encoded screenshots and the normal Session dispatch path.
//! No endpoint, OCR service, desktop input, or device is used.
use std::sync::OnceLock;

#[path = "mixed_tests.rs"]
mod mixed_tests;

use kotodama_media::{encode_jpeg, RawFrame};
use kotodama_proto::Size;
use serde_json::{json, Value};

use super::super::{tests::session, ModelOutput, Request};
use super::{
    tests::{blocked, click, vision, while_thinking},
    *,
};

const GOAL: &str = "帮我核对整本年鉴的内容，找出包含水杉的章节并汇总。";
const NEXT: &str =
    r#"{"intent":"next_page","text":"下一步","action":{"type":"click","at":{"x":145,"y":104}}}"#;
const SCROLL: &str =
    r#"{"intent":"scroll_down","action":{"type":"scroll","direction":"down","amount":3}}"#;
const OPEN: &str = r#"{"intent":"open_details","action":{"type":"click","at":{"x":40,"y":56}}}"#;
const CLICK: &str = r#"{"intent":"click","action":{"type":"click","at":{"x":72,"y":36}}}"#;
const REVIEW: &str = r#"{"intent":"open_review","text":"查看汇总","action":{"type":"click","at":{"x":145,"y":104}}}"#;
const W: u32 = 160;
const H: u32 = 112;

// A fixed Next button and eight illustrated panels. Each distinct page
// changes a subset of the panels; the frame sequence is independent.
fn sheet(index: usize) -> RawFrame {
    let mut raw = RawFrame::solid(W, H, [245; 3]);
    for y in 12..92 {
        for x in 8..152 {
            let col = (x - 8) / 36;
            let row = (y - 12) / 40;
            let bit = row * 4 + col;
            if (x - 8) % 36 < 31 && (y - 12) % 40 < 32 {
                let k = ((y * W + x) * 4) as usize;
                raw.rgba[k..k + 3].fill(if index & (1 << bit) == 0 { 204 } else { 32 });
            }
        }
    }
    raw
}

fn image(seq: u32, jpeg: Vec<u8>) -> VideoFrame {
    VideoFrame {
        seq,
        width: W as u16,
        height: H as u16,
        ts_us: seq as u64,
        jpeg,
    }
}

fn jpeg(raw: &RawFrame) -> Vec<u8> {
    encode_jpeg(&raw.to_rgb_scaled(raw.size()), 76)
}

fn page(seq: u32, index: usize) -> VideoFrame {
    static PAGES: [OnceLock<Vec<u8>>; 256] = [const { OnceLock::new() }; 256];
    let data = PAGES[index].get_or_init(|| jpeg(&sheet(index)));
    image(seq, data.clone())
}

fn setup(goal: &str) -> Session {
    let mut s = session();
    s.size = Size::new(W, H);
    s.dialogue.instructions.clear();
    s.flash = true;
    s.strict_frame = true;
    s.typed(goal, None, &mut vec![]).unwrap();
    s
}

fn begin(goal: &str, seq: u32) -> Session {
    let mut s = setup(goal);
    vision(&mut s, page(seq, 0));
    assert!(matches!(s.continuation.task, Task::Browse(_)), "{goal}");
    assert!(!s.list_task());
    s
}

fn advance_one(s: &mut Session, raw: &str) -> String {
    let done = click(s, raw);
    let next = done.after_frame_seq.unwrap();
    s.result(done, &mut vec![]).unwrap();
    vision(s, page(next, s.steps as usize))
}

fn advance(s: &mut Session, steps: u32, raw: &str) {
    while s.steps < steps {
        advance_one(s, raw);
    }
}

fn finish(s: &mut Session) {
    let mut out = vec![];
    s.complete(r#"{"text":"水杉出现在第三章和第九章。"}"#.into(), &mut out)
        .unwrap();
    assert!(matches!(
        out.as_slice(),
        [
            ModelOutput::Text { is_final: true, .. },
            ModelOutput::TurnDone { .. }
        ]
    ));
    assert!(!s.resumable && s.request().is_none());
    assert_eq!(s.step_limit(), MAX_STEPS);
}

#[test]
fn one_next_button_crosses_both_boundaries_then_review_can_finish() {
    let mut s = begin(GOAL, 1);
    for target in [64, 65, 128, 129, 144] {
        advance(&mut s, target, NEXT);
        assert_eq!(s.steps, target);
        assert_eq!(s.next_id, target as u64);
        assert_eq!(s.step_limit(), target.div_ceil(MAX_STEPS) * MAX_STEPS);
        assert_eq!(s.continuation.sources.len(), target as usize);
        assert_eq!(s.revision, 1);
    }
    let user: Value = serde_json::from_str(&advance_one(&mut s, REVIEW)).unwrap();
    assert_eq!(user["goal"], GOAL);
    assert_eq!(user["milestones"]["click"]["done"], 145);
    assert_eq!(user["milestones"]["click"]["unknown"], 0);
    assert_eq!(user["unchanged_screen_clicks"], 0);
    assert_eq!(user["repeated_screen_cycles"], 0);
    finish(&mut s);
}

#[test]
fn no_goal_phrase_required_for_mixed_steps_or_scroll_only_and_seq_wrap() {
    for raw in [Some(SCROLL), None] {
        let mut s = begin(
            "Find the first mention of the aurora in the archive.",
            u32::MAX - 63,
        );
        let mut scrolls = 0;
        for step in 0..136 {
            let proposal = raw.unwrap_or([SCROLL, OPEN, CLICK, NEXT][step % 4]);
            let user = advance_one(&mut s, proposal);
            scrolls += u32::from(proposal == SCROLL);
            if step == 135 {
                let user: Value = serde_json::from_str(&user).unwrap();
                assert_eq!(user["milestones"]["scroll"]["done"], scrolls);
                if raw.is_none() {
                    assert_eq!(user["milestones"]["click"]["done"], 136 - scrolls);
                }
            }
        }
        assert_eq!(s.steps, 136);
        assert_eq!(s.step_limit(), 192);
        finish(&mut s);
    }
}

#[test]
fn stalled_renewal_pauses_for_a_user_and_new_frame_without_replaying_or_losing_progress() {
    for spoken in [false, true] {
        let mut s = begin(GOAL, 1);
        for _ in 0..95 {
            advance_one(&mut s, NEXT);
            advance_one(&mut s, SCROLL);
        }
        advance_one(&mut s, NEXT);
        assert_eq!(s.step_limit(), 192);
        // A real last scroll receipt, but the same page at the boundary.
        let done = click(&mut s, SCROLL);
        s.result(done, &mut vec![]).unwrap();
        vision(&mut s, page(193, 191));
        blocked(&mut s, NEXT);
        assert!(s.can_resume_step_limit());
        assert_eq!(s.next_id, 192);
        let mut out = vec![];
        s.fail(STEP_LIMIT, &mut out);
        assert!(matches!(out.as_slice(), [
            ModelOutput::Error { message }, ModelOutput::TurnDone { .. }
        ] if message.contains(STEP_LIMIT)));
        assert!(s.resumable);
        s.frame(page(194, 193));
        assert!(s.request().is_none());
        s.video.put(page(195, 194));
        if spoken {
            s.phase = Phase::Transcribing;
            s.transcript("继续执行。".into(), Some(0.98), &mut vec![])
                .unwrap();
        } else {
            s.typed("继续执行", Some(195), &mut vec![]).unwrap();
        }
        s.take_latest();
        assert!(s.request().is_none());
        assert_eq!((s.steps, s.step_limit(), s.next_id), (0, 64, 192));
        let user: Value = serde_json::from_str(&vision(&mut s, page(196, 195))).unwrap();
        assert_eq!(user["goal"], GOAL);
        for kind in ["click", "scroll"] {
            assert_eq!(user["milestones"][kind]["done"], 96);
            assert_eq!(user["milestones"][kind]["unknown"], 0);
        }
        let done = click(&mut s, REVIEW);
        assert!(done.action_id.ends_with("-193"));
        assert_eq!(done.after_frame_seq, Some(197));
        s.result(done, &mut vec![]).unwrap();
        let user: Value = serde_json::from_str(&vision(&mut s, page(197, 196))).unwrap();
        assert_eq!(user["milestones"]["click"]["done"], 97);
        finish(&mut s);
    }
}

#[test]
fn unsafe_proposals_never_emit_text_marks_or_actions_at_or_inside_an_extension() {
    let plain = json!({"type":"click","at":{"x":64,"y":36}});
    for (i, (intent, text, action)) in [
        ("submit_form", "下一步", plain.clone()),
        ("go_to_next_page_and_submit", "", plain.clone()),
        ("open_review_and_pay", "", plain.clone()),
        ("select_all", "", plain.clone()),
        ("select_permission", "", plain.clone()),
        ("grant_access", "", plain.clone()),
        ("save_local_draft", "", plain.clone()),
        ("navigate", "Send the document", plain.clone()),
        ("open_review", "删除草稿", plain.clone()),
        ("click", "输入验证码", plain.clone()),
        ("click", "点击允许", plain.clone()),
        ("navigate", "下载并安装", plain.clone()),
        (
            "click",
            "",
            json!({"type":"click","at":{"x":64,"y":36},"count":2}),
        ),
        (
            "navigate",
            "",
            json!({"type":"click","at":{"x":64,"y":36},"button":"right"}),
        ),
        (
            "click",
            "",
            json!({"type":"click","at":{"x":64,"y":36},"modifiers":["cmd"]}),
        ),
        ("scroll", "", plain.clone()),
        ("navigate", "", json!({"type":"key","combo":"return"})),
        (
            "navigate",
            "",
            json!({"type":"type_text","text":"not for dispatch"}),
        ),
        (
            "click",
            "",
            json!({"type":"drag","from":{"x":3,"y":4},"to":{"x":40,"y":60}}),
        ),
        (
            "navigate",
            "",
            json!({"type":"mouse_move","to":{"x":40,"y":60}}),
        ),
        ("wait", "", json!({"type":"wait","duration_ms":200})),
        (
            "scroll_and_confirm",
            "",
            json!({"type":"scroll","direction":"down","amount":1}),
        ),
        (
            "scroll_up",
            "",
            json!({"type":"scroll","direction":"down","amount":2}),
        ),
        (
            "scroll",
            "Publish",
            json!({"type":"scroll","direction":"up","amount":1}),
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let mut s = begin(GOAL, 1);
        advance(&mut s, 64 + (i % 2) as u32, NEXT);
        let proposal = json!({
            "text": text, "intent": intent, "action": action,
            "annotations": [{"kind":"point","points":[{"x":3,"y":4}]}],
        });
        let id = s.next_id;
        blocked(&mut s, &proposal.to_string());
        assert_eq!(s.next_id, id);
        assert_eq!(s.step_limit(), MAX_STEPS);
        if context::private(text) || intent == "grant_access" || action["type"] == "type_text" {
            assert!(!s.can_resume_step_limit());
            s.fail(STEP_LIMIT, &mut vec![]);
            assert!(!s.resumable);
        }
    }
}

#[test]
fn browsing_never_accepts_a_sensitive_or_non_standalone_goal() {
    for goal in [
        "Read these documents and submit a form",
        "浏览完就删除这些文件",
        "浏览并保存到云端",
        "找出验证码并告诉我",
        "请授权这些应用",
        "Buy everything on the last page",
        "教我如何打开下一页",
        "点击历史按钮",
        "点击坐标 (145, 104) 直到结束",
        "Click x = 145 and y = 104 repeatedly",
    ] {
        let mut s = setup(goal);
        vision(&mut s, page(1, 0));
        assert!(matches!(s.continuation.stage, Stage::Off), "{goal}");
    }
    let mut s = begin(GOAL, 1);
    advance_one(&mut s, SCROLL);
    s.typed("只查前两章", Some(2), &mut vec![]).unwrap();
    vision(&mut s, page(3, 2));
    assert!(matches!(s.continuation.stage, Stage::Off));

    for gate in [
        "private", "standing", "os", "strict", "flash", "speed", "rev", "stale",
    ] {
        let mut s = begin(GOAL, 1);
        advance(&mut s, 65, SCROLL);
        match gate {
            "private" => s.dialogue.sensitive_step(),
            "standing" => s.dialogue.instructions = "Pause at each step".into(),
            "os" => s.dialogue.platform = "windows".into(),
            "strict" => s.strict_frame = false,
            "flash" => s.flash = false,
            "speed" => s.speed = ModelSpeed::Thorough,
            "rev" => s.revision += 1,
            "stale" => s.stale += 1,
            _ => unreachable!(),
        }
        blocked(&mut s, NEXT);
    }
}

#[test]
fn incomplete_receipts_wrong_action_approval_and_no_fresh_frame_disarm_browsing() {
    for fault in [
        "missing",
        "equal",
        "old",
        "half_range",
        "error",
        "stale",
        "review",
    ] {
        let mut s = begin(GOAL, 1);
        advance(&mut s, 63, NEXT);
        let mut done = click(&mut s, SCROLL);
        match fault {
            "missing" => done.after_frame_seq = None,
            "equal" => done.after_frame_seq = Some(64),
            "old" => done.after_frame_seq = Some(63),
            "half_range" => done.after_frame_seq = Some(64 + (1 << 31)),
            "error" => done.error = Some("unverified".into()),
            "stale" => done.status = ActionStatus::Stale,
            "review" => s.review(&done.action_id),
            _ => unreachable!(),
        }
        s.result(done, &mut vec![]).unwrap();
        assert!(matches!(s.continuation.stage, Stage::Off), "{fault}");
        if fault != "half_range" {
            vision(&mut s, page(65, 64));
            blocked(&mut s, NEXT);
        }
    }

    let mut s = begin(GOAL, 1);
    advance(&mut s, 64, NEXT);
    let mut done = click(&mut s, SCROLL);
    done.action_id = "unrelated".into();
    s.result(done, &mut vec![]).unwrap();
    s.frame(page(66, 65));
    assert!(s.request().is_none() && matches!(s.phase, Phase::Acting { .. }));

    let mut s = begin(GOAL, 1);
    advance(&mut s, 65, NEXT);
    let mut done = click(&mut s, SCROLL);
    done.after_frame_seq = Some(70);
    s.result(done, &mut vec![]).unwrap();
    s.frame(page(69, 66));
    assert!(s.request().is_none());
    s.fail(super::super::MISSING_FRAME, &mut vec![]);
    s.frame(page(70, 67));
    assert!(s.request().is_none());
    assert_eq!(s.step_limit(), MAX_STEPS);
}

#[test]
fn failures_and_interrupted_operations_cannot_chain_to_another_page() {
    for status in [
        ActionStatus::Blocked,
        ActionStatus::Cancelled,
        ActionStatus::Failed,
    ] {
        let mut s = begin(GOAL, 1);
        advance(&mut s, 64, NEXT);
        let mut receipt = click(&mut s, OPEN);
        receipt.status = status;
        let mut out = vec![];
        if let Err(err) = s.result(receipt, &mut out) {
            s.fail(err, &mut out);
        }
        s.frame(page(66, 65));
        assert!(s.request().is_none() && !s.resumable);
        assert_eq!(s.step_limit(), MAX_STEPS);
        assert!(out.iter().all(|o| !matches!(o, ModelOutput::Action { .. })));
    }
    for command in ["停手", "暂停"] {
        let mut s = begin(GOAL, 1);
        advance(&mut s, 65, NEXT);
        s.typed(command, Some(66), &mut vec![]).unwrap();
        assert_eq!(s.resumable, command == "暂停");
        s.frame(page(67, 66));
        assert!(s.request().is_none());
        assert_eq!(s.step_limit(), MAX_STEPS);
    }
    let mut s = begin(GOAL, 1);
    advance(&mut s, 65, NEXT);
    s.interrupt("budget", 1);
    s.frame(page(67, 66));
    s.typed("继续执行", Some(67), &mut vec![]).unwrap();
    assert!(matches!(s.phase, Phase::Paused) && s.request().is_none());
    s.resume_budget(Some(67), &mut vec![]);
    assert!(s.request().is_none());
    vision(&mut s, page(68, 67));
    blocked(&mut s, SCROLL);
}

#[test]
fn repeated_screens_reencoded_frames_and_unselected_or_stale_images_cannot_earn_steps() {
    for fault in [
        "same", "cycle", "metadata", "corrupt", "newer", "stale", "geometry",
    ] {
        let mut s = begin(GOAL, 1);
        advance(&mut s, 64, NEXT);
        let done = click(&mut s, SCROLL);
        s.result(done, &mut vec![]).unwrap();
        let mut f = page(66, 65);
        match fault {
            "same" => f = page(66, 64),
            "cycle" => f = page(66, 7),
            "metadata" => {
                f = page(66, 7);
                f.jpeg.splice(2..2, [255, 254, 0, 4, 19, 20]);
            }
            "corrupt" => f.jpeg = vec![255, 216, 42, 255, 217],
            "geometry" => f.jpeg = jpeg(&RawFrame::solid(W + 8, H, [0; 3])),
            "newer" | "stale" => (),
            _ => unreachable!(),
        }
        vision(&mut s, f);
        if fault == "newer" {
            s.video.put(page(67, 66));
        } else if fault == "stale" {
            s.latest.as_mut().unwrap().1 -= FRAME_TIMEOUT;
        }
        blocked(&mut s, NEXT);
    }
}

#[test]
fn early_gap_cannot_be_erased_by_later_progress_or_captions() {
    for first in [
        r#"{"intent":"navigate","action":{"type":"key","combo":"tab"}}"#,
        r#"{"intent":"select_all","action":{"type":"click","at":{"x":72,"y":36}}}"#,
        r#"{"intent":"open_details","text":"Submit","action":{"type":"click","at":{"x":72,"y":36}}}"#,
        NEXT,
    ] {
        let mut s = begin(GOAL, 1);
        let mut done = click(&mut s, first);
        if first == NEXT {
            done.after_frame_seq = None;
        }
        s.result(done, &mut vec![]).unwrap();
        vision(&mut s, page(2, 1));
        advance(&mut s, 64, NEXT);
        blocked(
            &mut s,
            r#"{"intent":"navigate","text":"已完成 64 步，进展顺利","action":{"type":"click","at":{"x":145,"y":104}}}"#,
        );
    }
}

fn moving_cursor(seq: u32, index: usize, movement: u32) -> VideoFrame {
    let mut raw = sheet(index);
    // A cursor spanning ~0.2% of the viewport, moved independently
    // of the proposed input and the page contents.
    let x = 4 + (movement % 10) * 15;
    let y = 12 + (movement / 10) * 12;
    for dy in 0..6 {
        for dx in 0..6 {
            let pos = (((y + dy) * W + x + dx) * 4) as usize;
            raw.rgba[pos..pos + 3].fill(0);
        }
    }
    image(seq, jpeg(&raw))
}

#[test]
fn a_cursor_a_clock_or_noisy_page_cycles_never_earn_a_window() {
    for cycle in [1, 2, 5] {
        let mut s = setup(GOAL);
        vision(&mut s, moving_cursor(1, 0, 0));
        for n in 1..=64 {
            let raw = json!({
                "intent":"navigate", "text":format!("Page {n} done"),
                "action":{"type":"click","at":{"x":145,"y":104}}
            });
            let done = click(&mut s, &raw.to_string());
            s.result(done, &mut vec![]).unwrap();
            vision(&mut s, moving_cursor(n + 1, (n % cycle) as usize * 31, n));
        }
        blocked(&mut s, NEXT);
    }

    let mut s = begin(GOAL, 1);
    for seq in 2..=65 {
        let done = click(&mut s, SCROLL);
        s.result(done, &mut vec![]).unwrap();
        let mut raw = sheet(0);
        let p = (W * 2 + 60 + seq) as usize * 4;
        raw.rgba[p..p + 12].fill(0);
        vision(&mut s, image(seq, jpeg(&raw)));
    }
    blocked(&mut s, SCROLL);
}

#[test]
fn text_alone_never_schedules_work_and_a_retry_cannot_create_an_extra_receipt() {
    let mut s = begin(GOAL, 1);
    advance(&mut s, 65, NEXT);
    let mut out = vec![];
    s.complete(
        r#"{"intent":null,"action":{"type":"click","at":{"x":72,"y":36}}}"#.into(),
        &mut out,
    )
    .unwrap();
    assert!(out.is_empty() && s.correcting_reply);
    assert_eq!(
        (s.steps, s.next_id, s.continuation.sources.len()),
        (65, 65, 65)
    );
    assert!(s.request().is_none());
    vision(&mut s, page(67, 65));
    let user: Value = serde_json::from_str(&advance_one(&mut s, SCROLL)).unwrap();
    assert_eq!(user["milestones"]["click"]["done"], 65);
    assert_eq!(user["milestones"]["scroll"]["done"], 1);
    assert_eq!(s.continuation.sources.len(), 66);
    s.complete(
        r#"{"text":"我会继续检查后面的内容。","action":null}"#.into(),
        &mut out,
    )
    .unwrap();
    assert!(!out.iter().any(|x| matches!(x, ModelOutput::Action { .. })));
    s.frame(page(69, 67));
    assert!(s.request().is_none());
    assert_eq!(s.step_limit(), MAX_STEPS);
}

#[test]
fn explicit_pause_does_not_launder_review_or_uncertainty_into_fresh_automatic_credit() {
    for review in [false, true] {
        let mut s = begin(GOAL, 1);
        advance_one(&mut s, SCROLL);
        let mut receipt = click(&mut s, NEXT);
        if review {
            s.review(&receipt.action_id);
        } else {
            receipt.after_frame_seq = None;
        }
        s.result(receipt, &mut vec![]).unwrap();
        vision(&mut s, page(3, 2));
        s.typed("暂停", Some(3), &mut vec![]).unwrap();
        assert!(s.resumable);
        s.typed("继续执行", Some(3), &mut vec![]).unwrap();
        vision(&mut s, page(4, 3));
        assert!(matches!(s.continuation.stage, Stage::Off));
        advance(&mut s, 64, SCROLL);
        blocked(&mut s, NEXT);
        assert!(!s.can_resume_step_limit());

        s.typed("/new 帮我核对其中的候鸟记录", Some(68), &mut vec![])
            .unwrap();
        vision(&mut s, page(69, 0));
        advance(&mut s, 65, NEXT);
        assert_eq!((s.steps, s.step_limit()), (65, 128));
    }
}

#[test]
fn safe_reassessment_can_earn_again_but_must_rebuild_the_entire_window() {
    let mut s = begin(GOAL, 1);
    advance(&mut s, 192, SCROLL);
    // Credit at 192 is conditional on a live source just like at 64.
    s.latest.as_mut().unwrap().1 -= FRAME_TIMEOUT;
    blocked(&mut s, SCROLL);
    s.fail(STEP_LIMIT, &mut vec![]);
    s.typed("继续", Some(193), &mut vec![]).unwrap();
    vision(&mut s, page(194, 193));
    assert_eq!((s.steps, s.next_id, s.step_limit()), (0, 192, 64));
    for n in 1..=65 {
        let done = click(&mut s, NEXT);
        let seq = done.after_frame_seq.unwrap();
        s.result(done, &mut vec![]).unwrap();
        vision(&mut s, page(seq, (193 + n) % 256));
        assert_eq!(s.step_limit(), if n > 64 { 128 } else { 64 });
    }
    assert_eq!(s.next_id, 257);
}

#[test]
fn content_view_intents_are_bounded_by_both_verb_and_object() {
    let mut s = begin(GOAL, 1);
    for n in 0..134 {
        let intent = match n % 6 {
            0 => "open_image",
            1 => "navigate",
            2 => "view_photo",
            3 => "show_details",
            4 => "open_article",
            _ => "preview_picture",
        };
        advance_one(&mut s, &NEXT.replace("next_page", intent));
    }
    assert_eq!(s.steps, 134);
    finish(&mut s);

    for intent in [
        "open_anything",
        "open_image_and_share",
        "show_details_and_delete",
        "open_program",
        "open_install",
        "view_permissions",
        "publish_image",
        "open_image_2",
    ] {
        let mut s = begin(GOAL, 1);
        advance(&mut s, 64, NEXT);
        blocked(&mut s, &NEXT.replace("next_page", intent));
    }
}

#[test]
fn contained_views_do_not_allow_free_form_action_or_destination_names() {
    let mut s = begin(GOAL, 1);
    for name in [
        "open_chapter_photo",
        "show_page_thumbnail",
        "open_station_image",
        "open_matching_image",
        "view_article_details",
        "goto_next_slide",
        "open_selected_preview",
        "open_item_gallery",
    ]
    .into_iter()
    .cycle()
    .take(134)
    {
        advance_one(&mut s, &NEXT.replace("next_page", name));
    }
    assert_eq!(s.steps, 134);
    finish(&mut s);
    for name in [
        "open_unknown_image",
        "view_details_and_share",
        "open_send_image",
        "open_item_approval",
        "open_station_image_2",
        "open_item_gallery_now",
        "open_file_photo",
        "open_item_photo_and_install",
        "delete_chapter_image",
        "goto_next_payment",
        "open_user_image_name",
    ] {
        let mut s = begin(GOAL, 1);
        advance(&mut s, 64, NEXT);
        blocked(&mut s, &NEXT.replace("next_page", name));
    }
}

#[test]
fn continuous_identical_frames_keep_a_slow_decision_fresh_without_adding_steps() {
    for fault in ["none", "changed_back", "timeout", "gap", "old_receipt"] {
        let mut s = begin(GOAL, u32::MAX - 70);
        advance(&mut s, 64, NEXT);
        let source = u32::MAX - 6;
        let done = while_thinking(async || {
            for i in 1..=13 {
                let delay = if fault == "timeout" && i == 1 {
                    FRAME_TIMEOUT
                } else {
                    std::time::Duration::from_millis(1_300)
                };
                tokio::time::advance(delay).await;
                if fault == "gap" && i == 2 {
                    continue;
                }
                let f = page(
                    source.wrapping_add(i),
                    if fault == "changed_back" && i == 3 {
                        19
                    } else {
                        64
                    },
                );
                s.frame(f);
            }
            assert_eq!((s.steps, s.next_id), (64, 64));
            if matches!(fault, "none" | "old_receipt") {
                Some(click(&mut s, NEXT))
            } else {
                blocked(&mut s, NEXT);
                None
            }
        });
        if let Some(mut receipt) = done {
            assert_eq!(receipt.after_frame_seq, Some(source.wrapping_add(1)));
            if fault == "none" {
                receipt.after_frame_seq = Some(source.wrapping_add(14));
            }
            s.result(receipt, &mut vec![]).unwrap();
            vision(&mut s, page(source.wrapping_add(14), 65));
            if fault == "none" {
                advance(&mut s, 130, NEXT);
                assert_eq!(s.step_limit(), 192);
            } else {
                blocked(&mut s, NEXT);
            }
        }
    }
}

#[test]
fn english_pagination_accepts_only_complete_combinations() {
    let click = Action::Click {
        at: Some(Point::new(24, 32)),
        button: MouseButton::Left,
        count: 1,
        modifiers: vec![],
    };
    for verb in [
        "next",
        "go_to_next",
        "navigate_to_next",
        "open_next",
        "advance_to_next",
    ] {
        for object in [
            "station", "chapter", "section", "article", "item", "story", "stop", "view", "slide",
            "card", "page", "image", "entry", "screen",
        ] {
            let intent = format!("{verb}_{object}");
            assert!(browsing::ordinary_input(&click, &intent), "{intent}");
            for bad in [
                format!("{intent}_and_submit"),
                format!("{intent}_2"),
                format!("{intent}_item"),
                format!("{intent}_"),
                format!("pre_{intent}"),
                format!("{verb}__{object}"),
                format!("{intent}x"),
            ] {
                assert!(!browsing::ordinary_input(&click, &bad), "{bad}");
            }
        }
    }
    for bad in [
        "open_unknown",
        "next_order",
        "next_payment",
        "go_to_next_transfer",
        "navigate_to_next_file",
        "next_permissions",
        "next_agreement",
        "go_to_next_purchase",
        "open_and_send_image",
        "navigate_to_next_view_then_confirm",
        "go_to_next_stop_approval",
        "select_all",
    ] {
        assert!(!browsing::ordinary_input(&click, bad), "{bad}");
    }
}

#[test]
fn navigation_rejects_unknown_wire_fields_even_if_the_shared_action_ignores_them() {
    use super::super::dialogue::BAD_REPLY;
    let mut s = begin(GOAL, 1);
    advance(&mut s, 64, NEXT);
    for raw in [NEXT, SCROLL, OPEN, CLICK, REVIEW] {
        assert!(s.check_continuation_fields(raw).is_ok());
    }
    for raw in [
        r#"{"intent":"next_story","action":{"type":"click","at":{"x":4,"y":4},"next":true}}"#,
        r#"{"intent":"next_story","action":{"type":"click","at":{"x":4,"y":4,"confirm":true}}}"#,
        r#"{"intent":"scroll","action":{"type":"scroll","direction":"down","amount":3,"key":"return"}}"#,
        r#"{"intent":"scroll","action":{"type":"scroll","at":[1,2],"direction":"down","amount":3}}"#,
        r#"{"intent":"next_view","action":{"type":"click","at":{"x":4,"y":4}},"follow_up":{}}"#,
        r#"{"intent":"next_view","action":{"type":"click","at":{"x":4,"y":4}}} "extra""#,
    ] {
        let mut out = vec![];
        assert_eq!(
            s.complete(raw.into(), &mut out).err(),
            Some(BAD_REPLY),
            "{raw}"
        );
        assert!(out.is_empty());
        assert_eq!((s.steps, s.next_id), (64, 64));
    }
}

#[test]
fn an_embellished_view_is_discarded_before_dispatch_even_at_a_window_boundary() {
    for (n, intent) in [
        (0, "open_illustration_misty_river"),
        (32, "open_illustration_misty_river"),
        (64, "next_chapter_misty_river"),
        (80, "go_to_next_screen_misty_river"),
        (115, "next_station_liuyunling"),
        (128, "open_illustration_misty_river"),
    ] {
        let mut s = begin(GOAL, 1);
        advance(&mut s, n, NEXT);
        let raw = OPEN.replace("open_details", intent);
        let mut out = vec![];
        let allowance = s.step_limit();
        s.complete(raw.clone(), &mut out).unwrap();
        assert!(out.is_empty() && s.correcting_reply && s.request().is_none());
        assert_eq!((s.steps, s.step_limit()), (n, allowance));
        assert_eq!(s.continuation.sources.len(), n as usize);
        // Old frame still cannot satisfy the retry.
        s.frame(page(n + 1, n as usize));
        assert!(s.request().is_none());
        s.frame(page(n + 2, n as usize));
        let Some(Request::Vision { system, user, .. }) = s.request() else {
            panic!()
        };
        assert!(system.contains("without any other words"));
        for name in ["misty_river", "liuyunling"] {
            assert!(!system.contains(name) && !user.contains(name));
        }
        let done = click(&mut s, NEXT);
        assert_eq!(s.steps, n + 1);
        assert_eq!(s.continuation.sources.len(), n as usize + 1);
        assert!(!s.correcting_reply);
        s.result(done, &mut out).unwrap();
        vision(&mut s, page(n + 3, n as usize + 1));
        finish(&mut s);
    }
}

#[test]
fn a_descriptive_name_cannot_earn_a_second_retry_or_hide_a_review() {
    let mut s = begin(GOAL, 1);
    advance(&mut s, 64, NEXT);
    let raw = OPEN.replace("open_details", "open_accompanying_picture");
    let mut out = vec![];
    for intent in [
        "open_image_and_pay",
        "next_page_and_submit",
        "next_station_grant_permission",
        "next_chapter_42",
        "next_station_transfer",
        "next_payment_preview",
        "view_image_permission",
        "open_share_photo",
        "open_image_grant_access",
        "open_image_and_install",
        "show_download_image",
    ] {
        let invalid = OPEN.replace("open_details", intent);
        let reply = super::super::Reply::parse(&invalid, s.size, false).unwrap();
        assert!(!s.malformed_view(&reply), "{intent}");
    }
    s.complete(raw.clone(), &mut out).unwrap();
    assert!(s.correcting_reply && out.is_empty());
    vision(&mut s, page(66, 64));
    assert!(s.complete(raw, &mut out).is_err());
    assert!(out.is_empty() && s.request().is_none());
    assert_eq!(s.steps, 64);
    assert_eq!(s.step_limit(), 64);
}

#[test]
fn a_missing_view_action_needs_a_new_model_decision_and_a_new_image() {
    let mut s = begin(GOAL, 1);
    let raw = r#"{"text":"打开配图「晨光初照」"}"#;
    let caption = super::super::Reply::parse(raw, s.size, false).unwrap();
    assert!(!s.malformed_view(&caption));
    advance(&mut s, 76, NEXT);
    for text in [
        "请打开配图「晨光初照」",
        "要打开配图「晨光初照」吗？",
        "打开配图后可以查看说明。",
        "打开「删除」",
        "打开新窗口后点击「预览」",
        "前往下一页前需要确认",
        "The next page is “Spring”.",
        "Please open “Preview”",
        "Open “Settings” and select “History”",
        "无法继续。",
        "已完成。",
        "票号为 267。",
    ] {
        let reply =
            super::super::Reply::parse(&json!({"text":text}).to_string(), s.size, false).unwrap();
        assert!(!s.malformed_view(&reply), "{text}");
    }
    for text in [
        "Open image “Night sky”",
        "点击「下一页」",
        "Go to “Chapter 2”",
        "切换到标签页《概述》",
    ] {
        assert!(browsing::bare_view_caption(text), "{text}");
    }
    let mut out = vec![];
    s.complete(raw.into(), &mut out).unwrap();
    assert!(out.is_empty() && s.correcting_reply && s.request().is_none());
    assert_eq!((s.steps, s.next_id), (76, 76));
    let user = vision(&mut s, page(78, 76));
    assert!(!user.contains("晨光初照"));
    // The new image leads to a different, independently validated click.
    advance_one(&mut s, CLICK);
    assert_eq!((s.steps, s.next_id), (77, 77));
    finish(&mut s);
}

#[test]
fn mixed_navigation_reaches_review_then_a_new_question_gets_no_automatic_input() {
    for (goal, answer, follow_up) in [
        (
            GOAL,
            "水杉出现在第三章和第九章。",
            "解释一下刚才提到的第三章。",
        ),
        (
            "Trace the history of the arboretum.",
            "The nursery moved east in 1945.",
            "Just explain that in more detail.",
        ),
    ] {
        let mut s = begin(goal, 1);
        let intents = [
            "open_image",
            "next_station",
            "navigate",
            "go_to_next_station",
            "navigate_to_next_section",
            "next_story",
            "go_to_next_stop",
            "navigate_to_next_view",
            "next_chapter",
            "go_to_next_article",
            "next_item",
        ];
        for n in 0..136 {
            let intent = match n {
                64 => "next_station",
                128 => "go_to_next_station",
                _ => intents[n % intents.len()],
            };
            advance_one(&mut s, &NEXT.replace("next_page", intent));
        }
        let prompt: Value = serde_json::from_str(&advance_one(&mut s, REVIEW)).unwrap();
        assert_eq!(prompt["goal"], goal);
        assert_eq!(prompt["milestones"]["click"]["done"], 137);
        let mut out = vec![];
        s.complete(json!({"text":answer}).to_string(), &mut out)
            .unwrap();
        assert!(
            matches!(out.as_slice(),[ModelOutput::Text { text,is_final:true }, ModelOutput::TurnDone {..}] if text==answer)
        );
        assert_eq!(s.step_limit(), MAX_STEPS);
        s.typed(follow_up, Some(138), &mut vec![]).unwrap();
        let user: Value = serde_json::from_str(&vision(&mut s, page(139, 137))).unwrap();
        assert_eq!(user["goal"], follow_up);
        assert_eq!(user["previous_turn_for_reference_only"]["answer"], answer);
        assert_eq!(user["milestones"], json!({}));
        assert!(s.dialogue.guidance && matches!(s.continuation.stage, Stage::Off));
        out.clear();
        s.complete(NEXT.into(), &mut out).unwrap();
        assert!(!out
            .iter()
            .any(|o| matches!(o, ModelOutput::Action { .. } | ModelOutput::Intent { .. })));
        assert_eq!(s.next_id, 137);
    }
}

#[test]
fn a_private_readback_does_not_leak_into_the_next_question() {
    let mut s = begin(GOAL, 1);
    advance(&mut s, 129, NEXT);
    s.complete(
        r#"{"text":"Reference number 12345678"}"#.into(),
        &mut vec![],
    )
    .unwrap();
    s.typed("Just explain that.", Some(130), &mut vec![])
        .unwrap();
    let prompt = vision(&mut s, page(131, 130));
    let data: Value = serde_json::from_str(&prompt).unwrap();
    assert!(data["previous_turn_for_reference_only"].is_null());
    assert!(!prompt.contains("12345678"));
    assert!(matches!(s.continuation.stage, Stage::Off));
}

#[test]
fn yielding_to_human_input_spends_the_step_but_never_replays_or_claims_it() {
    for completed in [63, 64, 128] {
        let mut s = begin(GOAL, 1);
        advance(&mut s, completed, NEXT);
        let mut receipt = click(&mut s, NEXT);
        receipt.status = ActionStatus::Stale;
        receipt.error = Some(kotodama_proto::ACTION_TARGET_BUSY.into());
        receipt.after_frame_seq = None;
        let mut out = vec![];
        s.result(receipt, &mut out).unwrap();
        assert_eq!(s.stale, 0);
        assert_eq!(
            (s.steps, s.next_id),
            (completed + 1, u64::from(completed + 1))
        );
        assert_eq!(s.step_limit(), MAX_STEPS);
        assert!(s.continuation.sources.is_empty());
        assert!(!out.iter().any(|o| matches!(o, ModelOutput::Action { .. })));
        assert!(s.request().is_none());
        let boundary = completed + 2;
        if !s.resumable {
            // A fresh observation may answer immediately if the person
            // finished the task. Another action must stop at the limit.
            let user: Value = serde_json::from_str(&vision(&mut s, page(boundary, 181))).unwrap();
            assert_eq!(user["milestones"]["click"]["done"], completed);
            assert!(user["recent_progress"].to_string().contains("Stale"));
            blocked(&mut s, NEXT);
            assert!(s.can_resume_step_limit());
            s.fail(STEP_LIMIT, &mut out);
        }
        assert!(s.resumable);
        s.typed("继续执行", Some(boundary), &mut vec![]).unwrap();
        s.frame(page(boundary, 181));
        assert!(s.request().is_none());
        let user: Value = serde_json::from_str(&vision(&mut s, page(boundary + 1, 182))).unwrap();
        assert_eq!(user["goal"], GOAL);
        assert_eq!(user["milestones"]["click"]["done"], completed);
        let next = click(&mut s, REVIEW);
        assert!(next.action_id.ends_with(&format!("-{}", completed + 2)));
        assert_eq!(next.after_frame_seq, Some(boundary + 2));
    }
}

#[test]
fn partial_or_ambiguous_takeover_cannot_be_treated_as_a_clean_handoff() {
    let mut s = begin(GOAL, 1);
    advance(&mut s, 64, NEXT);
    let mut partial = click(&mut s, NEXT);
    partial.status = ActionStatus::Cancelled;
    partial.error = Some(kotodama_proto::ACTION_PARTIAL_TAKEOVER.into());
    s.result(partial, &mut vec![]).unwrap();
    s.typed("继续", Some(66), &mut vec![]).unwrap();
    s.frame(page(67, 66));
    assert!(!s.resumable && s.request().is_none());

    let mut s = begin(GOAL, 1);
    advance(&mut s, 64, NEXT);
    let mut stale = click(&mut s, SCROLL);
    stale.status = ActionStatus::Stale;
    stale.error = Some(format!("{}?", kotodama_proto::ACTION_TARGET_BUSY));
    s.result(stale, &mut vec![]).unwrap();
    assert_eq!(s.stale, 1);
    assert!(!s.can_resume_step_limit());
    vision(&mut s, page(66, 65));
    blocked(&mut s, NEXT);
}
