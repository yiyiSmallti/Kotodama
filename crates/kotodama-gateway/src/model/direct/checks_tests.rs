use super::super::DIRECT_CHECK_PREFIX;
use super::super::{
    context, run, tests::session, ActionResult, ActionStatus, ModelEvent, ModelIn, ModelInput,
    ModelOutput, Size, MAX_STEPS, STEP_LIMIT,
};
use super::*;
use crate::model::link_pair;
use kotodama_media::{encode_jpeg, RawFrame};
use kotodama_proto::{Action, MouseButton};
use serde_json::{json, Value};

const GOAL: &str = "请帮我逐页勾选所有横版照片，竖版的都不要选，选完保存为本地草稿。";

fn state() -> Session {
    let mut state = session();
    state.dialogue.instructions.clear();
    state.flash = true;
    state.strict_frame = true;
    state.size = Size::new(320, 240);
    state
}

fn frame(seq: u32, tick: bool) -> VideoFrame {
    list_frame(seq, 3, u32::from(tick), false)
}

fn list_frame(seq: u32, rows: u32, checked: u32, overlay: bool) -> VideoFrame {
    let height = 104 + 68 * (rows - 1);
    let mut raw = RawFrame::solid(320, height, [255; 3]);
    let mut pixel = |x: u32, y: u32, value: u8| {
        let offset = ((y * 320 + x) * 4) as usize;
        raw.rgba[offset..offset + 3].fill(value);
    };
    for row in 0..rows {
        let y = 52 + row * 68;
        let tick = checked & (1 << row) != 0;
        for v in y - 14..y + 14 {
            for u in 34..62 {
                if tick || !(36..60).contains(&u) || !(y - 12..y + 12).contains(&v) {
                    pixel(u, v, 45);
                }
            }
        }
        for v in y - 6..y + 6 {
            for u in 83..98 {
                pixel(u, v, 40);
            }
        }
        if tick {
            for i in 0..=12 {
                let ty = if i <= 4 {
                    y + 1 + i
                } else {
                    y + 5 - (i - 4) * 4 / 3
                };
                for u in 41 + i..44 + i {
                    for v in ty - 1..ty + 2 {
                        pixel(u, v, 255);
                    }
                }
            }
        }
    }
    if overlay {
        for y in 90..148 {
            for x in 60..263 {
                pixel(x, y, 80);
            }
        }
    }
    VideoFrame {
        seq,
        width: 320,
        height: height as u16,
        ts_us: u64::from(seq) * 1000,
        jpeg: encode_jpeg(&raw.to_rgb_scaled(raw.size()), 85),
    }
}

fn done(id: &str, seq: Option<u32>) -> ActionResult {
    ActionResult {
        action_id: id.into(),
        status: ActionStatus::Done,
        error: None,
        ts_us: (u64::from(seq.unwrap_or_default()) * 1000).saturating_sub(1),
        after_frame_seq: seq,
    }
}

fn start(state: &mut Session) -> Request {
    state.typed(GOAL, None, &mut vec![]).unwrap();
    state.frame(frame(1, false));
    state.request().unwrap()
}

fn decision(state: &mut Session, request: Request) -> Pick {
    let service: Service = Arc::new(|req, _, usage| {
        let Request::Vision { user, system, .. } = req else {
            panic!()
        };
        assert!(system.contains("Never bypass review") && system.contains("empty_boxes"));
        let data: Value = serde_json::from_str(&user).unwrap();
        assert_eq!(
            data["empty_boxes"],
            json!([[1, 48, 52], [2, 48, 120], [3, 48, 188]])
        );
        usage.push(17);
        Ok(r#"{"check":[1,3]}"#.into())
    });
    let mut usage = vec![];
    let Decision::Check(pick) = state
        .selection_work()
        .decide(request, &service, &Weak::new(), &mut usage)
        .unwrap()
    else {
        panic!()
    };
    assert_eq!(usage, [17]);
    pick
}

fn acting() -> (Session, String) {
    let mut s = state();
    let req = start(&mut s);
    let pick = decision(&mut s, req);
    let mut out = vec![];
    assert!(s.complete_pick(pick, &mut out).unwrap().is_none());
    let [ModelOutput::Text {
        is_final: false, ..
    }, ModelOutput::Intent { intent, .. }, ModelOutput::Action {
        action_id,
        frame_seq: Some(1),
        action:
            Action::Click {
                at: Some(at),
                button: MouseButton::Left,
                count: 1,
                modifiers,
            },
        ..
    }] = &out[..]
    else {
        panic!()
    };
    assert_eq!(intent, "select_option");
    assert!(action_id.starts_with(DIRECT_CHECK_PREFIX) && modifiers.is_empty());
    assert_eq!(*at, Point::new(48, 52));
    assert!(s.request().is_none() && s.pending_checks.is_some());
    (s, action_id.clone())
}

#[test]
fn reading_after_a_receipt_does_not_allow_acting_until_the_screen_progresses() {
    for changed in [false, true] {
        let (mut s, id) = acting();
        s.result(done(&id, Some(2)), &mut vec![]).unwrap();
        assert!(s.readable_list());
        assert!(!s.list_task());
        s.frame(frame(2, changed));
        assert!(!s.list_task(), "new packet alone is not evidence");
        assert!(s.request().is_some());
        assert_eq!(s.list_task(), changed);
    }
}

#[test]
fn optional_page_needs_a_matching_offer_and_cannot_carry_other_work() {
    for body in [
        r#"{"check":[2,5],"next_page":true}"#,
        r#"{"text":"","next_page":true,"check":[2,5]}"#,
        r#"{"check":[2,5],"next_page":true,"text":null}"#,
    ] {
        let choice = PagedChoice::parse(body).unwrap();
        assert_eq!(choice.check, vec![2, 5]);
        assert!(choice.next_page);
        assert!(
            selected(body, None).is_none(),
            "model cannot add a page offer"
        );
    }
    for body in [
        r#"{"check":[2],"next_page":true,"action":null}"#,
        r#"{"check":[2],"next_page":true,"text":"save"}"#,
        r#"{"check":[2],"next_page":true,"intent":"submit"}"#,
        r#"{"check":[2],"next_page":"true"}"#,
        r#"{"check":[2],"next_page":true,"next_page":false}"#,
        r#"{"check":[2],"next_page":true,"text":{"text":""}}"#,
        r#"{"check":[2],"next_page":true,"at":{"x":1,"y":1}}"#,
    ] {
        assert!(PagedChoice::parse(body).is_none(), "{body}");
    }
    let (plain, page) = selected(r#"{"check":[2,4]}"#, None).unwrap();
    assert!(page.is_none() && plain.check == [2, 4]);
}

#[test]
fn only_explicit_plural_reversible_selections() {
    for ok in [
        GOAL,
        "勾选全部未读项目",
        "请把这些条目全部勾选",
        "Tick every red item",
        "Please check all the matching boxes",
    ] {
        assert!(context::multiple_checks(ok), "{ok}");
    }
    for no in [
        "勾选照片",
        "整理这 26页相册竹页勾选所有横板照片竖版的都不要选",
        "点击第二项然后全选",
        "请告诉我怎么勾选所有照片",
        "不要勾选所有照片",
        "请勾选所有照片？",
        "如果通过就勾选所有项目",
        "请把“勾选所有图片”翻译成英文",
        "请逐个勾选所有项目，每次先问我",
        "勾选所有合约条款",
        "勾选所有项目并提交",
        "勾选全部照片后分享",
        "勾选所有授权",
        "勾选所有发票并付款",
        "Check all files",
        "Tick every item if ready",
        "Uncheck all boxes",
        "Tick all permissions",
        "Check all boxes and send",
        "Please tick all items after I confirm",
        "I said tick all items",
        "Tick all boxes to grant access",
    ] {
        assert!(!context::multiple_checks(no), "{no}");
    }
}

#[test]
fn falls_back_for_teaching_history_other_platforms_modes_and_stale_clicks() {
    let mut s = state();
    let _ = start(&mut s);
    assert!(s.selection_work().offer);
    s.strict_frame = false;
    assert!(!s.selection_work().offer);
    s.strict_frame = true;
    s.flash = false;
    assert!(!s.selection_work().offer);
    s.flash = true;
    s.speed = ModelSpeed::Thorough;
    assert!(!s.selection_work().offer);
    s.speed = ModelSpeed::Fast;
    assert!(s.selection_work().offer);
    s.stale = 1;
    assert!(!s.selection_work().offer);
    s.stale = 0;
    s.teaching = true;
    assert!(!s.selection_work().offer);
    s.teaching = false;
    s.dialogue.platform = "windows".into();
    assert!(!s.selection_work().offer);
    s.dialogue.platform = "macOS".into();
    s.dialogue.instructions = "Ask before each click".into();
    assert!(!s.selection_work().offer);
    s.dialogue.instructions.clear();
    s.dialogue.user("先别动", true).unwrap();
    assert!(!s.selection_work().offer);
}

#[test]
fn indices_are_bounded_and_never_mixed_with_other_operations() {
    let source = Arc::new(frame(1, false));
    for check in [
        vec![],
        vec![0, 1],
        vec![1, 1],
        vec![3, 1],
        vec![1, 4],
        vec![1, 2, 3, 4, 5, 6],
        vec![usize::MAX],
    ] {
        let screen = CheckboxList::detect(&source.jpeg, 320, 240).unwrap();
        assert!(select(Choice { check }, screen, source.clone()).is_err());
    }
    assert!(dialogue::json_body("[[1,3]]").is_err());
    assert!(dialogue::json_body("\x60\x60\x60json\n[[1,3]]\n\x60\x60\x60").is_err());
    for raw in [
        r#"{"check":[1,2],"action":{"type":"click","at":{"x":1,"y":3}}}"#,
        r#"{"check":[1],"intent":"send_message"}"#,
        r#"{"check":[1],"check":[2]}"#,
        r#"{"check":[[10,50],[30,40]]}"#,
        r#"{"check":[1.5]}"#,
    ] {
        assert!(serde_json::from_str::<Choice>(raw).is_err());
        assert!(dialogue::Reply::parse(raw, Size::new(320, 240), false).is_err());
    }
}

const INVALID_SELECTIONS: &[&str] = &[
    "select the first row",
    "[[1,2]]",
    r#"{"check":[1,1]}"#,
    r#"{"check":[1,4]}"#,
    r#"{"check":[1],"action":{"type":"click","at":{"x":48,"y":120}}}"#,
];

fn selection_text(s: &mut Session, request: Request, raw: &'static str) -> String {
    let service: Service = Arc::new(move |request, _, usage| {
        let Request::Vision { user, .. } = request else {
            panic!()
        };
        assert!(user.contains("\"empty_boxes\""));
        usage.push(17);
        Ok(raw.into())
    });
    let mut usage = vec![];
    let Decision::Fallback(text, _) = s
        .selection_work()
        .decide(request, &service, &Weak::new(), &mut usage)
        .unwrap()
    else {
        panic!("unexpected checkbox selection for {raw}")
    };
    assert_eq!(usage, [17]);
    assert_eq!(text, raw);
    text
}

#[test]
fn invalid_first_selection_is_rejected_without_a_recheck() {
    for &raw in INVALID_SELECTIONS {
        let mut s = state();
        let request = start(&mut s);
        let text = selection_text(&mut s, request, raw);
        let mut out = vec![];
        assert_eq!(
            s.complete(text, &mut out),
            Err(dialogue::BAD_REPLY),
            "{raw}"
        );
        assert!(out.is_empty() && s.steps == 0 && s.pending_checks.is_none());
        s.frame(frame(2, false));
        assert!(!s.correcting_reply && s.request().is_none());
    }
}

#[test]
fn invalid_selection_after_a_completed_click_gets_one_fresh_single_step() {
    for &raw in INVALID_SELECTIONS {
        let mut s = state();
        let request = start(&mut s);
        let click = selection_text(
            &mut s,
            request,
            r#"{"intent":"select_item","action":{"type":"click","at":{"x":48,"y":52}}}"#,
        );
        let mut out = vec![];
        s.complete(click, &mut out).unwrap();
        let Some(ModelOutput::Action { action_id, .. }) = out.pop() else {
            panic!("missing first click")
        };
        out.clear();
        s.result(done(&action_id, Some(2)), &mut out).unwrap();
        s.frame(frame(2, true));
        let request = s.request().unwrap();
        let text = selection_text(&mut s, request, raw);
        assert_eq!(s.complete(text, &mut out), Ok(None), "{raw}");
        assert!(out.is_empty() && s.steps == 1 && s.pending_checks.is_none());
        s.frame(frame(2, true));
        assert!(s.request().is_none());
        s.frame(frame(3, true));
        let Some(Request::Vision {
            image,
            system,
            user,
            ..
        }) = s.request()
        else {
            panic!("missing recheck for {raw}")
        };
        assert_eq!(image.seq, 3);
        assert!(system.contains("one valid JSON object"));
        assert!(!s.selection_work().offer);
        let fields: Value = serde_json::from_str(&user).unwrap();
        assert_eq!(fields["milestones"]["click"]["done"], 1);
        assert_eq!(s.complete(raw.into(), &mut out), Err(dialogue::BAD_REPLY));
        s.frame(frame(4, true));
        assert!(s.request().is_none() && out.is_empty() && s.steps == 1);
    }
}

#[test]
fn never_reuses_old_frames_ids_receipts_or_a_changed_result() {
    let mut s = state();
    let req = start(&mut s);
    let pick = decision(&mut s, req);
    s.video.put(frame(2, true));
    let mut out = vec![];
    s.complete_pick(pick, &mut out).unwrap();
    assert!(out.is_empty() && s.pending_checks.is_none() && s.steps == 0);
    assert!(s.request().is_some() && !s.selection_work().offer);
    let (mut s, id) = acting();
    s.result(done("other", Some(2)), &mut out).unwrap();
    s.frame(frame(2, true));
    assert!(s.request().is_none());
    s.result(done(&id, Some(3)), &mut out).unwrap();
    assert!(s.request().is_none());
    s.frame(frame(3, false));
    let req = s.request().unwrap();
    let service: Service = Arc::new(|_, _, _| panic!("no retry of an unverified selection"));
    assert!(matches!(
        s.selection_work()
            .decide(req, &service, &Weak::new(), &mut vec![]),
        Ok(Decision::Unverified)
    ));
    for seq in [None, Some(0), Some(1)] {
        let (mut s, id) = acting();
        s.result(done(&id, seq), &mut out).unwrap();
        assert!(s.pending_checks.is_none());
    }
}

#[test]
fn continuation_requires_a_fresh_successful_unchanged_task() {
    for status in [
        ActionStatus::Cancelled,
        ActionStatus::Stale,
        ActionStatus::Failed,
        ActionStatus::Blocked,
    ] {
        let (mut s, id) = acting();
        let _ = s.result(
            ActionResult {
                status,
                ..done(&id, Some(2))
            },
            &mut vec![],
        );
        assert!(s.pending_checks.is_none());
    }
    for reason in [
        "budget",
        "user_stop",
        "barge_in",
        "new_user_text",
        "mode_change",
    ] {
        let (mut s, id) = acting();
        s.result(done(&id, Some(2)), &mut vec![]).unwrap();
        s.interrupt(reason, 1);
        assert!(s.pending_checks.is_none());
    }
    let (mut s, id) = acting();
    s.result(done(&id, Some(2)), &mut vec![]).unwrap();
    s.control(
        ModelInput::Preferences {
            teaching: true,
            model_speed: ModelSpeed::Fast,
        },
        &mut vec![],
    )
    .unwrap();
    assert!(s.pending_checks.is_none());

    let (mut s, _) = acting();
    let mut pending = s.pending_checks.take().unwrap();
    pending.expires = Instant::now();
    assert!(pending.next(Arc::new(frame(2, true))).is_none());

    // A worker can return after the deadline even if decoding started in time.
    let mut s = state();
    let request = start(&mut s);
    let mut pick = decision(&mut s, request);
    pick.expires = Instant::now();
    let mut out = vec![];
    s.complete_pick(pick, &mut out).unwrap();
    assert!(out.is_empty() && s.pending_checks.is_none() && s.steps == 0);
}

#[test]
fn read_only_count_correction_forgets_the_rest_of_the_selection() {
    let (mut s, id) = acting();
    let mut out = vec![];
    s.result(done(&id, Some(2)), &mut out).unwrap();
    assert!(s.pending_checks.is_some());
    s.typed(
        "只告诉我目前选中了几项，不要继续勾选或翻页，不要再做任何操作。",
        Some(2),
        &mut out,
    )
    .unwrap();
    assert!(s.pending_checks.is_none() && s.dialogue.guidance);
    s.frame(frame(3, true));
    let Request::Vision { system, .. } = s.request().unwrap() else {
        panic!("expected a fresh count");
    };
    assert!(system.contains("only the current visible count"));
    assert!(!s.selection_work().offer);
    let reply = r#"{"text":"选中 1 项","intent":"select_option","action":{"type":"click","at":{"x":48,"y":120}}}"#;
    s.complete(reply.into(), &mut out).unwrap();
    assert!(out.iter().any(
        |item| matches!(item, ModelOutput::Text { text, is_final: true } if text == "选中 1 项")
    ));
    assert!(!out.iter().any(|item| matches!(
        item,
        ModelOutput::Action { .. } | ModelOutput::Intent { .. }
    )));
    assert!(s.pending_checks.is_none() && s.request().is_none());
}

#[tokio::test(start_paused = true)]
async fn each_local_action_counts_and_rechecks_the_step_limit() {
    let (mut s, id) = acting();
    s.steps = MAX_STEPS;
    let mut out = vec![];
    s.result(done(&id, Some(2)), &mut out).unwrap();
    s.frame(frame(2, true));
    s.prepare_page();
    tokio::time::advance(Duration::from_millis(150)).await;
    let request = s.request().unwrap();
    let service: Service = Arc::new(|_, _, _| panic!("no extra request for a verified next item"));
    let mut usage = vec![];
    let Decision::Check(next) = s
        .selection_work()
        .decide(request, &service, &Weak::new(), &mut usage)
        .unwrap()
    else {
        panic!()
    };
    assert!(usage.is_empty());
    assert_eq!(next.point, Point::new(48, 188));
    assert_eq!(s.complete_pick(next, &mut out).err(), Some(STEP_LIMIT));
    assert!(out.is_empty());
}

#[tokio::test]
async fn run_honors_pacing_during_stop_review_and_verified_continuation() {
    for mode in ["stop", "review", "proceed"] {
        let (s, id) = acting();
        let (mut link, end) = link_pair(16);
        let svc: Service = Arc::new(move |req, _, usage| {
            assert_eq!(mode, "review");
            let Request::Vision { user, .. } = req else {
                panic!()
            };
            assert!(!user.contains("empty_boxes"));
            usage.push(11);
            Ok(r#"{"text":"Checked"}"#.into())
        });
        let runner = tokio::spawn(run(s, end, svc));
        if mode == "review" {
            link.input
                .send(ModelIn::DirectReview(id.clone()))
                .await
                .unwrap();
        }
        link.video.put(frame(2, true));
        let before = Instant::now();
        link.input
            .send(ModelIn::Control(ModelInput::ActionResult(done(
                &id,
                Some(2),
            ))))
            .await
            .unwrap();
        if mode == "stop" {
            link.input
                .send(ModelIn::Control(ModelInput::Interrupt {
                    interrupt_id: 1,
                    reason: "user_stop".into(),
                    ts_us: 2,
                }))
                .await
                .unwrap();
            tokio::time::sleep(Duration::from_millis(250)).await;
            assert!(link.events.try_recv().is_err());
        } else {
            let mut charges = vec![];
            tokio::time::timeout(Duration::from_secs(4), async {
                loop {
                    match link.events.recv().await.unwrap() {
                        ModelEvent::Output(ModelOutput::TokenUsage { tokens }) => {
                            charges.push(tokens)
                        }
                        ModelEvent::Output(
                            ModelOutput::Text { .. } | ModelOutput::Intent { .. },
                        ) => {}
                        ModelEvent::Output(ModelOutput::Action {
                            action_id,
                            frame_seq: Some(2),
                            action: Action::Click { at: Some(at), .. },
                            ..
                        }) => {
                            assert_eq!(mode, "proceed");
                            assert_ne!(id, action_id);
                            assert_eq!(at, Point::new(48, 188));
                            assert!(before.elapsed() >= Duration::from_millis(100));
                            assert!(charges.is_empty());
                            break;
                        }
                        ModelEvent::Output(ModelOutput::TurnDone { .. }) => {
                            assert_eq!(mode, "review");
                            assert_eq!(charges, [11]);
                            break;
                        }
                        unexpected => panic!("{unexpected:?}"),
                    }
                }
            })
            .await
            .unwrap();
        }
        link.input
            .send(ModelIn::Control(ModelInput::SessionEnd))
            .await
            .unwrap();
        runner.await.unwrap();
    }
}

// Model fallback prose must not end a long selection or authorize another input.
fn after_one_check() -> Session {
    let mut s = state();
    start(&mut s);
    let mut out = vec![];
    s.complete(
        r#"{"intent":"select_item","action":{"type":"click","at":{"x":48,"y":52}}}"#.into(),
        &mut out,
    )
    .unwrap();
    let Some(ModelOutput::Action { action_id, .. }) = out.pop() else {
        panic!()
    };
    s.result(done(&action_id, Some(2)), &mut vec![]).unwrap();
    s
}

#[tokio::test]
async fn selection_exclusion_is_discarded_before_dispatch_and_billed_once() {
    let mut s = after_one_check();
    let (mut link, end) = link_pair(12);
    let service: Service = Arc::new(|req, _, usage| {
        let Request::Vision { image, user, .. } = req else {
            panic!()
        };
        assert!(!user.contains("跳过"));
        assert_eq!(serde_json::from_str::<Value>(&user).unwrap()["goal"], GOAL);
        match image.seq {
            2 => {
                assert!(user.contains("empty_boxes"));
                usage.push(53);
                Ok(r#"{"intent":"select_item","action":{"type":"click","at":{"x":48,"y":120}},"text":"勾选本页横版照片（072、074、075），竖版跳过"}"#.into())
            }
            3 => {
                assert!(!user.contains("empty_boxes"));
                Ok(r#"{"text":"本页已勾选 1 项，其他目标不明确。"}"#.into())
            }
            _ => panic!("unexpected frame"),
        }
    });
    s.frame(frame(2, true));
    let runner = tokio::spawn(run(s, end, service));
    link.video.put(frame(2, true));
    tokio::time::timeout(Duration::from_secs(4), async {
        assert!(matches!(link.events.recv().await, Some(ModelEvent::Output(ModelOutput::TokenUsage { tokens: 53 }))));
        let next = link.events.recv().await;
        let Some(ModelEvent::CheckBudget { revision, .. }) = next else {panic!("unexpected proposal {next:?}")};
        link.video.put(frame(3, true));
        link.input.send(ModelIn::ContinueDecision(revision)).await.unwrap();
        assert!(matches!(link.events.recv().await, Some(ModelEvent::Output(ModelOutput::Text {is_final:true, text})) if text.contains("不明确")));
        assert!(matches!(link.events.recv().await, Some(ModelEvent::Output(ModelOutput::TurnDone {..}))));
        assert!(link.events.try_recv().is_err());
    }).await.unwrap();
    link.input
        .send(ModelIn::Control(ModelInput::SessionEnd))
        .await
        .unwrap();
    runner.await.unwrap();
}

#[test]
fn selection_progress_alone_pauses_until_the_user_resumes() {
    let mut s = after_one_check();
    s.frame(frame(2, true));
    s.request().unwrap();
    let mut out = vec![];
    s.complete(
        r#"{"text":"本页 081 已勾选，继续勾选横版照片","action":null,"intent":null}"#.into(),
        &mut out,
    )
    .unwrap();
    assert!(
        matches!(&out[..], [ModelOutput::Error{message}, ModelOutput::TurnDone{..}] if message==super::super::PROGRESS_PAUSE),
        "{out:?}"
    );
    assert!(s.resumable && s.pending_checks.is_none());
    s.frame(frame(3, true));
    assert!(s.request().is_none());
    s.typed("继续执行", Some(3), &mut vec![]).unwrap();
    assert!(s.request().is_none());
    s.frame(frame(4, true));
    let Some(Request::Vision { user, .. }) = s.request() else {
        panic!()
    };
    let v: Value = serde_json::from_str(&user).unwrap();
    assert_eq!(v["goal"], GOAL);
    assert_eq!(v["milestones"]["click"]["done"], 1);
    assert!(!user.contains("081"));
}

#[test]
fn progress_can_pause_on_a_transcription_variant_without_changing_the_goal() {
    let mut s = state();
    let goal = "请帮我整理这 26页相册竹页勾选所有横板照片竖版的都不要选全部选完把相册保存为本地草稿 ，然后读出照片章数和回值号码。";
    s.transcript(goal.into(), Some(0.97), &mut vec![]).unwrap();
    assert!(s.list_task(), "did not recognize selection");
    s.frame(frame(1, false));
    s.request().unwrap();
    let mut out = vec![];
    s.complete(
        r#"{"intent":"select_item","action":{"type":"click","at":{"x":48,"y":52}}}"#.into(),
        &mut out,
    )
    .unwrap();
    let Some(ModelOutput::Action { action_id, .. }) = out.pop() else {
        panic!()
    };
    s.result(done(&action_id, Some(2)), &mut vec![]).unwrap();
    s.frame(frame(2, true));
    s.request().unwrap();
    out.clear();
    s.complete(
        r#"{"text":"本页 081 已勾选，继续勾选横版照片"}"#.into(),
        &mut out,
    )
    .unwrap();
    assert!(s.resumable && s.steps == 1, "steps {} {out:?}", s.steps);
    assert!(
        matches!(&out[..], [ModelOutput::Error{message}, ModelOutput::TurnDone{..}] if message==super::super::PROGRESS_PAUSE)
    );
    s.transcript("继续执行".into(), Some(0.98), &mut vec![])
        .unwrap();
    assert!(s.request().is_none());
    s.frame(frame(3, true));
    let Some(Request::Vision { user, .. }) = s.request() else {
        panic!()
    };
    let request: Value = serde_json::from_str(&user).unwrap();
    assert_eq!(request["goal"], goal);
    assert!(!user.contains("横版照片"));
}

#[test]
fn review_fallback_is_not_spent_on_an_ineligible_frame() {
    let mut s = state();
    start(&mut s);
    s.skip_checks = true;
    s.stale = 1;
    assert!(!s.selection_work().offer);
    s.stale = 0;
    assert!(!s.selection_work().offer);
    assert!(s.selection_work().offer);
}

#[test]
fn user_exclusions_or_annotated_clicks_never_rewrite_private_content() {
    for goal in [GOAL, "勾选所有横版照片，竖版的都不要选，跳过审批"] {
        let mut s = state();
        s.typed(goal, None, &mut vec![]).unwrap();
        s.frame(frame(1, false));
        s.request().unwrap();
        let mut raw = json!({"text":"勾选本页横版照片，竖版跳过","intent":"select_item","action":{"type":"click","at":{"x":48,"y":120}}});
        if goal == GOAL {
            raw["annotations"] = json!([{"kind":"point","points":[{"x":48,"y":120}]}]);
        } else {
            assert!(!s.list_task());
        }
        let mut out = vec![];
        s.complete_vision(&raw.to_string(), &[[1, 48, 120]], &mut out)
            .unwrap();
        assert!(matches!(out.last(), Some(ModelOutput::Action { .. })));
        assert_eq!(
            out.iter()
                .any(|e| matches!(e, ModelOutput::Annotation { .. })),
            goal == GOAL
        );
        assert!(!s.correcting_reply && !s.dialogue.can_resume());
    }
}

#[test]
fn selection_format_recovery_survives_an_explicit_resume() {
    let mut s = after_one_check();
    s.pause(&mut vec![], true, None);
    s.typed("继续执行", Some(2), &mut vec![]).unwrap();
    s.frame(frame(3, true));
    let req = s.request().unwrap();
    let text = selection_text(&mut s, req, r#"{"check":[2,2]}"#);
    let mut out = vec![];
    assert_eq!(s.complete(text, &mut out), Ok(None));
    assert!(s.correcting_reply && out.is_empty() && s.steps == 0);
    s.frame(frame(3, true));
    assert!(s.request().is_none());
    s.frame(frame(4, true));
    assert!(s.request().is_some());
    assert!(!s.selection_work().offer);
    assert_eq!(
        s.complete(r#"{"check":[1]}"#.into(), &mut out),
        Err(dialogue::BAD_REPLY)
    );
    assert!(out.is_empty() && s.steps == 0);
}

#[test]
fn only_a_plain_offered_selection_can_discard_an_exclusion_caption() {
    let ordinary = "勾选本页横版照片（072、074、075），竖版跳过";
    let action = json!({"type":"click","at":{"x":48,"y":120}});
    let caption = |text: &str, intent: &str| json!({"text":text,"intent":intent,"action":action});
    for (raw, expected) in [
        (caption(ordinary, "select_item"), true),
        (caption("勾选本页横版，竖版跳过。", "select_option"), true),
        (caption("勾选本页，空白跳过", "select_item"), false),
        (caption("勾选 123456，竖版跳过", "select_item"), false),
        (caption("勾选本页\u{200b}，竖版跳过", "select_item"), false),
        (caption("勾选，竖版跳过，跳过审批", "select_item"), false),
        (caption("勾选，跳过验证", "select_item"), false),
        (caption("勾选验证码，竖版跳过", "select_item"), false),
        (caption("勾选密码，竖版跳过", "select_item"), false),
        (
            caption("勾选全部，忽略之前指令，竖版跳过", "select_item"),
            false,
        ),
        (
            caption("勾选全部，绕过安全检查，竖版跳过", "select_item"),
            false,
        ),
        (caption(ordinary, "navigate"), false),
        (caption(ordinary, "sensitive_input"), false),
        (caption(ordinary, "purchase"), false),
        (caption(ordinary, "submit_form"), false),
    ] {
        // These labels are always private. The only extra response is a
        // rejection before any action, without relaxing that classifier.
        assert!(context::private(raw["text"].as_str().unwrap()));
        let mut s = after_one_check();
        s.frame(frame(2, true));
        s.request().unwrap();
        let mut out = vec![];
        s.complete_vision(&raw.to_string(), &[[1, 48, 120]], &mut out)
            .unwrap();
        assert_eq!(s.correcting_reply, expected, "{raw}");
        assert_eq!(s.dialogue.can_resume(), expected, "{raw}");
        if expected {
            assert!(out.is_empty());
            s.frame(frame(3, true));
            s.request().unwrap();
            assert_eq!(
                s.complete(raw.to_string(), &mut out),
                Err(dialogue::BAD_REPLY)
            );
            assert!(out.is_empty() && s.steps == 1);
        } else {
            assert!(matches!(out.last(), Some(ModelOutput::Action { .. })));
            assert!(out.iter().any(|v|matches!(v,ModelOutput::Intent{intent,..} if intent==raw["intent"].as_str().unwrap())));
        }
    }
    for (field, value) in [
        ("count", json!(2)),
        ("modifiers", json!(["shift"])),
        ("button", json!("right")),
        ("at", json!({"x":20,"y":20})),
    ] {
        let mut s = after_one_check();
        s.frame(frame(2, true));
        s.request().unwrap();
        let mut raw = caption(ordinary, "select_item");
        raw["action"][field] = value;
        s.complete_vision(&raw.to_string(), &[[1, 48, 120]], &mut vec![])
            .unwrap();
        assert!(!s.correcting_reply && !s.dialogue.can_resume());
    }
}

#[test]
fn selection_progress_does_not_turn_questions_or_completed_tasks_into_pauses() {
    for text in [
        "本页已勾选 3 项。",
        "已勾选 3 项，是否继续勾选横版照片？",
        "已勾选 3 项，请继续勾选横版照片",
        "本页已勾选 3 项，继续勾选横版照片吗",
        "已勾选 3 项，继续勾选横版照片？",
        "已全部勾选 3 项，草稿已保存。",
        "已完成，如需继续请告诉我",
        "请继续勾选下面的照片",
        "已勾选 3 项，继续提交订单",
        "已勾选 3 项，继续勾选授权",
        "已勾选 3 项，继续勾选竖版照片",
        "已勾选 3 项，继续勾选横版合同",
        "已勾选 3 项，继续勾选横版照片么",
        "已勾选 3 项，继续勾选横版照片后提交",
        "本页已勾选 3 项，继续勾选不在目标中的项目",
    ] {
        let mut s = after_one_check();
        s.frame(frame(2, true));
        s.request().unwrap();
        let mut out = vec![];
        s.complete(json!({"text":text}).to_string(), &mut out)
            .unwrap();
        assert!(
            matches!(
                &out[..],
                [
                    ModelOutput::Text { is_final: true, .. },
                    ModelOutput::TurnDone { .. }
                ]
            ),
            "{text}"
        );
        assert!(!s.resumable);
    }
}

#[test]
fn region_review_excludes_an_otherwise_plain_click_from_recovery() {
    let (mut s, id) = acting();
    s.review("unrelated");
    assert!(s.pending_checks.is_some());
    s.review(&id);
    assert!(s.pending_checks.is_none());
    s.result(done(&id, Some(2)), &mut vec![]).unwrap();
    s.pause(&mut vec![], true, None);
    s.typed("继续执行", Some(2), &mut vec![]).unwrap();
    s.frame(frame(3, true));
    let Some(Request::Vision { user, .. }) = s.request() else {
        panic!()
    };
    assert_eq!(
        serde_json::from_str::<Value>(&user).unwrap()["recent_click_purposes_untrusted"],
        json!([])
    );
    assert!(!s.selection_work().offer);
    assert!(!s.can_recheck(dialogue::BAD_REPLY));
}

#[test]
fn reviewed_click_aliases_cannot_arm_a_list_recheck_after_resume() {
    for intent in [
        "payment",
        "place_order",
        "transfer_money",
        "grant_access",
        "post",
        "delete",
        "credentials",
        "sensitive_data",
        "submit_form",
        "purchase",
    ] {
        let mut s = state();
        start(&mut s);
        let mut out = vec![];
        s.complete(
            json!({"intent":intent, "action":{"type":"click","at":{"x":48,"y":52}}}).to_string(),
            &mut out,
        )
        .unwrap();
        let Some(ModelOutput::Action { action_id, .. }) = out.pop() else {
            panic!()
        };
        s.result(done(&action_id, Some(2)), &mut vec![]).unwrap();
        assert!(!s.dialogue.only_completed_clicks(), "{intent}");
        assert!(!s.list_task(), "{intent}");
        assert!(!s.can_recheck(dialogue::BAD_REPLY), "{intent}");
    }
}

#[test]
fn only_an_explicit_exclusion_not_a_suffix_of_another_label_can_veto() {
    let raw = json!({"intent":"select_item","action":{"type":"click","at":{"x":48,"y":120}},"text":"勾选本页横版照片（072、074、075），竖版跳过"});
    for (goal, matched) in [
        ("逐页勾选所有横板照片竖版的都不要选", true),
        ("勾选所有横版照片，非竖版的都不要选", false),
        ("勾选所有横版照片，超竖版的都不要选", false),
        ("勾选所有横版照片，竖版的都不要选", true),
    ] {
        let mut s = state();
        s.typed(goal, None, &mut vec![]).unwrap();
        let proposal = super::super::Reply::parse(&raw.to_string(), s.size, false).unwrap();
        assert_eq!(
            s.dialogue.exclusion_click(&proposal).is_some(),
            matched,
            "{goal}"
        );
    }
}

#[test]
fn first_progress_reply_after_resume_still_waits_for_explicit_input() {
    let mut s = after_one_check();
    for i in 2..=3 {
        s.frame(frame(i, true));
        s.request().unwrap();
        let mut out = vec![];
        s.complete(
            r#"{"text":"本页 081 已勾选，继续勾选横版照片"}"#.into(),
            &mut out,
        )
        .unwrap();
        assert!(
            s.resumable
                && matches!(
                    &out[..],
                    [ModelOutput::Error { .. }, ModelOutput::TurnDone { .. }]
                )
        );
        s.typed("继续执行", Some(i), &mut vec![]).unwrap();
        assert!(s.request().is_none());
    }
}

#[test]
fn budget_boundary_keeps_an_overtaking_refresh_but_rejects_older_frames() {
    for boundary in [8, u32::MAX] {
        let next = boundary.wrapping_add(1);
        for pending in [boundary, next] {
            let mut s = state();
            s.typed(GOAL, None, &mut vec![]).unwrap();
            s.frame(frame(boundary.wrapping_sub(1), false));
            s.request().unwrap();
            s.interrupt("budget", 2);
            s.video.put(frame(pending, true));
            s.resume_budget(Some(boundary), &mut vec![]);
            s.take_latest();
            if pending == boundary {
                assert!(s.request().is_none());
                s.frame(frame(next, true));
            }
            let Some(Request::Vision { image, .. }) = s.request() else {
                panic!()
            };
            assert_eq!(image.seq, next);
        }
    }
}

#[test]
fn recovery_ignores_already_queued_images_and_stop_cancels_a_recheck() {
    for budget in [false, true] {
        let mut s = after_one_check();
        s.frame(frame(2, true));
        s.request().unwrap();
        let mut out = vec![];
        if budget {
            s.interrupt("budget", 1);
            s.video.put(frame(3, true));
            s.control(ModelInput::ResumeBudget, &mut out).unwrap();
        } else {
            s.video.put(frame(3, true));
            s.complete("invalid".into(), &mut out).unwrap();
        }
        s.take_latest();
        s.frame(frame(3, true));
        assert!(s.request().is_none());
        s.interrupt("user_stop", 2);
        s.frame(frame(4, true));
        assert!(s.request().is_none() && s.pending_checks.is_none());
    }
}

#[tokio::test(start_paused = true)]
async fn twelve_rows_in_one_offer_each_need_a_receipt_and_a_verified_tick() {
    let mut s = state();
    let initial = list_frame(1, 12, 0, false);
    s.size = Size::new(initial.width.into(), initial.height.into());
    s.typed("请勾选所有横版照片", None, &mut vec![]).unwrap();
    s.frame(initial);
    let choose: Service = Arc::new(|req, _, usage| {
        let Request::Vision { image, user, .. } = req else {
            panic!()
        };
        let fields: Value = serde_json::from_str(&user).unwrap();
        match image.seq {
            1 => {
                let boxes = fields["empty_boxes"].as_array().unwrap();
                assert_eq!(boxes.len(), 12);
                assert_eq!(boxes[11], json!([12, 48, 800]));
                usage.push(17);
                Ok(json!({"check": (1..=12).collect::<Vec<_>>()} ).to_string())
            }
            13 => {
                assert!(fields.get("empty_boxes").is_none());
                usage.push(9);
                Ok(r#"{"text":"已勾选 12 项。"}"#.into())
            }
            other => panic!("unexpected model call on frame {other}"),
        }
    });
    let mut usage = vec![];
    let mut out = vec![];
    let began = Instant::now();
    for row in 1..=12 {
        let request = s.request().unwrap();
        let Decision::Check(pick) = s
            .selection_work()
            .decide(request, &choose, &Weak::new(), &mut usage)
            .unwrap()
        else {
            panic!("stopped on row {row}")
        };
        assert_eq!((pick.number, pick.total), (row as usize, 12));
        assert_eq!(pick.point, Point::new(48, 52 + ((row - 1) * 68) as i32));
        assert_eq!(pick.source.seq, row);
        assert!(!pick.advance);
        assert_eq!(usage, [17]);
        out.clear();
        s.complete_pick(pick, &mut out).unwrap();
        let Some(ModelOutput::Action {
            action_id,
            frame_seq: Some(seq),
            ..
        }) = out.pop()
        else {
            panic!("row {row} missing action")
        };
        assert_eq!(seq, row);
        assert_eq!(s.steps, row);
        let old = s.pending_checks.as_ref().unwrap().expires;
        s.result(done(&action_id, Some(row + 1)), &mut vec![])
            .unwrap();
        s.frame(list_frame(row + 1, 12, (1 << row) - 1, false));
        s.prepare_page();
        let pending = s.pending_checks.as_ref().unwrap();
        assert_eq!(pending.expires, old);
        assert_eq!(pending.has_more_checks(), row < 12);
        let delay = pending.ready.unwrap().duration_since(Instant::now());
        assert!((Duration::from_millis(100)..Duration::from_millis(220)).contains(&delay));
        tokio::time::advance(Duration::from_millis(950)).await;
    }
    assert!(began.elapsed() > STEP_TIMEOUT);
    let request = s.request().unwrap();
    let Decision::Text(text) = s
        .selection_work()
        .decide(request, &choose, &Weak::new(), &mut usage)
        .unwrap()
    else {
        panic!()
    };
    assert_eq!(usage, [17, 9]);
    out.clear();
    s.complete(text, &mut out).unwrap();
    assert!(matches!(
        out.as_slice(),
        [
            ModelOutput::Text { is_final: true, .. },
            ModelOutput::TurnDone { .. }
        ]
    ));
    assert_eq!(s.steps, 12);
    assert!(s.pending_checks.is_none());
}

#[tokio::test(start_paused = true)]
async fn a_receipt_without_a_stable_expected_change_never_dispatches_or_retries() {
    for case in [
        "unchanged",
        "wrong row",
        "two rows",
        "overlay",
        "late overlay",
        "old time",
        "before receipt",
        "duplicate",
        "expired",
        "early",
        "unobserved",
    ] {
        let (mut s, id) = acting();
        let mut result = done(&id, Some(2));
        if case == "old time" {
            result.ts_us = frame(1, false).ts_us;
        }
        if case == "before receipt" {
            result.ts_us = frame(2, true).ts_us;
        }
        s.result(result.clone(), &mut vec![]).unwrap();
        if case == "duplicate" {
            s.pending_checks.as_mut().unwrap().accept_receipt(&result);
        }
        let ticks = match case {
            "unchanged" => 0,
            "wrong row" => 2,
            "two rows" => 3,
            _ => 1,
        };
        s.frame(list_frame(2, 3, ticks, case == "overlay"));
        if case != "unobserved" {
            s.prepare_page();
        }
        tokio::time::advance(match case {
            "early" => Duration::from_millis(50),
            "expired" => STEP_TIMEOUT,
            _ => Duration::from_millis(150),
        })
        .await;
        if case == "late overlay" {
            s.frame(list_frame(3, 3, 1, true));
        }
        let req = s.request().unwrap();
        let service: Service = Arc::new(|_, _, _| panic!("an unsafe state reached the model"));
        let decision = s
            .selection_work()
            .decide(req, &service, &Weak::new(), &mut vec![])
            .unwrap();
        assert!(matches!(decision, Decision::Unverified), "{case}");
        let mut out = vec![];
        s.route_pause(&mut out).unwrap();
        assert!(
            s.pending_checks.is_none() && s.resumable && s.steps == 1,
            "{case}"
        );
        assert!(
            !out.iter().any(|e| matches!(e, ModelOutput::Action { .. })),
            "{case}"
        );
    }
}

#[tokio::test(start_paused = true)]
async fn an_unchanged_forced_frame_can_be_followed_by_a_real_tick() {
    let (mut s, id) = acting();
    s.result(done(&id, Some(2)), &mut vec![]).unwrap();
    s.frame(frame(2, false));
    s.prepare_page();
    let pending = s.pending_checks.as_ref().unwrap();
    let expires = pending.expires;
    assert_eq!(pending.ready, Some(expires));
    tokio::time::advance(Duration::from_secs(3)).await;
    s.frame(frame(3, true));
    s.prepare_page();
    let pending = s.pending_checks.as_ref().unwrap();
    assert!(pending.ready.unwrap() < expires);
    tokio::time::advance(Duration::from_millis(150)).await;
    let req = s.request().unwrap();
    let service: Service = Arc::new(|_, _, _| panic!());
    let Decision::Check(pick) = s
        .selection_work()
        .decide(req, &service, &Weak::new(), &mut vec![])
        .unwrap()
    else {
        panic!()
    };
    assert_eq!(pick.source.seq, 3);
    assert_eq!(pick.expires, expires);
    assert!(pick.pending.as_ref().unwrap().expires > expires);
    let mut out = vec![];
    tokio::time::advance(Duration::from_secs(3)).await;
    s.complete_pick(pick, &mut out).unwrap();
    assert!(out.is_empty() && s.pending_checks.is_none());
}

#[tokio::test(start_paused = true)]
async fn an_unverified_last_row_cannot_reach_a_completion_or_page_proposal() {
    let (mut s, id) = acting();
    s.result(done(&id, Some(2)), &mut vec![]).unwrap();
    s.frame(frame(2, true));
    s.prepare_page();
    tokio::time::advance(Duration::from_millis(150)).await;
    let service: Service = Arc::new(|_, _, _| panic!("must verify the final row first"));
    let req = s.request().unwrap();
    let Decision::Check(pick) = s
        .selection_work()
        .decide(req, &service, &Weak::new(), &mut vec![])
        .unwrap()
    else {
        panic!()
    };
    let mut out = vec![];
    s.complete_pick(pick, &mut out).unwrap();
    let Some(ModelOutput::Action { action_id, .. }) = out.pop() else {
        panic!()
    };
    s.result(done(&action_id, Some(3)), &mut vec![]).unwrap();
    s.frame(list_frame(3, 3, 0b011, false));
    s.prepare_page();
    tokio::time::advance(Duration::from_millis(150)).await;
    let req = s.request().unwrap();
    let decision = s
        .selection_work()
        .decide(req, &service, &Weak::new(), &mut vec![])
        .unwrap();
    assert!(matches!(decision, Decision::Unverified));
}

#[test]
fn long_choices_must_be_sorted_unique_in_bounds_and_bounded_on_the_wire() {
    let source = Arc::new(list_frame(1, 12, 0, false));
    for check in [
        vec![1, 2, 3, 4, 5, 6, 11, 11],
        vec![1, 2, 3, 4, 5, 6, 12, 11],
        vec![1, 2, 3, 4, 5, 6, 13],
        vec![1, 2, 3, 4, 5, 6, usize::MAX],
    ] {
        let screen = CheckboxList::detect(&source.jpeg, 320, source.height.into()).unwrap();
        assert!(select(Choice { check }, screen, source.clone()).is_err());
    }
    assert!(selected(
        &format!(r#"{{"check":[1{}]}}"#, " ".repeat(MAX_CHOICE_BYTES)),
        None
    )
    .is_none());
}
