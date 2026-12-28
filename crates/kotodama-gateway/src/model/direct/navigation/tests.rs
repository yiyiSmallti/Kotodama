use super::*;
use kotodama_ocr::Line;
use kotodama_proto::{Point, Size};

#[test]
fn bounded_complete_commands() {
    for (goal, n) in [
        ("先点击预览，再点击详情，然后点击下一页", 3),
        (
            "请帮我依次切换到「概览」、「产品参数」和“版本历史”标签。",
            3,
        ),
        ("先点预览再打开详情然后向下滚动两次", 4),
        ("依次点击商品详情、技术规格、评价、上一页", 4),
        ("先点预览，再详情，最后下一页", 3),
        ("请依次切换到第一章、第二章、第三章", 3),
        ("依次点击第一章、第二章、第三章、第四章、第五章、第六章、第七章、第八章、第九章、第十章、第十一章、第十二章", 12),
        ("按顺序点击标签A、标签B、标签C", 3),
        ("请 向 下 连 续 滚 动 ３ 屏。", 3),
        ("请帮我向下滚动三次，方便我阅读。", 3),
        ("往上滚动两次", 2),
        ("向上翻三页", 3),
        ("连续翻四页", 4),
        ("向下滚十次", 10),
        ("下滚9屏", 9),
        ("点击下一页十二次", 12),
        ("连续点２６次上一页", 26),
        ("往上翻三十二页", 32),
        ("翻一百零一页", 101),
        ("翻一百二十八页", 128),
        ("连续翻１９２页", 192),
        ("点击下一页三次", 3),
        ("连续点两次上一页", 2),
        ("向下滚动一次，然后再向下滚动一次", 2),
        ("Please scroll down 3 times.", 3),
        ("Scroll up twice", 2),
        ("Turn eight pages", 8),
        ("Turn nineteen pages", 19),
        ("Turn twenty-one pages", 21),
        ("Click next page twenty six times", 26),
        ("Scroll up one hundred thirty two times", 132),
        ("scroll down 8 times and click overview", 9),
        (
            "Click Preview, then click Details, then click Next Page.",
            3,
        ),
        ("Click “Preview”, then Details, then Next Page.", 3),
        ("Switch to Section 12 then Section 13", 2),
        ("Switch to Overview and then open Version History", 2),
        ("Click Next page twice", 2),
    ] {
        assert_eq!(Plan::parse(goal).map(|p| p.steps.len()), Some(n), "{goal}");
    }
}

#[test]
fn no_prefix_or_implicit_permission() {
    for goal in [
        "",
        "点击详情",
        "翻一页",
        "连续翻页",
        "翻0页",
        "向下滚动",
        "滚动三次",
        "向下滚动很多次",
        "向下滚一百二次",
        "下滚零次",
        "下滚01次",
        "下滚1 2次",
        "下滚十十次",
        "下滚二十零次",
        "翻两百页",
        "翻193页",
        "翻192页然后再翻一页",
        "点击下一页1二次",
        "向下滚动三",
        "向下滚动-2次",
        "翻到第3页",
        "连续翻2.5页",
        "先点击预览，再点击",
        "点预览，再点详情，然后",
        "点击预览，点击预览",
        "点预览，详情",
        "依次点击预览、详情、勾选所有",
        "先点击预览，然后点击任意按钮",
        "先点击预览，再点击删除预览",
        "向下滚动三次，等我确认",
        "先别点预览，再点详情",
        "如何点击预览再点详情",
        "请教我连续翻三页",
        "不要向下滚三次",
        "先点击预览，再点击确认",
        "向下滚动三次并提交",
        "打开历史，再打开设置",
        "点预览，点击申请权限按钮",
        "点击预览，点击“提交详情”",
        "点预览，下一步",
        "点击预览，再点同意",
        "请问向下滚动三次？",
        "向下滚动两次\n提交",
        "点预览，再点详\u{200b}情",
        "依次点击“预览、详情”",
        "scroll down 3 times if possible",
        "scroll down 3 times?",
        "scroll right twice",
        "scroll downtwice",
        "scroll up2 times",
        "scroll downthree screens",
        "点预览再点更新数据",
        "依次点击预览、运行分析",
        "依次点击预览、标签提交",
        "click preview and submit",
        "click preview then click go",
        "click next twice",
        "click preview then click confirm",
        "click preview and click upload preview",
        "click preview then click share details",
        "scroll down twice, then enter a value",
        "scroll down 192 times and click overview",
        "turn 18446744073709551615 pages",
        "turn +12 pages",
        "turn twenty twelve pages",
        "click overview twelve times",
        "do not click preview then click details",
    ] {
        assert!(Plan::parse(goal).is_none(), "{goal}");
    }
}
fn frame(n: u32) -> VideoFrame {
    VideoFrame {
        seq: n,
        ts_us: (n as u64 + 1) * 1000,
        width: 800,
        height: 600,
        jpeg: n.to_le_bytes().to_vec(),
    }
}

fn line(text: &str, x: u32, y: u32) -> Line {
    Line {
        text: text.into(),
        x,
        y,
        w: 16 * text.chars().count() as u32,
        h: 18,
        confidence: 0.96,
    }
}

fn panel(body: &str, page: u32) -> Vec<Line> {
    vec![
        line("文档浏览器", 40, 30),
        line("预览", 100, 65),
        line("详情", 200, 65),
        line("历史", 300, 65),
        line(body, 205, 180),
        line(&format!("第{page}页/共7页"), 335, 540),
        line("下一页", 610, 540),
        line("上一页", 110, 540),
    ]
}

fn reading(top: u32) -> Vec<Line> {
    vec![
        line("阅读窗口", 100, 50),
        line("A quiet morning", 210, top),
        line("A distant mountain", 210, top + 55),
        line("A wooden bridge", 210, top + 110),
        line("A passing train", 210, top + 165),
    ]
}

fn parsed(raw: &str) -> Reply {
    Reply::parse(raw, Size::new(800, 600), false).unwrap()
}

const PREVIEW: &str =
    r#"{"intent":"navigate","text":"点击预览","action":{"type":"click","at":{"x":113,"y":74}}}"#;
const FORWARD: &str =
    r#"{"intent":"next_page","text":"下一步","action":{"type":"click","at":{"x":633,"y":548}}}"#;
const DOWN: &str =
    r#"{"intent":"scroll","action":{"type":"scroll","direction":"down","amount":4}}"#;
const TOUR: &str = "先点击预览，再点击详情，然后点击下一页";

fn start(goal: &str, reply: &Reply, lines: Vec<Line>) -> Option<Pending> {
    Plan::parse(goal)?.start_with(reply, &frame(1), |f| Screen::new(f, lines))
}

fn tour() -> Pending {
    start(TOUR, &parsed(PREVIEW), panel("图书简介如下", 1)).unwrap()
}

fn receipt(n: u32) -> ActionResult {
    ActionResult {
        action_id: format!("action-{n}"),
        status: ActionStatus::Done,
        error: None,
        ts_us: frame(n).ts_us + 100,
        after_frame_seq: Some(n + 1),
    }
}

fn ready(p: Pending) -> Pending {
    let ack = receipt(p.before.stamp.seq);
    let p = p.receipt(&ack.action_id, &ack).unwrap();
    settled(p)
}

fn settled(mut p: Pending) -> Pending {
    p.observe(&frame(p.before.stamp.seq + 1), Instant::now());
    assert!(p.ready().is_some_and(|t| t > Instant::now()));
    // No sleeps, no scheduler or desktop. Advance just the debounce boundary.
    p.ack.as_mut().unwrap().ready = Instant::now();
    p
}

fn advance(p: Pending, lines: Vec<Line>) -> Option<Next> {
    let next = frame(p.before.stamp.seq + 1);
    p.next_with(&next, |f| Screen::new(f, lines))
}

fn click(p: Pending, lines: Vec<Line>, x: i32, y: i32) -> Pending {
    let Next::Step { reply, pending } = advance(p, lines).unwrap() else {
        panic!("missing click")
    };
    assert_eq!(
        reply.action,
        Some(Action::Click {
            at: Some(Point::new(x, y)),
            button: MouseButton::Left,
            count: 1,
            modifiers: vec![],
        })
    );
    assert_eq!(reply.intent.as_deref(), Some("navigate"));
    assert!(reply.annotations.is_empty());
    assert!(pending.ready().is_none());
    pending
}

#[test]
fn one_normal_reply_then_fresh_targets_and_verified_finish() {
    let mut next = panel("预览中的内容", 1);
    next[2].x += 18;
    let p = click(ready(tour()), next, 234, 74);
    let mut last = panel("详情页面内容", 1);
    last[6].y -= 10;
    let p = click(ready(p), last, 634, 539);
    assert!(matches!(
        advance(ready(p), panel("第二页正文", 2)),
        Some(Next::Done)
    ));
}

#[test]
fn repeated_scroll_requires_coherent_motion_and_a_new_reading_point() {
    let p = start("向下滚动三次", &parsed(DOWN), reading(200)).unwrap();
    let mut points = Vec::new();
    let mut p = ready(p);
    for y in [170, 140] {
        let Next::Step { reply, pending } = advance(p, reading(y)).unwrap() else {
            panic!()
        };
        let Some(Action::Scroll {
            at: Some(pt),
            direction: ScrollDirection::Down,
            amount: 4,
        }) = reply.action
        else {
            panic!()
        };
        points.push(pt);
        p = ready(pending);
    }
    assert_ne!(points[0], points[1]);
    assert!(matches!(advance(p, reading(110)), Some(Next::Done)));

    for mut lines in [reading(200), reading(230), reading(198)] {
        lines[0].text = "阅读窗口 10:45".into();
        let p = start("scroll down twice", &parsed(DOWN), reading(200)).unwrap();
        assert!(advance(ready(p), lines).is_none());
    }
    let mut only_one = reading(200);
    only_one[2].y -= 30;
    let mut conflicting = reading(165);
    conflicting[4].y += 70;
    for lines in [only_one, conflicting, panel("新的页面", 2)] {
        let p = start("往下滚2次", &parsed(DOWN), reading(200)).unwrap();
        assert!(advance(ready(p), lines).is_none());
    }
}

#[test]
fn paging_requires_the_requested_direction_counter_and_endpoint() {
    let run = || ready(start("连续翻三页", &parsed(FORWARD), panel("第一页内容", 2)).unwrap());
    for page in [1, 2, 4] {
        assert!(advance(run(), panel("正文已经全部变化", page)).is_none());
    }
    let mut other = panel("新的正文", 3);
    other[5].text = "3/9".into();
    assert!(advance(run(), other).is_none());
    let mut ambiguous = panel("新的正文", 3);
    ambiguous.push(line("Page 3 of 7", 100, 300));
    assert!(advance(run(), ambiguous).is_none());
    let mut no_marker = panel("新的正文", 3);
    no_marker.remove(5);
    assert!(advance(run(), no_marker).is_none());
    assert!(start("连续翻两页", &parsed(FORWARD), panel("末页内容", 7)).is_none());
    assert!(start("向上翻两页", &parsed(FORWARD), panel("中间内容", 4)).is_none());
    let p = click(run(), panel("第三页正文", 3), 634, 549);
    let p = click(ready(p), panel("第四页正文", 4), 634, 549);
    assert!(matches!(
        advance(ready(p), panel("第五页正文", 5)),
        Some(Next::Done)
    ));
}

#[test]
fn corrections_change_only_the_unissued_suffix_and_keep_evidence() {
    let p = ready(tour());
    let expires = p.expires();
    let p = settled(p.revise("跳过详情").unwrap());
    assert_eq!(p.expires(), expires);
    let p = click(p, panel("预览最新内容", 1), 634, 549);
    assert!(matches!(
        advance(ready(p), panel("第二页内容", 2)),
        Some(Next::Done)
    ));

    let p = settled(ready(tour()).revise("把下一步改成点击历史").unwrap());
    let p = click(p, panel("预览最新内容", 1), 316, 74);
    let p = click(ready(p), panel("历史页面内容", 1), 634, 549);
    assert!(matches!(
        advance(ready(p), panel("第二页内容", 2)),
        Some(Next::Done)
    ));

    let p = start("翻五页", &parsed(FORWARD), panel("第一页内容", 1)).unwrap();
    let p = click(ready(p), panel("第二页内容", 2), 634, 549);
    let p = settled(ready(p).revise("剩下只翻一页").unwrap());
    let p = click(p, panel("第三页内容", 3), 634, 549);
    assert!(matches!(
        advance(ready(p), panel("第四页内容", 4)),
        Some(Next::Done)
    ));

    let p = start("点击预览再点击详情", &parsed(PREVIEW), panel("原始正文", 1)).unwrap();
    let p = settled(ready(p).revise("跳过详情").unwrap());
    assert!(advance(p, panel("原始正文", 1)).is_none());
}
#[test]
fn never_accept_mismatched_or_non_navigation_replies() {
    let raw = [
        PREVIEW.replace("113", "213"),
        PREVIEW.replace("113", "132"), // exclusive right edge
        PREVIEW.replace("点击预览", "点击详情"),
        PREVIEW.replace("点击预览", "预览后提交"),
        PREVIEW.replace("navigate", "navigate_and_submit"),
        PREVIEW.replace("navigate", "select_option"),
        PREVIEW.replace("navigate", "open_details"),
        PREVIEW.replace("navigate", "open_review"),
        PREVIEW.replace("\"at\":", "\"count\":2,\"at\":"),
        PREVIEW.replace("\"at\":", "\"button\":\"middle\",\"at\":"),
        PREVIEW.replace("\"at\":", "\"modifiers\":[\"cmd\"],\"at\":"),
        r#"{"action":{"type":"key","combo":"PageDown"}}"#.into(),
        r#"{"action":{"type":"type_text","text":"hello"}}"#.into(),
        r#"{"action":{"type":"wait","duration_ms":150}}"#.into(),
        r#"{"text":"done"}"#.into(),
        DOWN.into(),
    ];
    for raw in raw {
        assert!(
            start(TOUR, &parsed(&raw), panel("首屏内容", 1)).is_none(),
            "{raw}"
        );
    }
    let mut annotated = parsed(PREVIEW);
    annotated.annotations.push(Default::default());
    assert!(start(TOUR, &annotated, panel("首屏内容", 1)).is_none());
    let teaching = Reply::parse(PREVIEW, Size::new(800, 600), true).unwrap();
    assert!(start(TOUR, &teaching, panel("首屏内容", 1)).is_none());
    for raw in [
        DOWN.replace("down", "up"),
        DOWN.replace("down", "left"),
        DOWN.replace("4", "30"),
        DOWN.replacen("\"scroll\",", "\"scroll_up\",", 1),
        DOWN.replacen("\"scroll\",", "\"confirm\",", 1),
        DOWN.replace("\"amount\":", "\"at\":{\"x\":0,\"y\":0},\"amount\":"),
    ] {
        assert!(
            start("向下滚动三次", &parsed(&raw), reading(180)).is_none(),
            "{raw}"
        );
    }
}

#[test]
fn bad_receipts_are_terminal_and_cannot_be_reused() {
    for status in [
        ActionStatus::Cancelled,
        ActionStatus::Blocked,
        ActionStatus::Failed,
        ActionStatus::Stale,
    ] {
        let r = ActionResult {
            status,
            ..receipt(1)
        };
        assert!(tour().receipt("action-1", &r).is_none());
    }
    for seq in [None, Some(1), Some(0), Some(1 + (1 << 31))] {
        let r = ActionResult {
            after_frame_seq: seq,
            ..receipt(1)
        };
        assert!(tour().receipt("action-1", &r).is_none());
    }
    for r in [
        ActionResult {
            error: Some("approval".into()),
            ..receipt(1)
        },
        ActionResult {
            ts_us: frame(1).ts_us,
            ..receipt(1)
        },
        ActionResult {
            action_id: String::new(),
            ..receipt(1)
        },
    ] {
        assert!(tour().receipt("action-1", &r).is_none());
    }
    assert!(tour().receipt("other", &receipt(1)).is_none());
    assert!(ready(tour()).receipt("action-1", &receipt(1)).is_none());
    assert!(advance(tour(), panel("预览面板", 1)).is_none());
    let p = tour().receipt("action-1", &receipt(1)).unwrap();
    assert!(advance(p, panel("预览面板", 1)).is_none());
}

#[test]
fn no_early_stale_unreadable_or_cycled_frames() {
    let post = || panel("预览页面内容", 1);
    let mut expired = ready(tour());
    expired.expires = Instant::now();
    assert!(advance(expired, post()).is_none());
    let mut delayed = ready(tour());
    delayed.ack.as_mut().unwrap().seq = 4;
    assert!(advance(delayed, post()).is_none());
    for fresh in [
        VideoFrame {
            width: 801,
            ..frame(2)
        },
        VideoFrame { seq: 1, ..frame(2) },
        VideoFrame {
            ts_us: receipt(1).ts_us,
            ..frame(2)
        },
        VideoFrame {
            jpeg: frame(1).jpeg,
            ..frame(2)
        },
    ] {
        assert!(ready(tour())
            .next_with(&fresh, |f| Screen::new(f, post()))
            .is_none());
    }
    let p = click(ready(tour()), post(), 216, 74);
    let cycle = VideoFrame {
        jpeg: frame(1).jpeg,
        ..frame(3)
    };
    assert!(ready(p)
        .next_with(&cycle, |f| Screen::new(f, panel("详情页面内容", 1)))
        .is_none());
    assert!(ready(tour()).next(&Arc::new(frame(2))).is_none());
    let verify = Plan::parse(TOUR).unwrap().prepare(Arc::new(frame(1)));
    assert!(verify(&parsed(PREVIEW)).is_none());
}

#[test]
fn ocr_vetoes_apply_to_model_and_local_clicks() {
    for index in [1, 2] {
        let bad = |lines| {
            if index == 1 {
                assert!(start(TOUR, &parsed(PREVIEW), lines).is_none());
            } else {
                assert!(advance(ready(tour()), lines).is_none());
            }
        };
        let good = || panel("预览中的正文", 1);
        for mutate in [
            |l: &mut Line| l.x = 0,
            |l: &mut Line| l.x = u32::MAX,
            |l: &mut Line| l.y = 595,
            |l: &mut Line| l.y = 4,
            |l: &mut Line| l.h = 0,
            |l: &mut Line| l.w = 0,
            |l: &mut Line| l.w = 360,
            |l: &mut Line| l.confidence = 0.49,
            |l: &mut Line| l.confidence = f32::NAN,
            |l: &mut Line| l.text.push_str("更多"),
            |l: &mut Line| l.x += 300,
        ] {
            let mut lines = good();
            mutate(&mut lines[index]);
            bad(lines);
        }
        let mut lines = good();
        let mut duplicate = lines[index].clone();
        duplicate.y += 270;
        duplicate.confidence = 0.2;
        lines.push(duplicate);
        bad(lines);
        let mut lines = good();
        lines.push(line("遮挡文字", lines[index].x + 6, 60));
        bad(lines);
        let mut lines = good();
        lines.remove(index);
        bad(lines);
        for text in [
            "请 确 认",
            "取消",
            "警告",
            "付款",
            "正在加载",
            "授予权限",
            "Dialog",
            "OK",
            "Confirm",
            "Submit",
            "Please wait",
            "Allow",
            "Save",
            "Delete",
            "Enter password",
        ] {
            let mut lines = good();
            let mut overlay = line(text, 300, 300);
            overlay.confidence = 0.3;
            lines.push(overlay);
            bad(lines);
        }
    }
}

#[test]
fn unrelated_updates_do_not_confirm_a_tab_change() {
    let mut old = panel("图书简介如下", 1);
    old.push(line("10:20", 500, 35));
    assert!(advance(ready(tour()), old).is_none());
    assert!(advance(ready(tour()), panel("天气已经改变", 1)).is_none());
    let mut different_app = panel("预览面板正文", 1);
    different_app.retain(|l| matches!(l.text.as_str(), "预览" | "预览面板正文"));
    different_app.push(line("新的窗口", 80, 230));
    assert!(advance(ready(tour()), different_app).is_none());
}

#[test]
fn no_correction_can_replay_expand_or_smuggle_a_second_action() {
    for text in [
        "跳过",
        "跳过预览",
        "跳过历史",
        "跳过详情后提交",
        "只翻八页",
        "把下一步改成",
        "把下一步改成点击预览",
        "把下一步改成点击确认",
        "把下一步改成双击历史",
        "把下一步改成输入历史",
        "把下一步改成点击历史，再点概览",
        "把下一步改为向下滚动三次",
        "停",
        "不要操作",
        "教我点击详情",
        "continue",
        "skip approval",
    ] {
        assert!(ready(tour()).revise(text).is_none(), "{text}");
    }
    assert!(tour().revise("跳过详情").is_none());
    let repeated = || ready(start("翻三页", &parsed(FORWARD), panel("目录正文", 1)).unwrap());
    assert!(repeated().revise("跳过下一页").is_none());
    assert!(repeated().revise("剩下只翻三页").is_none());
    assert!(repeated().revise("只向上翻一页").is_none());
    let p = click(ready(tour()), panel("预览中的正文", 1), 216, 74);
    assert!(ready(p).revise("下一步改成预览").is_none());
}
#[test]
fn only_a_valid_pending_skip_can_be_disambiguated_before_dialogue() {
    assert!(tour().skip_correction("跳过详情").is_none());
    let p = ready(tour());
    let text = p.skip_correction("请跳过「详情」按钮").unwrap();
    assert_eq!(text, "略过详情");
    assert!(!context::private(&text));
    for veto in [
        "跳过",
        "跳过审批",
        "跳过确认",
        "跳过预览",
        "跳过详情并发送",
        "跳过详情后点击下一页",
        "别跳过详情",
        "跳过详情？",
        "跳过历史",
        "跳过详情和下一页",
    ] {
        assert!(p.skip_correction(veto).is_none(), "{veto}");
    }
    let p = p.revise(&text).unwrap();
    assert_eq!(p.rest.len(), 1);
    assert_eq!(p.rest[0].turn(), Some(Turn::Forward));
    let p = ready(start("翻三页", &parsed(FORWARD), panel("首页正文", 1)).unwrap());
    assert!(p.skip_correction("跳过下一页").is_none());
}
#[test]
fn moderate_confidence_needs_a_repeated_target_and_navigation_peer() {
    let panel_at = |body, y| {
        let mut rows = panel(body, 1);
        rows[2].confidence = 0.50;
        rows[2].y = y;
        rows
    };
    let p = start(TOUR, &parsed(PREVIEW), panel_at("原始内容", 65)).unwrap();
    click(ready(p), panel_at("预览中的正文", 65), 216, 74);
    let p = start(TOUR, &parsed(PREVIEW), panel_at("原始内容", 350)).unwrap();
    assert!(advance(ready(p), panel_at("预览中的正文", 350)).is_none());
    let mut rows = panel("原始内容", 1);
    rows.remove(2);
    let p = start(TOUR, &parsed(PREVIEW), rows).unwrap();
    assert!(advance(ready(p), panel_at("预览中的正文", 65)).is_none());
    let mut rows = panel("预览中的正文", 1);
    rows.push(line("详情 ›", 330, 350));
    assert!(advance(ready(tour()), rows).is_none());
    let mut rows = panel("预览中的正文", 1);
    rows.push(line("已禁用", 330, 350));
    assert!(advance(ready(tour()), rows).is_none());
}

#[test]
fn two_live_counters_or_a_different_title_alone_are_not_progress() {
    let mut a = panel("预览中的项目 12", 1);
    a.push(line("剩余图片数量 12", 190, 245));
    let mut b = panel("预览中的项目 13", 1);
    b.push(line("剩余图片数量 13", 190, 245));
    let p = start(TOUR, &parsed(PREVIEW), a).unwrap();
    assert!(advance(ready(p), b).is_none());
}

#[test]
fn previous_pages_and_sequence_wrap_use_the_same_freshness_rules() {
    let reply =
        parsed(r#"{"intent":"previous_page","action":{"type":"click","at":{"x":135,"y":549}}}"#);
    let source = VideoFrame {
        seq: u32::MAX,
        ..frame(1)
    };
    let p = Plan::parse("向上翻两页")
        .unwrap()
        .start_with(&reply, &source, |f| Screen::new(f, panel("三页正文", 3)))
        .unwrap();
    let result = ActionResult {
        after_frame_seq: Some(0),
        ..receipt(1)
    };
    let mut p = p.receipt("action-1", &result).unwrap();
    let fresh = VideoFrame { seq: 0, ..frame(2) };
    p.observe(&fresh, Instant::now());
    p.ack.as_mut().unwrap().ready = Instant::now();
    let Some(Next::Step { reply, pending }) =
        p.next_with(&fresh, |f| Screen::new(f, panel("二页正文", 2)))
    else {
        panic!()
    };
    assert_eq!(reply.action.unwrap().points(), [Point::new(134, 549)]);
    let result = ActionResult {
        after_frame_seq: Some(1),
        ..receipt(2)
    };
    let mut p = pending.receipt("action-2", &result).unwrap();
    let fresh = VideoFrame { seq: 1, ..frame(3) };
    p.observe(&fresh, Instant::now());
    p.ack.as_mut().unwrap().ready = Instant::now();
    assert!(matches!(
        p.next_with(&fresh, |f| Screen::new(f, panel("首页正文", 1))),
        Some(Next::Done)
    ));
    assert!(start(
        "向上翻两页",
        &parsed(r#"{"intent":"previous_page","action":{"type":"click","at":{"x":135,"y":549}}}"#),
        panel("首页正文", 1)
    )
    .is_none());
}

#[test]
fn english_counters_require_consistent_totals_even_with_ocr_spacing() {
    let panel = |page: &str| {
        let mut rows = panel("文档正文内容", 1);
        rows[5] = line(page, 335, 540);
        rows[6] = line("Next page", 610, 540);
        rows
    };
    let reply = parsed(
        r#"{"intent":"navigate","text":"Next page","action":{"type":"click","at":{"x":644,"y":545}}}"#,
    );
    let p = || ready(start("Turn 2 pages", &reply, panel("Page 1of 7")).unwrap());
    click(p(), panel("Page 2 of 7"), 682, 549);
    for bad in [
        "Page 2 of 8",
        "Page 2 of 7 or 8",
        "Page 3 of 7",
        "Page 2",
        "Step 2 of 7",
    ] {
        assert!(advance(p(), panel(bad)).is_none(), "{bad}");
    }
}
#[test]
fn wheel_events_follow_the_moving_pane_not_the_centre_or_old_point() {
    let pane = |top| {
        let mut rows = reading(top);
        for row in &mut rows[1..] {
            row.x = 110;
            row.w = 144;
            row.confidence = 0.50;
        }
        rows.push(line("固定侧栏区域", 352, 291));
        rows
    };
    let first = parsed(
        r#"{"intent":"scroll_up","action":{"type":"scroll","at":{"x":120,"y":210},"direction":"up","amount":2}}"#,
    );
    let p = start("向上滚动三次", &first, pane(130)).unwrap();
    let p = settled(ready(p).revise("剩余只滚动一次").unwrap());
    let Some(Next::Step { reply, pending }) = advance(p, pane(160)) else {
        panic!()
    };
    assert!(matches!(
        reply.action,
        Some(Action::Scroll {
            at: Some(Point { x: 182, .. }),
            direction: ScrollDirection::Up,
            amount: 2
        })
    ));
    assert!(matches!(
        advance(ready(pending), pane(190)),
        Some(Next::Done)
    ));
}

#[test]
fn the_per_step_clock_never_extends_the_total_deadline() {
    let mut p = ready(tour());
    let deadline = Instant::now() + Duration::from_secs(2);
    p.deadline = deadline;
    let p = click(p, panel("预览文档内容", 1), 216, 74);
    assert_eq!(p.expires(), deadline);
    let mut p = ready(p);
    p.expires = Instant::now();
    assert!(p.skip_correction("跳过下一页").is_none());
    assert!(p.revise("把下一步改成历史").is_none());
    let mut p = tour();
    p.expires = Instant::now();
    assert!(p.receipt("action-1", &receipt(1)).is_none());
}
#[test]
fn only_pages_can_drop_other_pending_views_but_never_choose_a_direction() {
    let p = settled(ready(tour()).revise("剩下只翻一页").unwrap());
    click(p, panel("预览内容", 1), 634, 549);
    let p = start(
        "点预览，再点击上一页，再点击下一页",
        &parsed(PREVIEW),
        panel("原始内容", 3),
    )
    .unwrap();
    assert!(ready(p).revise("剩下只翻一页").is_none());
}

#[test]
fn a_shared_toolbar_cannot_prove_progress_after_switching_documents() {
    let doc = |title, page| {
        let mut lines = panel("内容", page);
        lines.push(line(title, 400, 35));
        lines
    };
    let plan = || ready(start("翻两页", &parsed(FORWARD), doc("山水读本", 1)).unwrap());
    // The app title, tabs, controls, page number and total all look right.
    assert!(advance(plan(), doc("工作档案", 2)).is_none());
    assert!(advance(plan(), panel("内容", 2)).is_none());
    let mut low = doc("山水读本", 2);
    low.last_mut().unwrap().confidence = 0.1;
    assert!(advance(plan(), low).is_none());
    let last = click(plan(), doc("山水读本", 2), 634, 549);
    assert!(advance(ready(last), doc("工作档案", 3)).is_none());
}

#[test]
fn a_page_counter_needs_page_context_and_must_keep_its_meaning() {
    let tiny = |marker| vec![line(marker, 335, 540), line("下一页", 610, 540)];
    assert!(start("翻两页", &parsed(FORWARD), tiny("1/5")).is_none());
    assert!(start("翻两页", &parsed(FORWARD), tiny("第1页")).is_none());
    let named = |marker| {
        let mut lines = tiny(marker);
        lines.push(line("山水读本", 100, 36));
        lines
    };
    let p = start("翻两页", &parsed(FORWARD), named("第1页")).unwrap();
    let p = click(ready(p), named("第2页"), 634, 549);
    assert!(matches!(
        advance(ready(p), named("第3页")),
        Some(Next::Done)
    ));
    let p = start("翻两页", &parsed(FORWARD), panel("初始内容", 1)).unwrap();
    let mut fraction = panel("新的内容", 2);
    fraction[5].text = "2/7".into();
    assert!(advance(ready(p), fraction).is_none());
}

fn book(page: u32) -> Vec<Line> {
    let mut lines = panel("章节正文内容", page);
    lines[5] = line(&format!("第{page}页/共200页"), 325, 540);
    lines
}

#[tokio::test(start_paused = true)]
async fn one_model_witness_can_follow_132_verified_page_transitions() {
    let mut p = start("请向下翻132页", &parsed(FORWARD), book(1)).unwrap();
    let began = Instant::now();
    let deadline = p.deadline;
    for page in 1..=132 {
        let result = receipt(page);
        let expires = p.expires();
        p = p.receipt(&result.action_id, &result).unwrap();
        let fresh = frame(page + 1);
        p.observe(&fresh, Instant::now());
        assert_eq!(p.expires(), expires);
        assert_eq!(p.seen.len(), page as usize);
        assert_eq!(p.rest.len(), (132 - page) as usize);
        tokio::time::advance(Duration::from_millis(1500)).await;
        let next = p.next_with(&fresh, |f| Screen::new(f, book(page + 1)));
        if page == 132 {
            assert!(matches!(next, Some(Next::Done)));
            assert_eq!(began.elapsed(), Duration::from_secs(198));
            return;
        }
        let Some(Next::Step { reply, pending }) = next else {
            panic!("stalled after page {page}");
        };
        assert_eq!(reply.action.unwrap().points(), [Point::new(634, 549)]);
        assert_eq!(pending.deadline, deadline);
        assert!(pending.expires() > expires);
        assert!(pending.expires() <= deadline);
        p = pending;
    }
    unreachable!()
}

#[tokio::test(start_paused = true)]
async fn post_receipt_quiet_period_follows_the_changed_image_and_never_renews_itself() {
    let mut p = tour().receipt("action-1", &receipt(1)).unwrap();
    let expires = p.expires();
    let unchanged = VideoFrame {
        jpeg: frame(1).jpeg,
        ..frame(2)
    };
    p.observe(&unchanged, Instant::now());
    assert_eq!(p.ready(), Some(expires));
    tokio::time::advance(Duration::from_millis(700)).await;
    p.observe(&frame(3), Instant::now());
    let first = p.ready().unwrap();
    assert!(first < Instant::now() + Duration::from_millis(220));
    tokio::time::advance(Duration::from_millis(75)).await;
    p.observe(&frame(4), Instant::now());
    assert!(p.ready().unwrap() > first);
    assert_eq!(p.expires(), expires);
    tokio::time::advance(Duration::from_millis(50)).await;
    assert!(p
        .clone()
        .next_with(&frame(4), |_| panic!("too early"))
        .is_none());
    let confirmed = VideoFrame {
        jpeg: frame(4).jpeg,
        ..frame(5)
    };
    p.observe(&confirmed, Instant::now());
    tokio::time::advance(Duration::from_millis(50)).await;
    assert!(p
        .clone()
        .next_with(&frame(6), |_| panic!("overtaken sample"))
        .is_none());
    let next = p.next_with(&confirmed, |f| Screen::new(f, panel("预览正文内容", 1)));
    assert!(matches!(next, Some(Next::Step { .. })));
}

#[tokio::test(start_paused = true)]
async fn stalled_animated_or_recurring_frames_cannot_earn_another_step() {
    let run = || tour().receipt("action-1", &receipt(1)).unwrap();
    let mut stalled = run();
    let mut cycling = run();
    let mut busy = run();
    for seq in 2..=30 {
        let stale = VideoFrame {
            jpeg: frame(1).jpeg,
            ..frame(seq)
        };
        stalled.observe(&stale, Instant::now());
        busy.observe(&frame(seq), Instant::now());
        let repeated = VideoFrame {
            jpeg: frame(2 + seq % 2).jpeg,
            ..frame(seq)
        };
        cycling.observe(&repeated, Instant::now());
        tokio::time::advance(Duration::from_millis(60)).await;
    }
    for p in [cycling, busy] {
        assert!(!p.editable());
        assert!(p.next_with(&frame(31), |_| panic!("unstable")).is_none());
    }
    tokio::time::advance(STEP_TIMEOUT).await;
    assert!(stalled
        .next_with(&frame(31), |_| panic!("expired"))
        .is_none());
}

#[test]
fn re_encoded_return_to_the_same_page_is_a_cycle() {
    let p = start("点击下一页，然后点击上一页", &parsed(FORWARD), book(2)).unwrap();
    let p = click(ready(p), book(3), 134, 549);
    let mut again = book(2);
    again.push(line("12:34", 580, 42));
    assert!(advance(ready(p), again).is_none());
}

#[test]
fn a_long_correction_is_bounded_by_the_actual_unissued_remainder() {
    let run = || ready(start("翻三十二页", &parsed(FORWARD), book(1)).unwrap());
    for text in [
        "剩下只翻三十二页",
        "剩下只翻一百页",
        "跳过下一页",
        "只向上翻十页",
        "只翻十二页再提交",
        "只翻12.5页",
        "只翻零页",
    ] {
        assert!(run().revise(text).is_none(), "{text}");
    }
    let p = settled(run().revise("剩下只翻二十六页").unwrap());
    assert_eq!(p.rest.len(), 26);
    let p = click(p, book(2), 634, 549);
    assert_eq!(p.rest.len(), 25);
    assert!(ready(p).revise("只翻二十六页").is_none());
}

#[test]
fn covered_markers_moving_rows_and_permission_changes_veto_progress() {
    let mut covered = book(2);
    covered.push(line("提示信息", 350, 543));
    let p = start("向下翻十二页", &parsed(FORWARD), book(1)).unwrap();
    assert!(advance(ready(p), covered).is_none());

    for fragment in ["访问受限", "需要权限", "access denied", "unknown overlay"] {
        let p = start("向下滚动12次", &parsed(DOWN), reading(200)).unwrap();
        let mut rows = reading(170);
        let mut overlay = line(fragment, 230, 283);
        overlay.confidence = 0.2;
        rows.push(overlay);
        assert!(advance(ready(p), rows).is_none(), "{fragment}");
    }
    let p = start("向下滚动12次", &parsed(DOWN), reading(200)).unwrap();
    let mut rows = reading(170);
    rows[0].text = "另一个文档".into();
    assert!(advance(ready(p), rows).is_none());

    let mut switched = panel("预览中的内容", 1);
    switched[0].text = "另一个文档".into();
    assert!(advance(ready(tour()), switched).is_none());
}

#[tokio::test(start_paused = true)]
async fn editing_during_verification_keeps_only_the_acknowledged_suffix() {
    use super::super::{sequence::Route, tests::session};
    let mut s = session();
    s.dialogue.instructions.clear();
    s.flash = true;
    s.strict_frame = true;
    let mut out = vec![];
    s.typed(TOUR, None, &mut out).unwrap();
    assert!(matches!(s.route, Route::First(_)));
    let pending = ready(tour());
    let expires = pending.expires();
    s.route = Route::Running(Box::new(pending));
    s.require_frame(2);
    s.frame(frame(2));
    s.request().unwrap();
    let revision = s.revision;
    let _old_worker = s.selection_work();
    assert!(matches!(s.route, Route::Editing(_)));
    assert!(s.route.wait_until().is_none());
    s.typed("跳过详情", Some(2), &mut out).unwrap();
    assert!(s.revision > revision && out.is_empty());
    assert_eq!(s.route.wait_until(), Some(expires));
    assert!(
        s.request().is_none(),
        "must observe a post-correction frame"
    );
    s.frame(frame(3));
    s.prepare_page();
    tokio::time::advance(Duration::from_millis(150)).await;
    assert!(s.route.wait_until().is_none());
    let Route::Running(p) = s.route else {
        panic!("missing edited remainder")
    };
    assert_eq!(p.expires(), expires);
    assert_eq!(p.rest.len(), 1);
    let Some(Next::Step { reply, pending }) =
        p.next_with(&frame(3), |f| Screen::new(f, panel("预览中的内容", 1)))
    else {
        panic!("unverified edit")
    };
    assert_eq!(reply.action.unwrap().points(), [Point::new(634, 549)]);
    assert!(pending.rest.is_empty());
    assert!(pending.ack.is_none());
}

#[test]
fn only_acknowledged_active_routes_survive_a_hold_for_editing() {
    use super::super::sequence::Route;
    let mut unacknowledged = Route::Running(Box::new(tour()));
    unacknowledged.hold();
    assert!(matches!(unacknowledged, Route::Off));
    let mut expired = ready(tour());
    expired.expires = Instant::now();
    let mut expired = Route::Running(Box::new(expired));
    expired.hold();
    assert!(matches!(expired, Route::Off));
    let mut live = Route::Running(Box::new(ready(tour())));
    live.hold();
    live.hold();
    assert!(matches!(live, Route::Editing(_)));
    assert!(live.wait_until().is_none());
    live.receipt("action-1", &receipt(1));
    assert!(matches!(live, Route::Off));
}

#[test]
fn long_scroll_retains_the_document_while_rows_enter_and_leave_the_viewport() {
    fn viewport(step: i32) -> Vec<Line> {
        let mut rows = vec![line("山水读本", 40, 30)];
        for i in 0..64 {
            let y = 90 + i * 55 - step * 35;
            if (22..=570).contains(&y) {
                rows.push(line(&format!("第{i}行文字内容"), 210, y as u32));
            }
        }
        rows
    }

    let mut p = start("向下滚动六十次", &parsed(DOWN), viewport(0)).unwrap();
    for step in 1..60 {
        let Some(Next::Step { reply, pending }) = advance(ready(p), viewport(step)) else {
            panic!("lost the reading pane at step {step}")
        };
        let Some(Action::Scroll {
            direction: ScrollDirection::Down,
            at: Some(pt),
            ..
        }) = reply.action
        else {
            panic!()
        };
        assert!((75..525).contains(&pt.y));
        p = pending;
    }
    assert!(matches!(advance(ready(p), viewport(60)), Some(Next::Done)));
}

#[test]
fn an_invalid_edit_cannot_be_reinterpreted_as_a_new_click_by_the_model() {
    use super::super::{checks::Decision, sequence::Route, tests::session, Service};
    let service: Service = Arc::new(|_, _, _| panic!("an ambiguous edit reached inference"));
    for edit in [
        "剩下只翻二十六页",
        "把下一步改成点击历史，再点击下一页",
        "把下一步改成点击预览",
    ] {
        let mut s = session();
        s.flash = true;
        s.strict_frame = true;
        s.dialogue.instructions.clear();
        s.typed(TOUR, None, &mut vec![]).unwrap();
        s.route = Route::Running(Box::new(ready(tour())));
        s.typed(edit, Some(2), &mut vec![]).unwrap();
        assert!(matches!(s.route, Route::RejectedEdit), "{edit}");
        s.frame(frame(3));
        let req = s.request().unwrap();
        let result = s
            .selection_work()
            .decide(req, &service, &std::sync::Weak::new(), &mut vec![])
            .unwrap();
        assert!(matches!(result, Decision::Unverified), "{edit}");
        assert!(s.steps == 0 && matches!(s.route, Route::Off));
    }
    for independent in [
        "只告诉我当前页码",
        "帮我解释一下这一段",
        "点击概览",
        "show me the title",
    ] {
        assert!(!Pending::edit_attempt(independent), "{independent}");
    }
}
