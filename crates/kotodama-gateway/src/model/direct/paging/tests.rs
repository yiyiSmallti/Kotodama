use super::*;
use kotodama_media::{encode_jpeg, RawFrame};

#[test]
fn scopes_the_selection_to_the_whole_list() {
    for s in [
        "请帮我逐页勾选所有横版照片，竖版的都不要选，选完保存为本地草稿。",
        "逐页勾选所有横板照片竖版的都不要选",
        "请帮我整理这 26页相册竹页勾选所有横板照片竖版的都不要选全部选完把相册保存为本地草稿 ，然后读出照片章数和回值号码。",
        "请勾选每一页里的所有文件", "请在每一页勾选横版照片",
        "勾选全部页面的复选框", "翻页勾选所有匹配项目","请帮我把所有页的红色项目全部勾选",
        "请勾选所有蓝色订单，翻页继续", "請逐頁勾選全部藍色物品",
        "Please check all boxes on every page.", "Select all matching rows across all pages",
        "Tick all red items page by page", "Go through each page and check the boxes",
        "Select the large files on each page, then report the total.",
    ] {assert!(allows(s),"{s}");}
}

#[test]
fn scope_does_not_come_from_a_quantifier_a_report_or_an_example() {
    for s in [
        "",
        "所有",
        "勾选所有照片",
        "请勾选本页全部照片",
        "请只逐页勾选当前页",
        "第2页勾选所有照片",
        "请帮我整理第 26 页相册，勾选所有照片",
        "竹页勾选所有照片",
        "逐页浏览所有照片",
        "点击下一页",
        "翻页",
        "下一步",
        "告诉我如何逐页勾选所有照片",
        "请逐页勾选所有照片吗？",
        "如何勾选所有页面的文件",
        "先别逐页勾选全部照片",
        "请逐页勾选全部照片，但不要翻页",
        "请逐页勾选全部照片，等我确认再继续",
        "请逐页勾选所有照片，翻页由我来",
        "逐页勾选所有照片，翻页前停一下",
        "逐页勾选所有照片，跳过第3页",
        "请逐页勾选所有照片，然后提交",
        "勾选所有图片，然后告诉我每一页的数量",
        "勾选所有翻页按钮",
        "我已经逐页勾选所有照片",
        "请翻译「逐页勾选所有照片」",
        "Next",
        "Next page",
        "Tick all boxes",
        "Select all pages",
        "Select all boxes on this page",
        "Tick all boxes on all pages if needed",
        "Do not tick every box on every page",
        "Check all boxes on all pages for errors",
        "How do I select all items on each page?",
        "Check all the pages",
        "Select only the first two pages",
        "Tick all boxes on each page and submit",
        "Select all boxes and count all pages",
        "Tick every box on every page, then wait for me",
        "select everything on every webpage",
        "tick all on all pages; do not change pages",
    ] {
        assert!(!allows(s), "{s}");
    }
}

fn line(text: &str, x: u32, y: u32, w: u32, h: u32) -> Line {
    Line {
        text: text.to_owned(),
        x,
        y,
        w,
        h,
        confidence: 0.9,
    }
}

fn labels(_: &VideoFrame) -> Option<Vec<Line>> {
    Some(vec![
        line("Page 2 of 10", 24, 15, 125, 20),
        line("Next page", 300, 262, 80, 20),
    ])
}

fn rect(raw: &mut RawFrame, x: u32, y: u32, w: u32, h: u32, color: [u8; 3]) {
    for v in y..y + h {
        for u in x..x + w {
            let offset = ((raw.width * v + u) * 4) as usize;
            raw.rgba[offset..offset + 3].copy_from_slice(&color);
        }
    }
}

fn control(raw: &mut RawFrame, x: u32, y: u32, color: [u8; 3]) {
    rect(raw, x, y, 200, 52, color);
    // Distinctive high-contrast glyph strokes within the fake OCR observation.
    for i in 0..8 {
        rect(raw, x + 61 + i * 10, y + 18, 3, 16, [252; 3]);
        rect(raw, x + 61 + i * 10, y + 18 + i % 3 * 6, 7, 3, [252; 3]);
    }
}

const BLUE: [u8; 3] = [11, 75, 163];

fn scene(n: usize) -> RawFrame {
    let mut raw = RawFrame::solid(480, 320, [250; 3]);
    for (i, y) in [82, 142, 202].into_iter().enumerate() {
        rect(&mut raw, 34, y - 14, 28, 28, [45; 3]);
        if i < n {
            for j in 0..=12 {
                let v = if j <= 4 {
                    y + 1 + j
                } else {
                    y + 5 - (j - 4) * 4 / 3
                };
                rect(&mut raw, 41 + j, v - 1, 3, 4, [255; 3]);
            }
        } else {
            rect(&mut raw, 36, y - 12, 24, 24, [255; 3]);
        }
        rect(&mut raw, 83, y - 6, 15, 12, [40; 3]);
    }
    control(&mut raw, 240, 246, BLUE);
    raw
}

fn frame(seq: u32, raw: RawFrame) -> VideoFrame {
    VideoFrame {
        seq,
        ts_us: 0,
        width: raw.width as u16,
        height: raw.height as u16,
        jpeg: encode_jpeg(&raw.to_rgb_scaled(raw.size()), 90),
    }
}

fn accepts(g: &Guard, source: &VideoFrame, current: &VideoFrame) -> bool {
    g.verified(source, current, labels).is_some()
}

#[test]
fn starts_with_real_empty_boxes_and_survives_individually_verified_picks() {
    let source = frame(u32::MAX, scene(0));
    let mut checks = CheckboxList::detect(&source.jpeg, 480, 320).unwrap();
    let g = inspect_with(&source, labels).unwrap();
    assert_eq!(g.point(), Point::new(340, 272));
    for i in 0..3 {
        let current = frame(i, scene(i as usize + 1));
        checks = checks.after_check(i as usize, &current.jpeg).unwrap();
        assert!(accepts(&g.clone(), &source, &current));
    }
}

#[test]
fn compound_list_goal_needs_three_independent_assertions() {
    for verb in ["", "竹页"] {
        let instruction =
            format!("请帮我整理这 12 页记录{verb}勾选所有已审核项目，全部选完后报告总数");
        assert!(allows(&instruction));
        for (a, b) in [
            ("整理", "看看"),
            ("12", "1"),
            ("这 12", "第 12"),
            ("这 12 页", ""),
            ("所有", "部分"),
            ("全部选完", "选完"),
            ("报告总数", "别翻页"),
        ] {
            let partial = instruction.replace(a, b);
            assert!(!allows(&partial), "{partial}");
        }
    }
}

#[test]
fn rejects_stale_or_substituted_source_and_requires_a_changed_frame() {
    let source = frame(3, scene(0));
    let g = inspect_with(&source, labels).unwrap();
    let good = frame(4, scene(1));
    assert!(accepts(&g, &source, &good));
    let mut wrong = source.clone();
    wrong.ts_us += 1;
    assert!(!accepts(&g, &wrong, &good));
    let mut wrong = source.clone();
    wrong.jpeg.push(0);
    assert!(!accepts(&g, &wrong, &good));
    for seq in [2, 3, 3 + (1 << 31)] {
        assert!(!accepts(&g, &source, &frame(seq, scene(1))));
    }
    assert!(!accepts(&g, &source, &frame(4, scene(0))));
    let mut invalid = good.clone();
    invalid.height += 1;
    assert!(!accepts(&g, &source, &invalid));
    invalid = good.clone();
    invalid.jpeg.truncate(8);
    assert!(!accepts(&g, &source, &invalid));
    assert!(inspect_with(&invalid, labels).is_none());
    assert!(g.verified(&source, &good, |_| None).is_none());
}

#[test]
fn both_observations_require_unique_nonfinal_pagination_and_an_enabled_target() {
    let source = frame(3, scene(0));
    let good = frame(4, scene(1));
    let g = inspect_with(&source, labels).unwrap();
    let mut lines = labels(&source).unwrap();
    let mut bad = vec![vec![], vec![lines[0].clone()], vec![lines[1].clone()]];
    for text in [
        "2/4",
        "Page 0 of 4",
        "Page 10 of 10",
        "第12页，共10页",
        "本页已选2/5",
        "Page 1 of 2 items",
    ] {
        let mut copy = lines.clone();
        copy[0].text = text.into();
        bad.push(copy);
    }
    for text in [
        "Next",
        "下一步",
        "提交",
        "检查相册",
        "下一页并提交",
        "下一頁（不可用）",
        "Next page (disabled)",
        "›",
    ] {
        let mut copy = lines.clone();
        copy[1].text = text.into();
        bad.push(copy);
    }
    for extra in [
        "下一页",
        "Next page",
        "下一页并提交",
        "第3页，共12页",
        "Page 2 of 10",
        "Confirm",
        "取消",
    ] {
        let mut copy = lines.clone();
        copy.push(line(extra, 170, 10, 72, 25));
        bad.push(copy);
    }
    for i in [0, 1] {
        for confidence in [f32::NAN, 0.1, 1.1] {
            let mut copy = lines.clone();
            copy[i].confidence = confidence;
            bad.push(copy);
        }
    }
    let mut copy = lines.clone();
    copy.push(line("and finish", 385, 260, 50, 17));
    bad.push(copy);
    for invalid in bad {
        let ocr = |_: &VideoFrame| Some(invalid.clone());
        assert!(inspect_with(&source, ocr).is_none(), "{invalid:?}");
        assert!(g.verified(&source, &good, ocr).is_none(), "{invalid:?}");
    }
    for text in ["Page 3 of 10", "Page 2 of 11"] {
        lines[0].text = text.into();
        assert!(g
            .verified(&source, &good, |_| Some(lines.clone()))
            .is_none());
    }
    lines[0].text = "Page 2 of 10".into();
    lines[0].x += 11;
    assert!(g.verified(&source, &good, |_| Some(lines)).is_none());
}

#[test]
fn duplicate_text_missed_by_ocr_still_vetoes_the_button() {
    let source = frame(1, scene(0));
    let g = inspect_with(&source, labels).unwrap();
    let duplicate = |n| {
        let mut raw = scene(n);
        control(&mut raw, 16, 246, BLUE);
        frame(n as u32 + 1, raw)
    };
    assert!(inspect_with(&duplicate(0), labels).is_none());
    assert!(!accepts(&g, &source, &duplicate(1)));
}

#[test]
fn rejects_links_greyed_fills_and_low_contrast_even_with_perfect_ocr() {
    for fill in [[250; 3], [90; 3], [180, 188, 210], [130, 217, 255]] {
        let mut raw = scene(0);
        control(&mut raw, 240, 246, fill);
        assert!(inspect_with(&frame(1, raw), labels).is_none(), "{fill:?}");
    }
    let mut raw = scene(0);
    rect(&mut raw, 240, 246, 200, 52, BLUE);
    assert!(inspect_with(&frame(1, raw), labels).is_none());
}

#[test]
fn unchanged_ocr_does_not_excuse_a_changed_button_badge_or_scene() {
    let source = frame(1, scene(0));
    let g = inspect_with(&source, labels).unwrap();
    for (x, y, w, h) in [
        (270, 268, 9, 9),    // obstruction away from the point, inside the fill
        (302, 265, 2, 8),    // changed ink at the original point's side
        (76, 21, 5, 9),      // page digit
        (148, 74, 144, 18),  // new panel over the checked row
        (178, 121, 142, 78), // modal over other rows
        (26, 277, 21, 15),   // unrelated icon or popup next to navigation
    ] {
        let mut new = scene(1);
        rect(&mut new, x, y, w, h, [26, 33, 41]);
        assert!(!accepts(&g, &source, &frame(2, new)), "{x},{y}");
    }
    let mut changed = scene(1);
    control(&mut changed, 240, 246, [19, 120, 18]);
    assert!(!accepts(&g, &source, &frame(2, changed)));
    let mut shifted = scene(1);
    rect(&mut shifted, 240, 246, 200, 52, [250; 3]);
    control(&mut shifted, 242, 246, BLUE);
    let mut lines = labels(&source).unwrap();
    lines[1].x += 2;
    assert!(g
        .verified(&source, &frame(2, shifted), |_| Some(lines))
        .is_none());
}

#[test]
fn tolerates_ocr_jitter_and_a_known_selection_counter_but_not_a_new_dialog() {
    fn chinese(frame: &VideoFrame) -> Option<Vec<Line>> {
        let mut lines = labels(frame)?;
        lines[0].text = "第 2 页，共 10 页 • 结果".into();
        lines[0].confidence = 0.3;
        lines[1].text = "下一页".into();
        if frame.seq == 1 {
            lines.push(line("本页已选 0/3", 284, 15, 105, 20));
        } else {
            lines[0].x += 2;
            lines[1].w -= 2;
            lines.push(line("本页已选 1/3", 284, 15, 105, 20));
        }
        Some(lines)
    }
    let source = frame(1, scene(0));
    let g = inspect_with(&source, chinese).unwrap();
    let mut new = scene(1);
    rect(&mut new, 339, 18, 8, 14, [38; 3]);
    let current = frame(2, new);
    assert!(g.verified(&source, &current, chinese).is_some());
    assert!(g
        .verified(&source, &current, |f| {
            let mut lines = chinese(f)?;
            lines[2].text = "执行操作".into();
            Some(lines)
        })
        .is_none());
}

#[test]
fn count_parts_only_combine_with_one_another_in_the_same_pager() {
    let mut split = vec![
        line("第 2 页，", 20, 15, 60, 20),
        line("共10页", 90, 16, 52, 20),
        line("下一页", 300, 262, 80, 20),
    ];
    let original = labels::navigation(&split).unwrap();
    assert_eq!(
        original.count,
        Rect {
            x: 20,
            y: 15,
            w: 122,
            h: 21
        }
    );
    split[0].text = "Page 2".into();
    assert!(labels::navigation(&split).is_none());
    split[1].text = "of 10".into();
    assert!(labels::navigation(&split).is_some());
    for (x, y) in [(14, 16), (194, 16), (94, 64)] {
        let mut wrong = split.clone();
        wrong[1].x = x;
        wrong[1].y = y;
        assert!(labels::navigation(&wrong).is_none());
    }
    split.push(line("of 20", 106, 15, 40, 20));
    assert!(labels::navigation(&split).is_none());
}

#[test]
fn numeric_badges_may_increment_but_never_change_their_denominator() {
    let before = labels::statuses(&[line("本页已选 1/5", 112, 12, 80, 22)]).unwrap();
    let changes = |s| labels::status_changes(&before, &[line(s, 112, 12, 80, 22)]);
    assert_eq!(changes("本页已选2/5").unwrap().len(), 1);
    assert!(changes("本页已选2/8").is_none());
    assert!(changes("本页已选0/5").is_none());
}

#[test]
fn rejects_translucent_overlays_and_unchanged_boxes_with_only_counter_updates() {
    let source = frame(1, scene(0));
    let g = inspect_with(&source, labels).unwrap();
    let mut dimmed = scene(1);
    rect(&mut dimmed, 128, 112, 300, 110, [234; 3]);
    assert!(!accepts(&g, &source, &frame(2, dimmed)));
    let mut no_tick = scene(0);
    rect(&mut no_tick, 164, 15, 12, 18, [56; 3]);
    assert!(!accepts(&g, &source, &frame(2, no_tick)));
}

#[test]
fn a_subtitle_separator_and_vertical_padding_can_change_but_the_page_cannot() {
    let source = frame(1, scene(0));
    let current = frame(2, scene(2));
    let header = |s: &str, y, h| {
        let mut observations = labels(&source).unwrap();
        observations[0] = line(s, 24, y, 175, h);
        observations[0].confidence = 0.3;
        observations
    };
    let g = inspect_with(&source, |_| Some(header("第 7 页，共 14 页，归档", 12, 30))).unwrap();
    assert!(g
        .verified(&source, &current, |_| Some(header(
            "第7页，共14页・归档",
            7,
            40
        )))
        .is_some());
    for title in [
        "第8页，共14页，归档",
        "第7页，共13页，归档",
        "第7页，共14页，第9页",
        "第7页，共14页，提交",
        "第7页，归档",
        "第7页，共1 4页，归档",
    ] {
        assert!(
            g.verified(&source, &current, |_| Some(header(title, 7, 40)))
                .is_none(),
            "{title}"
        );
    }
    let mut moved = scene(2);
    rect(&mut moved, 115, 8, 14, 3, [24; 3]);
    assert!(g
        .verified(&source, &frame(2, moved), |_| Some(header(
            "第7页，共14页・归档",
            7,
            40
        )))
        .is_none());
}
