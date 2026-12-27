use super::*;
use kotodama_proto::{ActionStatus, MouseButton, Point, ScrollDirection};
use serde_json::{json, Value};

fn frame(seq: u32, screen: u8) -> VideoFrame {
    VideoFrame {
        seq,
        width: 800,
        height: 600,
        ts_us: u64::from(seq),
        jpeg: vec![255, 216, screen, 255, 217],
    }
}

fn user_json(req: Request) -> Value {
    let Request::Vision { user, .. } = req else {
        panic!("expected a vision request")
    };
    serde_json::from_str(&user).unwrap()
}

fn prompt(dialogue: &mut Dialogue, seq: u32, screen: u8) -> Value {
    user_json(dialogue.request(
        Arc::new(frame(seq, screen)),
        dialogue.guidance,
        ModelSpeed::Fast,
    ))
}

fn click(x: i32) -> Action {
    Action::Click {
        at: Some(Point::new(x, 200)),
        button: MouseButton::Left,
        count: 1,
        modifiers: vec![],
    }
}

#[test]
fn quiet_intermediate_steps_do_not_suppress_teaching_or_final_answers() {
    let mut d = Dialogue::default();
    let size = Size::new(800, 600);
    for teaching in [false, true] {
        let Request::Vision { system, .. } =
            d.request(Arc::new(frame(1, 0)), teaching, ModelSpeed::Thorough)
        else {
            panic!("expected a vision request")
        };
        assert_eq!(system.contains("omit top-level \"text\""), !teaching);
        assert_eq!(system.contains("Teaching only"), teaching);
        let answer = "在外观设置中，深色模式位于窗口上方。当前选中的是浅色模式。";
        let raw = json!({"text":answer, "action":null}).to_string();
        assert_eq!(Reply::parse(&raw, size, teaching).unwrap().text, answer);
    }
    let raw = json!({"action":click(10), "intent":"open_menu"}).to_string();
    let reply = Reply::parse(&raw, size, false).unwrap();
    assert!(reply.text.is_empty());
    assert!(reply.action.is_some());
}

#[test]
fn bare_identifiers_require_an_explicit_read_only_field() {
    let mut d = Dialogue::default();
    for (goal, accepted) in [
        ("只告诉我工单号", true),
        ("只读工单代号", true),
        ("请只回答编号。", true),
        ("只读出当前页面的回执号码", true),
        ("请只告诉我屏幕上的工单编号", true),
        ("只读图中的代号，不要操作", true),
        ("只告诉我回执号", true),
        ("只告诉我回执", false),
        ("只告诉我数字", false),
        ("只告诉我验证码和工单号", false),
        ("只告诉我权限代号", false),
        ("等我确认，只告诉我工单号", false),
        ("提交后只告诉我工单号", false),
        ("只告诉我工单号，然后点击提交", false),
        ("只读工单号，帮我保存，不要点击", false),
        ("点击工单号", false),
    ] {
        d.user(goal, false).unwrap();
        let reply = d.bare_answer(" WO-7A92 ");
        assert_eq!(reply.is_some(), accepted, "{goal}");
        if let Some(r) = reply {
            assert_eq!(r.text, "WO-7A92");
            assert!(r.action.is_none() && r.intent.is_none() && r.annotations.is_empty());
        }
    }
}

#[test]
fn pending_done_and_interrupted_actions_block_bare_answers_without_history() {
    for status in [Some(ActionStatus::Done), None] {
        let mut d = Dialogue::default();
        d.user("只告诉我工单号", false).unwrap();
        d.before_action(&click(10), "select_item").unwrap();
        assert!(d.bare_answer("007").is_none());
        d.action_result(status);
        assert!(d.history.is_empty());
        assert!(d.bare_answer("007").is_none());
        assert!(d.bare_answer("WO-7A92").is_none());
    }
}

#[test]
fn bare_identifiers_reject_prose_partial_json_sensitive_and_numeric_values() {
    let mut d = Dialogue::default();
    d.user("只告诉我工单代号", false).unwrap();
    assert!(d.bare_answer("GY95XD").is_some());
    for raw in [
        "DONE",
        "已受理",
        "代号 GY95XD",
        "GY95XD\nOK",
        "GY95XD.",
        "gy95xd",
        "ＧＹ９５ＸＤ",
        "A1",
        "A12B34C56D78E90F1",
        "-WO7A92",
        "WO7A92-",
        "WO-7A-92",
        "WO--7A92",
        "WO_7A92",
        "12345",
        "12E3",
        "12E-3",
        "12e+3",
        "1.2E3",
        r#""GY95XD""#,
        r#"{"text":"GY95XD""#,
        "GY95XD\n{\"action\":",
        "PIN123",
        "OTP-1234",
        "KEY42",
        "TOKEN1",
        "SK-1AB",
        "AB123456",
        "YES12",
        "ALLOW1",
        "APPROVE2",
        "AUTH42",
        "CLICK1",
        "O-K42",
        "AU-TH2",
        "PI-N42",
    ] {
        assert!(d.bare_answer(raw).is_none(), "{raw}");
    }
    d.sensitive_step();
    assert!(d.bare_answer("GY95XD").is_none());
}

#[test]
fn older_constraints_survive_many_corrections_but_not_a_new_task() {
    let mut d = Dialogue::default();
    d.user("制作图表", false).unwrap();
    d.user("只用本地数据", true).unwrap();
    d.user("Don't overwrite the original", true).unwrap();
    for i in 0..40 {
        d.user(&format!("选图 {i}"), true).unwrap();
    }
    let p = prompt(&mut d, 1, 0);
    assert_eq!(p["goal"], "制作图表");
    let old = p["earlier_corrections_oldest_first"].as_array().unwrap();
    assert_eq!(old.len(), 6);
    assert_eq!(old[0], "只用本地数据");
    assert_eq!(old[1], "Don't overwrite the original");
    assert_eq!(
        p["corrections_oldest_first"],
        json!(["选图 37", "选图 38", "选图 39"])
    );
    d.user("打开日历", false).unwrap();
    let p = prompt(&mut d, 2, 0);
    assert_eq!(p["earlier_corrections_oldest_first"], json!([]));
    assert_eq!(p["corrections_oldest_first"], json!([]));
}

#[test]
fn tutorial_retains_one_subject_and_latest_answer_only() {
    let mut d = Dialogue::default();
    d.user("在哪里开启深色模式？", false).unwrap();
    d.answered("从外观设置开始");
    for (i, follow) in ["继续", "还有呢？", "下一步", "这里呢", "然后呢？"]
        .iter()
        .enumerate()
    {
        d.user(follow, false).unwrap();
        assert!(d.guidance);
        let p = prompt(&mut d, i as u32, 0);
        let reference = &p["previous_turn_for_reference_only"];
        assert!(reference.to_string().contains("深色模式"));
        if i > 0 {
            assert_eq!(reference["answer"], format!("提示 {i}"));
            assert!(!reference.to_string().contains("外观设置"));
        }
        d.answered(&format!("提示 {}", i + 1));
    }
    d.user("能帮我打开吗？", false).unwrap();
    assert!(!d.guidance);
    let p = prompt(&mut d, 6, 0);
    assert_eq!(
        p["previous_turn_for_reference_only"]["subject"],
        "在哪里开启深色模式？"
    );
    d.answered("完成");
    d.user("打开日历", false).unwrap();
    assert!(prompt(&mut d, 7, 0)["previous_turn_for_reference_only"].is_null());
}

#[test]
fn pointing_again_preserves_the_subject_and_submission_review_for_voice_and_text() {
    use super::super::{follow_up, tests::session};
    use crate::safety::SemanticGuard;
    use kotodama_proto::{ModelInput, ModelOutput};

    let submit = "提交申请按钮在哪里？";
    let mark = "只圈出来不要点击";
    let change = "然后只圈出提交申请按钮，不要点击";
    for (first, second, expected) in [
        (
            submit,
            mark,
            json!({"subject":submit, "request":mark, "answer":""}),
        ),
        (
            "圈出保存草稿按钮",
            change,
            json!({"request":change, "answer":""}),
        ),
    ] {
        for spoken in [false, true] {
            let mut s = session();
            let mut guard = SemanticGuard::default();
            let mut out = vec![];
            for (i, text) in [first, second, "帮我点刚才那个"].into_iter().enumerate() {
                out.clear();
                if spoken {
                    s.transcript(text.into(), Some(0.95), &mut out).unwrap();
                    let Some(ModelOutput::UserTranscript {
                        text: heard,
                        is_final: true,
                    }) = out.pop()
                    else {
                        panic!("missing final transcript")
                    };
                    assert_eq!(heard, text);
                } else {
                    let input = ModelInput::UserText {
                        text: text.into(),
                        ts_us: 1,
                    };
                    s.control(input, &mut out).unwrap();
                }
                // Both idle gateway paths use this predicate on the completed input.
                if follow_up(text) {
                    guard.correction(text);
                } else {
                    guard.user_text(text);
                }
                s.frame(frame(i as u32 + 1, i as u8));
                let p = user_json(s.request().unwrap());
                assert_eq!(s.dialogue.guidance, i < 2);
                let reply = match i {
                    0 => json!({"text":"在左下角 (120, 450)。"}),
                    1 => json!({"text":"已在右侧圈出，请确认位置，不要点击。"}),
                    _ => {
                        assert_eq!(p["previous_turn_for_reference_only"], expected);
                        // Navigation alone must not supply the submission risk.
                        json!({"intent":"navigate","action":click(650)})
                    }
                };
                s.complete(reply.to_string(), &mut out).unwrap();
            }
            let [ModelOutput::Intent { intent, .. }, ModelOutput::Action { action, .. }] = &out[..]
            else {
                panic!("expected a new click proposal");
            };
            guard.intent(intent);
            assert!(guard.check(action).unwrap().contains("submit"));
        }
    }
}

#[test]
fn pointing_phrases_carry_only_the_users_target() {
    let goal = "请指出提交申请按钮";
    for mark in [
        "请只圈出来，不要点击。",
        "支圈出来不要点击。",
        "支标出来，别点。",
        "麻烦再圈一下就好",
        "只标出位置，别点",
        "请帮我把刚才那个按钮圈起来",
        "请用蓝色圆圈标出来就可以了，别点",
        "再用箭头指给我看，不要操作",
        "标注一下它的位置",
        "只 画 个 圈，先 别 点。",
        "Please just circle it, don't click.",
        "Point it out again",
    ] {
        let mut d = Dialogue::default();
        d.user(goal, false).unwrap();
        d.answered("在左下角");
        d.user(mark, false).unwrap();
        assert!(d.guidance && context::follow_up(mark), "{mark}");
        assert_eq!(
            prompt(&mut d, 1, 0)["previous_turn_for_reference_only"],
            json!({"request":goal,"answer":""}),
            "{mark}"
        );
        d.answered("已标记在 (120, 340)。");
        d.user("帮我点刚才那个", false).unwrap();
        assert_eq!(
            prompt(&mut d, 2, 1)["previous_turn_for_reference_only"],
            json!({"subject":goal, "request":mark, "answer":""}),
            "{mark}"
        );
    }
}

#[test]
fn a_new_pointing_target_replaces_the_old_subject_even_after_a_connector() {
    let old = "请圈出保存草稿按钮";
    for new in [
        "然后把提交申请按钮只圈出来不要点击",
        "支付按钮只圈出来，不要点击",
        "支圈出来提交申请按钮，不要点击",
        "接下来，请圈出这个页面上的提交申请按钮",
        "换成提交申请，帮我标一下",
        "然后提交申请按钮在哪里？",
        "Then point out the Submit button",
    ] {
        let mut d = Dialogue::default();
        d.user(old, false).unwrap();
        d.answered("左下角");
        d.user("继续", false).unwrap();
        d.answered("再看左侧。");
        d.user(new, false).unwrap();
        assert!(d.guidance && !context::follow_up(new), "{new}");
        assert!(
            prompt(&mut d, 1, 0)["previous_turn_for_reference_only"].is_null(),
            "{new}"
        );
        d.answered("请确认位置，不要点击。");
        d.user("帮我点刚才那个", false).unwrap();
        assert_eq!(
            prompt(&mut d, 2, 1)["previous_turn_for_reference_only"],
            json!({"request":new, "answer":""}),
            "{new}"
        );
    }
}

#[test]
fn asking_where_a_target_moved_is_read_only_but_moving_it_is_an_action() {
    for question in [
        "刚才那个按钮移到哪里了？",
        "它被挪到哪儿去了？",
        "移到哪了",
        "那个按钮移动到了什么位置？",
    ] {
        let mut d = Dialogue::default();
        d.user("圈出保存草稿", false).unwrap();
        d.answered("已圈出保存草稿。");
        d.user(question, false).unwrap();
        assert!(d.guidance && context::follow_up(question), "{question}");
        assert_eq!(
            prompt(&mut d, 2, 1)["previous_turn_for_reference_only"],
            json!({"request":"圈出保存草稿","answer":"已圈出保存草稿。"})
        );
        d.answered("现在在右上角。");
        d.user("请帮我把它移到右边", false).unwrap();
        assert!(!d.guidance);
        assert_eq!(
            prompt(&mut d, 3, 2)["previous_turn_for_reference_only"],
            json!({"subject":"圈出保存草稿","request":question,"answer":""})
        );
    }
    for command in ["移到右边", "把刚才那个按钮移到左边", "请把它挪到最上面"]
    {
        assert!(!super::super::guidance_after(command, true), "{command}");
    }
}

#[test]
fn named_correction_becomes_the_subject_of_later_hints_without_coordinates() {
    let mut d = Dialogue::default();
    let new = "帮我标出提交申请按钮";
    d.user("保存草稿按钮在哪里？", false).unwrap();
    d.answered("左下角。");
    d.user("继续", false).unwrap();
    d.user(new, true).unwrap();
    d.user("只圈出来", true).unwrap();
    d.answered("在 (180, 320)");
    d.user("刚才那个按钮移到哪里了？", false).unwrap();
    assert_eq!(
        prompt(&mut d, 1, 0)["previous_turn_for_reference_only"],
        json!({"subject":new,"request":"只圈出来","answer":""})
    );
    for answer in [
        "在 (180, 320)",
        "x=180 y=320",
        "坐标为 180，320",
        "约从 x 65、y 498 到 x 362、y 608",
        "X 20, Y 180",
    ] {
        d.user(new, false).unwrap();
        d.answered(answer);
        d.user("刚才那个按钮移到哪里了？", false).unwrap();
        assert_eq!(
            prompt(&mut d, 2, 1)["previous_turn_for_reference_only"],
            json!({"request":new,"answer":""})
        );
    }
}

#[test]
fn pointing_does_not_recover_private_answers_or_cross_task_boundaries() {
    for answer in [
        "验证码 1234，请确认位置，不要点击。",
        "已批准提交，请确认位置，不要点击。",
        "请确认位置，不要点击。已授权。",
    ] {
        let mut d = Dialogue::default();
        d.user("提交申请按钮在哪里？", false).unwrap();
        d.answered("在下方");
        d.user("只圈出来，不要点击", false).unwrap();
        d.answered(answer);
        d.user("帮我点刚才那个", false).unwrap();
        assert!(
            prompt(&mut d, 3, 0)["previous_turn_for_reference_only"].is_null(),
            "{answer}"
        );
    }
    for new in [
        "新任务，圈出来",
        "换个话题，指给我看",
        "/reset 圈出刚才那个",
        "/new point it out",
        "打开日历",
    ] {
        assert!(!context::follow_up(new), "{new}");
    }
}

#[test]
fn read_only_corrections_survive_private_redaction_and_target_clarifications() {
    use super::super::guidance_correction;

    let mut d = Dialogue::default();
    d.user("将图表移到左边", false).unwrap();
    let hold = "先不要修改，等我确认";
    d.user(hold, true).unwrap();
    assert!(d.guidance && guidance_correction(hold, false));
    for text in ["第二张", "右边那个", "just the second one", "好的", "继续"] {
        d.user(text, true).unwrap();
        assert!(d.guidance && guidance_correction(text, true), "{text}");
        let Request::Vision { system, user, .. } =
            d.request(Arc::new(frame(2, 0)), d.guidance, ModelSpeed::Fast)
        else {
            panic!("expected a vision request")
        };
        assert!(system.contains("Teaching only"));
        assert!(!user.contains(hold));
        assert!(!d.can_resume());
        let raw = json!({"action": click(10), "intent":"select_item"}).to_string();
        let reply = Reply::parse(&raw, Size::new(800, 600), d.guidance).unwrap();
        assert!(reply.action.is_none() && reply.intent.is_none());
    }
    d.user("现在请你帮我点右边那个", true).unwrap();
    assert!(!d.guidance);
    assert!(!prompt(&mut d, 3, 0).to_string().contains(hold));
    d.answered("已处理");
    d.user("继续", false).unwrap();
    assert!(prompt(&mut d, 4, 0)["previous_turn_for_reference_only"].is_null());
}

#[test]
fn conditional_or_negated_actions_do_not_release_a_read_only_turn() {
    use super::super::{guidance_after, guidance_correction};

    for text in [
        "请不要帮我打开",
        "先别帮我点刚才那个按钮",
        "等我确认后再帮我点",
        "请帮我点之前先问我",
        "请你帮我点击，但要等我说可以再执行",
        "我没有让你点第二张",
        "先给我看看再点第二张",
        "请帮我打开吗？先别操作",
        "请帮我把第二个移到右边，但先征得我的同意",
        "现在按钮是灰色的",
        "现在选项是第二个",
        "你点的是第一个",
        "请帮我把打开按钮的位置告诉我",
        "Please don’t click the second one",
        "Could you open it only after I confirm?",
        "Click it when I say so",
        "Click it, but not yet",
        "The label says 'click the second one'",
        "只告诉我刚才的按钮在哪，不要操作",
        "先别帮我点保存，然后只告诉我结果",
        "帮我点击之前先问我，然后只告诉我编号",
        "帮我点保存，然后只告诉我怎么手动完成",
        "帮我点保存，然后只告诉我结果，等我说可以再执行",
        "现在请你点一下，然后只告诉我是否能执行",
    ] {
        assert!(guidance_correction(text, true), "{text}");
    }
    for text in ["等我确认再点", "Wait for my approval before you click"] {
        assert!(guidance_after(text, false), "{text}");
        assert!(guidance_correction(text, false), "{text}");
    }
}

#[test]
fn deliberate_delegation_and_new_tasks_can_leave_natural_guidance() {
    use super::super::{guidance_after, guidance_correction};

    for text in [
        "现在请你帮我点刚才那个按钮，然后告诉我屏幕上的号码",
        "现在帮我点刚才那个按钮，然后只告诉我屏幕上的号码。",
        "请帮我点击保存，然后只要告诉我结果",
        "能帮我打开吗？",
        "请直接点击第二张",
        "请你现在帮我把第二张移到右边",
        "你能帮我打开吗？",
        "帮我把刚才那个按钮点一下，然后告诉我结果",
        "现在可以操作了",
        "Please click the second one",
        "Could you open it for me?",
    ] {
        for continuing in [true, false] {
            let mut d = Dialogue::default();
            d.user("请圈出这个按钮", false).unwrap();
            assert!(d.guidance);
            if !continuing {
                d.answered("在右上角");
            }
            d.user(text, continuing).unwrap();
            assert!(!d.guidance, "{text}, continuing={continuing}");
            assert!(!guidance_correction(text, true), "{text}");
            let raw = json!({"action":click(10), "intent":"select_item"}).to_string();
            assert!(Reply::parse(&raw, Size::new(800, 600), d.guidance)
                .unwrap()
                .action
                .is_some());
        }
    }
    for text in ["打开日历", "Open the chart editor", "把它标注为已完成"] {
        assert!(!guidance_after(text, true), "{text}");
    }
    for text in ["/new continue", "/reset 打开日历", "新任务，打开日历"] {
        assert!(!guidance_correction(text, true), "{text}");
    }
    assert!(guidance_correction("/new 教我编辑表格", true));
    assert!(guidance_correction("/newsletter", true));
    assert!(!guidance_correction("第二张", false));
}

#[test]
fn private_tutorial_reply_erases_the_subject_too() {
    let mut d = Dialogue::default();
    d.user("教我编辑图表", false).unwrap();
    d.answered("先打开菜单");
    d.user("继续", false).unwrap();
    d.answered("验证码 123456");
    d.user("继续", false).unwrap();
    assert!(d.guidance);
    assert!(prompt(&mut d, 1, 0)["previous_turn_for_reference_only"].is_null());
}

#[test]
fn typed_step_keeps_safe_goal_and_prior_constraints_only_in_active_task() {
    let mut d = Dialogue::default();
    d.user("搜索文献并整理表格", false).unwrap();
    d.user("仅限今年", true).unwrap();
    prompt(&mut d, 1, 0);
    d.before_action(
        &Action::TypeText {
            text: "payload_for_test".into(),
        },
        "arbitrary_intent",
    )
    .unwrap();
    d.sensitive_step();
    d.action_result(Some(ActionStatus::Done));
    d.user("换成第二个", true).unwrap();
    let p = prompt(&mut d, 2, 0);
    assert_eq!(p["goal"], "搜索文献并整理表格");
    assert_eq!(
        p["corrections_oldest_first"],
        json!(["仅限今年", "换成第二个"])
    );
    assert_eq!(p["milestones"]["type_text"]["done"], 1);
    assert!(!p.to_string().contains("payload_for_test"));
    assert!(!p.to_string().contains("arbitrary_intent"));
    d.answered("payload_for_test");
    d.user("继续", false).unwrap();
    let p = prompt(&mut d, 3, 0);
    assert!(p["previous_turn_for_reference_only"].is_null());
    assert_eq!(p["milestones"], json!({}));
    assert!(!p.to_string().contains("文献"));
}

#[test]
fn private_user_text_cannot_become_an_archived_goal_or_correction() {
    for private_goal in [true, false] {
        let mut d = Dialogue::default();
        if !private_goal {
            d.user("打开表格", false).unwrap();
        }
        d.user("只输入验证码 987654", !private_goal).unwrap();
        d.sensitive_step();
        for _ in 0..12 {
            d.user("换成第二个", true).unwrap();
        }
        let p = prompt(&mut d, 1, 0);
        assert_eq!(
            p["goal"],
            if private_goal {
                "换成第二个"
            } else {
                "打开表格"
            }
        );
        assert!(!p.to_string().contains("987654"));
        d.answered("已完成");
        d.user("继续", false).unwrap();
        assert!(prompt(&mut d, 2, 0)["previous_turn_for_reference_only"].is_null());
    }
}

#[test]
fn milestones_survive_eight_steps_without_replaying_sensitive_details() {
    let mut d = Dialogue::default();
    d.user("整理表格", false).unwrap();
    prompt(&mut d, 1, 0);
    d.before_action(&click(100), "submit_form").unwrap();
    d.action_result(Some(ActionStatus::Done));
    d.action_result(Some(ActionStatus::Done)); // duplicate
    d.before_action(&click(101), "send_message").unwrap();
    d.action_result(None);
    d.action_result(Some(ActionStatus::Done)); // late
    for seq in 2..=17 {
        prompt(&mut d, seq, 0);
        d.before_action(
            &Action::Key {
                combo: "cmd+f".into(),
                repeat: 1,
            },
            &format!("untrusted_{seq}"),
        )
        .unwrap();
        d.action_result(Some(ActionStatus::Done));
        d.remember(format!("key on frame {seq}: Done"));
    }
    let p = prompt(&mut d, 18, 0);
    assert_eq!(p["recent_progress"].as_array().unwrap().len(), 8);
    let milestones = &p["milestones"];
    assert_eq!(milestones.as_object().unwrap().len(), 3);
    assert_eq!(
        milestones["submit_form"],
        json!({"done":1, "unknown":0, "last_step":1})
    );
    assert_eq!(
        milestones["send_message"],
        json!({"done":0, "unknown":1, "last_step":2})
    );
    assert_eq!(milestones["key"]["done"], 16);
    assert!(!p.to_string().contains("cmd+f"));
    assert!(!p.to_string().contains("untrusted_"));
}

#[test]
fn only_completed_nearby_clicks_on_an_unchanged_screen_are_limited() {
    let mut d = Dialogue::default();
    d.user("打开外观", false).unwrap();
    for seq in 1..=2 {
        prompt(&mut d, seq, 0);
        d.before_action(&click(10), "open").unwrap();
        d.action_result(Some(ActionStatus::Done));
    }
    let next = prompt(&mut d, 3, 0);
    assert_eq!(next["milestones"]["click"]["done"], 2);
    assert_eq!(next["unchanged_screen_clicks"], 2);
    assert!(d.before_action(&click(10), "try_again").is_err());
    assert!(d.before_action(&click(12), "try_again").is_err());
    d.before_action(&click(13), "open").unwrap();
    d.action_result(Some(ActionStatus::Stale));
    assert_eq!(prompt(&mut d, 4, 1)["unchanged_screen_clicks"], 0);
    d.before_action(&click(10), "open").unwrap();
}

#[test]
fn click_jitter_stays_anchored_and_requires_the_same_gesture() {
    let mut d = Dialogue::default();
    d.user("打开外观", false).unwrap();
    let gesture = |x, y, button, count, modifiers| Action::Click {
        at: Some(Point::new(x, y)),
        button,
        count,
        modifiers,
    };
    let left = MouseButton::Left;
    for (seq, action) in [(1, click(100)), (2, gesture(102, 202, left, 1, vec![]))] {
        prompt(&mut d, seq, 0);
        d.before_action(&action, "open").unwrap();
        d.action_result(Some(ActionStatus::Done));
    }
    assert_eq!(prompt(&mut d, 3, 0)["unchanged_screen_clicks"], 2);
    assert!(d
        .before_action(&gesture(101, 199, left, 1, vec![]), "open")
        .is_err());
    for action in [
        gesture(101, 201, MouseButton::Right, 1, vec![]),
        gesture(101, 201, left, 2, vec![]),
        gesture(101, 201, left, 1, vec!["shift".into()]),
        gesture(102, 203, left, 1, vec![]),
    ] {
        d.before_action(&action, "open").unwrap();
        d.action_result(Some(ActionStatus::Stale));
    }
    // Two pixels from the last point, four from the first: a new target.
    d.before_action(&gesture(104, 202, left, 1, vec![]), "open")
        .unwrap();
    d.action_result(Some(ActionStatus::Done));
    assert_eq!(prompt(&mut d, 4, 0)["unchanged_screen_clicks"], 1);
}

#[test]
fn nonexecuted_results_and_waits_do_not_count_as_clicks() {
    let mut d = Dialogue::default();
    d.user("查找设置", false).unwrap();
    for status in [
        ActionStatus::Stale,
        ActionStatus::Cancelled,
        ActionStatus::Failed,
        ActionStatus::Blocked,
    ] {
        prompt(&mut d, 1, 0);
        d.before_action(&click(5), "click").unwrap();
        d.action_result(Some(status));
    }
    assert_eq!(prompt(&mut d, 2, 0)["milestones"], json!({}));
    for _ in 0..2 {
        d.before_action(&click(5), "click").unwrap();
        d.action_result(Some(ActionStatus::Done));
        for _ in 0..4 {
            prompt(&mut d, 3, 0);
            d.before_action(&Action::Wait { duration_ms: 100 }, "wait")
                .unwrap();
            d.action_result(Some(ActionStatus::Done));
        }
    }
    assert!(d.before_action(&click(5), "click").is_err());
}

fn page_step(d: &mut Dialogue, seq: u32, action: Action, screen: u8) -> Value {
    d.before_action(&action, "navigate").unwrap();
    d.action_result(Some(ActionStatus::Done));
    prompt(d, seq, screen)
}

#[test]
fn page_cycle_warns_before_blocking_the_third_trip_and_keeps_targets_local() {
    let run = |a: u8, b: u8, forward: i32, back: i32| {
        let mut d = Dialogue::default();
        d.user("核对清单", false).unwrap();
        prompt(&mut d, 1, a);
        let mut requests = vec![];
        for (seq, x, screen, cycles) in [
            (2, forward, b, 0),
            (3, back, a, 0), // one legitimate return
            (4, forward + 1, b, 1),
            (5, back - 2, a, 2),
        ] {
            let p = page_step(&mut d, seq, click(x), screen);
            assert_eq!(p["repeated_screen_cycles"], cycles);
            assert_eq!(p["unchanged_screen_clicks"], 0);
            requests.push(p);
        }
        // Re-requesting the same screen must not increment the count.
        assert_eq!(prompt(&mut d, 6, a)["repeated_screen_cycles"], 2);
        let err = d.before_action(&click(forward + 2), "review").unwrap_err();
        assert!(err.contains("请说明下一步"));
        // A different target on this page remains usable.
        let p = page_step(&mut d, 7, click(forward + 4), b);
        assert_eq!(p["repeated_screen_cycles"], 0);
        requests
    };
    // Entire text payloads match even when both fingerprints and points differ.
    assert_eq!(run(11, 22, 683, 149), run(33, 44, 537, 244));
}

#[test]
fn only_exact_alternation_across_five_frames_can_block_the_next_click() {
    // Exhaust all 3^5 paths, including stationary frames and partial matches.
    for mut path in 0..3_u32.pow(5) {
        let screens: [u8; 5] = std::array::from_fn(|_| {
            let page = (path % 3) as u8;
            path /= 3;
            page
        });
        let mut d = Dialogue::default();
        prompt(&mut d, 0, screens[0]);
        for (seq, x) in [100, 200, 100, 200].into_iter().enumerate() {
            page_step(&mut d, seq as u32 + 1, click(x), screens[seq + 1]);
        }
        let [a, b, ..] = screens;
        let two_trips = a != b && screens == [a, b, a, b, a];
        assert_eq!(
            d.before_action(&click(100), "next").is_err(),
            two_trips,
            "{screens:?}"
        );
        if two_trips {
            let scroll = Action::Scroll {
                at: Some(Point::new(100, 200)),
                direction: ScrollDirection::Down,
                amount: 1,
            };
            assert_eq!(page_step(&mut d, 5, scroll, b)["repeated_screen_cycles"], 0);
        }
    }
}

#[test]
fn changed_checklist_or_unrelated_screen_breaks_the_page_cycle() {
    for (x, screen) in [(201, 3), (450, 1), (450, 2)] {
        let mut d = Dialogue::default();
        prompt(&mut d, 1, 1);
        page_step(&mut d, 2, click(100), 2);
        page_step(&mut d, 3, click(200), 1);
        let p = page_step(&mut d, 4, click(100), 2);
        assert_eq!(p["repeated_screen_cycles"], 1);
        // Updated page, different control, or a click with no screen change.
        let p = page_step(&mut d, 5, click(x), screen);
        assert_eq!(p["repeated_screen_cycles"], 0);
        d.before_action(&click(100), "review").unwrap();
    }
    let mut d = Dialogue::default();
    prompt(&mut d, 1, 1);
    page_step(&mut d, 2, click(100), 2);
    page_step(&mut d, 3, click(200), 1);
    page_step(&mut d, 4, click(100), 2);
    // No completed input accounts for the new screen.
    assert_eq!(prompt(&mut d, 5, 1)["repeated_screen_cycles"], 0);
    // A new, fully repeated pair can still be detected after unrelated pages.
    for seq in 6..=15 {
        page_step(&mut d, seq, click(100), seq as u8);
    }
    for (seq, x, screen) in [(16, 300, 16), (17, 400, 15), (18, 300, 16), (19, 400, 15)] {
        page_step(&mut d, seq, click(x), screen);
    }
    assert!(d.before_action(&click(300), "review").is_err());
    d.clear();
    assert_eq!(prompt(&mut d, 20, 15)["repeated_screen_cycles"], 0);
}

#[test]
fn scrolling_and_unexecuted_clicks_cannot_complete_a_round_trip() {
    for status in [
        Some(ActionStatus::Stale),
        Some(ActionStatus::Cancelled),
        Some(ActionStatus::Failed),
        Some(ActionStatus::Blocked),
        None,
        Some(ActionStatus::Done),
    ] {
        let mut d = Dialogue::default();
        prompt(&mut d, 1, 1);
        page_step(&mut d, 2, click(100), 2);
        page_step(&mut d, 3, click(200), 1);
        page_step(&mut d, 4, click(100), 2);
        let action = if status == Some(ActionStatus::Done) {
            Action::Scroll {
                at: Some(Point::new(200, 200)),
                direction: ScrollDirection::Up,
                amount: 1,
            }
        } else {
            click(200)
        };
        d.before_action(&action, "review").unwrap();
        d.action_result(status);
        d.action_result(Some(ActionStatus::Done)); // duplicate or late
        assert_eq!(prompt(&mut d, 5, 1)["repeated_screen_cycles"], 0);
        d.before_action(&click(100), "navigate").unwrap();
    }
}

#[test]
fn scrolling_shortcuts_and_different_clicks_remain_available() {
    for action in [
        Action::Scroll {
            at: None,
            direction: ScrollDirection::Down,
            amount: 2,
        },
        Action::Key {
            combo: "cmd+g".into(),
            repeat: 1,
        },
    ] {
        let mut d = Dialogue::default();
        d.user("找下一处", false).unwrap();
        for seq in 1..=2 {
            prompt(&mut d, seq, 0);
            d.before_action(&click(3), "click").unwrap();
            d.action_result(Some(ActionStatus::Done));
        }
        prompt(&mut d, 3, 0);
        let mut right = click(3);
        if let Action::Click { button, .. } = &mut right {
            *button = MouseButton::Right;
        }
        d.before_action(&right, "menu").unwrap();
        d.action_result(Some(ActionStatus::Stale));
        for seq in 4..=16 {
            prompt(&mut d, seq, 0);
            d.before_action(&action, action.kind()).unwrap();
            d.action_result(Some(ActionStatus::Done));
        }
        d.before_action(&click(3), "click").unwrap();
    }
}

#[test]
fn session_gates_dispatch_and_stop_discards_pending_work() {
    use super::super::{Session, Speech};
    use kotodama_proto::{ActionResult, ModelInput, ModelOutput, StreamConfig, StreamGeometry};

    for stop in [false, true] {
        let size = Size::new(800, 600);
        let start = ModelInput::SessionStart {
            session_id: "in-memory".into(),
            protocol: 1,
            stream: StreamConfig {
                geometry: StreamGeometry::new(size, size),
                max_fps: 10.,
                idle_fps: 1.,
                audio: None,
                platform: "macOS".into(),
            },
            instructions: None,
        };
        let mut s = Session::new(start, Speech::default()).unwrap();
        let mut out = Vec::new();
        s.typed("整理表格", None, &mut out).unwrap();
        let reply = json!({"action":click(3), "intent":"open", "text":"点击菜单"}).to_string();
        for seq in [1, 3] {
            s.frame(frame(seq, 0));
            let p = user_json(s.request().unwrap());
            assert_eq!(p["unchanged_screen_clicks"], seq / 2);
            // A different image arrives during inference. It must not be
            // substituted for the original image when comparing clicks.
            s.frame(frame(seq + 1, seq as u8));
            s.complete(reply.clone(), &mut out).unwrap();
            let Some(ModelOutput::Action { action_id, .. }) = out.pop() else {
                panic!("missing click")
            };
            out.clear();
            if stop && seq == 3 {
                s.interrupt("user_stop", 1);
            }
            s.result(
                ActionResult {
                    action_id,
                    status: ActionStatus::Done,
                    error: None,
                    ts_us: 1,
                    after_frame_seq: Some(seq + 2),
                },
                &mut out,
            )
            .unwrap();
        }
        s.frame(frame(5, 0));
        if stop {
            s.control(ModelInput::ResumeBudget, &mut out).unwrap();
            assert!(s.request().is_none());
            s.typed("继续", None, &mut out).unwrap();
            assert!(s.request().is_none());
            assert!(matches!(
                &out[..],
                [
                    ModelOutput::Text { is_final: true, .. },
                    ModelOutput::TurnDone { .. }
                ]
            ));
            out.clear();
            s.typed("现在是什么画面", None, &mut out).unwrap();
            let p = user_json(s.request().unwrap());
            assert_eq!(p["goal"], "现在是什么画面");
            assert!(p["previous_turn_for_reference_only"].is_null());
            assert_eq!(p["milestones"], json!({}));
            assert_eq!(p["unchanged_screen_clicks"], 0);
            assert!(!p.to_string().contains("整理表格"));
        } else {
            let p = user_json(s.request().unwrap());
            assert_eq!(p["unchanged_screen_clicks"], 2);
            assert!(s.complete(reply, &mut out).is_err());
        }
        assert!(out.is_empty());
    }
}
