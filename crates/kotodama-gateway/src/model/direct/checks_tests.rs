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
    let mut raw = RawFrame::solid(320, 240, [255; 3]);
    let mut pixel = |x: u32, y: u32, value: u8| {
        let offset = ((y * 320 + x) * 4) as usize;
        raw.rgba[offset..offset + 3].fill(value);
    };
    for y in [52, 120, 188] {
        for v in y - 14..y + 14 {
            for u in 34..62 {
                if tick && y == 52 || !(36..60).contains(&u) || !(y - 12..y + 12).contains(&v) {
                    pixel(u, v, 45);
                }
            }
        }
        for v in y - 6..y + 6 {
            for u in 83..98 {
                pixel(u, v, 40);
            }
        }
    }
    if tick {
        for i in 0..=12 {
            let y = if i <= 4 { 53 + i } else { 57 - (i - 4) * 4 / 3 };
            for u in 41 + i..44 + i {
                for v in y - 1..y + 2 {
                    pixel(u, v, 255);
                }
            }
        }
    }
    VideoFrame {
        seq,
        width: 320,
        height: 240,
        ts_us: seq.into(),
        jpeg: encode_jpeg(&raw.to_rgb_scaled(raw.size()), 85),
    }
}

fn done(id: &str, seq: Option<u32>) -> ActionResult {
    ActionResult {
        action_id: id.into(),
        status: ActionStatus::Done,
        error: None,
        ts_us: 1,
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
    let Decision::Text(text) = s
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
    let service: Service = Arc::new(|request, _, _| {
        let Request::Vision { user, system, .. } = request else {
            panic!()
        };
        assert!(!user.contains("empty_boxes"));
        assert!(!system.contains("empty_boxes"));
        Ok("reinspect".into())
    });
    assert!(matches!(
        s.selection_work()
            .decide(req, &service, &Weak::new(), &mut vec![]),
        Ok(Decision::Text(_))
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

#[test]
fn each_local_action_counts_and_rechecks_the_step_limit() {
    let (mut s, id) = acting();
    s.steps = MAX_STEPS;
    let mut out = vec![];
    s.result(done(&id, Some(2)), &mut out).unwrap();
    s.frame(frame(2, true));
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
            tokio::time::sleep(BETWEEN + Duration::from_millis(40)).await;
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
                            assert!(before.elapsed() >= BETWEEN);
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
