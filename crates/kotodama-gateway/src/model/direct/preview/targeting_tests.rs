use super::{candidate, target, AnnotationKind, Line, Point, ID};

fn label(text: &str, x: u32, y: u32) -> Line {
    Line {
        text: text.into(),
        x,
        y,
        w: 44,
        h: 16,
        confidence: 0.92,
    }
}

fn expect(text: &str, lines: &[Line], x: i32, y: i32) {
    let mark = target(text, lines).unwrap_or_else(|| panic!("missing preview for {text}"));
    assert_eq!(
        mark.points,
        [Point::new(x, y), Point::new(x + 43, y + 15)],
        "{text}"
    );
    assert_eq!(mark.kind, AnnotationKind::Highlight);
    assert_eq!(mark.id, ID);
    assert!(mark.text.is_empty());
}

#[test]
fn direction_and_rank_are_geometric_in_both_languages() {
    let lines = [
        label("保存", 310, 30),
        label("保存", 30, 31),
        label("保存", 170, 29),
    ];
    for (text, x, y) in [
        ("请圈出最右边的保存按钮", 310, 30),
        ("帮我点左边的保存", 30, 31),
        ("用圆圈标出左侧的保存", 30, 31),
        ("圈出第二个保存", 170, 29),
        ("请高亮第 3 个保存", 310, 30),
        ("圈出从右数第一个保存", 310, 30),
        ("圈出倒数第二个保存", 170, 29),
        ("圈出最后一个保存", 310, 30),
        ("圈出第一个保存，不要点击。", 30, 31),
    ] {
        expect(text, &lines, x, y);
    }
    let lines = [
        label("Save", 33, 210),
        label("SAVE", 32, 15),
        label("save", 33, 100),
    ];
    for (text, x, y) in [
        ("Circle the top Save", 32, 15),
        ("Highlight the lower Save button", 33, 210),
        ("Where is the second Save?", 33, 100),
        ("Click the 3rd Save", 33, 210),
        ("Show me the first Save from the bottom", 33, 210),
        ("Circle the last Save, don't click.", 33, 210),
        ("Highlight the first Save and do not click", 32, 15),
        ("Find the bottommost SAVE", 33, 210),
    ] {
        expect(text, &lines, x, y);
    }
}

#[test]
fn a_corner_requires_a_unique_intersection_and_ordinals_refuse_grids() {
    let lines = [
        label("Open", 20, 20),
        label("Open", 200, 20),
        label("Open", 20, 150),
        label("Open", 200, 150),
    ];
    expect("Circle the upper-right Open button", &lines, 200, 20);
    expect("圈出左下角的 Open 按钮", &lines, 20, 150);
    for text in [
        "click Open",
        "Click the right Open",
        "Where is the second Open?",
        "圈出上面的 Open 按钮",
        "圈出第四个 Open",
    ] {
        assert!(target(text, &lines).is_none(), "{text}");
    }
    let diagonal = [label("Open", 20, 150), label("Open", 200, 20)];
    assert!(target("Circle the first Open", &diagonal).is_none());
    expect("Circle the first Open from the left", &diagonal, 20, 150);
    expect("圈出从上数第一个 Open", &diagonal, 200, 20);
}

#[test]
fn only_an_explicit_unique_neighbor_can_resolve_two_named_labels() {
    let lines = [
        label("草稿", 25, 100),
        label("删除", 100, 15),
        label("删除", 100, 100),
        label("删除", 100, 190),
    ];
    for text in [
        "圈出草稿旁边的删除按钮",
        "找到“草稿”右边的“删除”",
        "高亮草稿那一行的删除",
    ] {
        expect(text, &lines, 100, 100);
    }
    let lines = [
        label("Draft", 25, 100),
        label("Open", 100, 15),
        label("Open", 100, 100),
        label("Open", 100, 190),
    ];
    for text in [
        "Circle Open next to Draft",
        "Highlight the Open button beside Draft",
        "Click Open to the right of Draft",
        "Find Open in the same row as Draft",
    ] {
        expect(text, &lines, 100, 100);
    }
    for text in [
        "Click Open and Draft",
        "Click Open near Missing",
        "Click Draft below Open",
        "Click Open to the left of Draft",
        "Click the first Open near Draft",
        "Click Open near Draft and Close",
    ] {
        assert!(target(text, &lines).is_none(), "{text}");
    }
    let tied = [
        label("Draft", 100, 20),
        label("Open", 20, 20),
        label("Open", 180, 20),
    ];
    assert!(target("Click Open near Draft", &tied).is_none());
    let mut duplicate = lines.to_vec();
    duplicate.push(label("Draft", 25, 15));
    assert!(target("Circle Open next to Draft", &duplicate).is_none());
}

#[test]
fn refuse_negative_ambiguous_or_spurious_targets_even_when_called_directly() {
    let lines = [
        label("保存", 10, 5),
        label("保存", 140, 6),
        label("Save", 10, 70),
        label("Save", 140, 70),
    ];
    for text in [
        "不要圈出左边的保存",
        "别标右边的保存按钮",
        "圈出左边的保存，不是右边",
        "不用点击第二个保存",
        "请勿高亮第一个保存",
        "圈出两个保存",
        "圈出第三个保存",
        "圈出左边或右边的保存",
        "圈出左右两边的保存",
        "点击左边的保存和关闭",
        "取消圈出右边的保存",
        "取消点击右边的保存",
        "圈出倒数的保存",
        "圈出第一个保存，密码",
        "圈出第二个保存，不要标注",
        "Click neither Save",
        "Don’t circle the first Save",
        "Highlight the left Save, not the right",
        "Do not select the right Save",
        "Cancel clicking the first Save",
        "Never click the second Save",
        "Show all except the left Save",
        "Click the 0th Save",
        "Click the first or second Save",
        "Click the left Save and Close",
        "Click Saved on the right",
        "Circle the left Save without asking",
        "Please stop highlighting the left Save",
    ] {
        assert!(target(text, &lines).is_none(), "{text}");
    }
    assert!(!candidate("圈出第二个保存，不要点"));
    assert!(!candidate("Don't click Save"));
    assert!(target("Click Save next to Missing", &[label("Save", 30, 20)]).is_none());
    assert!(target("圈出预览旁边的保存按钮", &[label("预览", 30, 20)]).is_none());
    assert!(target("圈出草稿右边的保存", &lines).is_none());
    assert!(target("圈出草稿右边的保存", &[label("草稿", 20, 20)]).is_none());
    assert!(target("Click Save right now", &lines).is_none());
    assert!(target("打开左边的文件", &[label("打开", 10, 5)]).is_none());
    assert!(target(
        "Click the left Save",
        &[label("Save", 10, 5), label("Save", 12, 105)]
    )
    .is_none());
}

#[test]
fn reject_bad_geometry_low_confidence_and_unbounded_lists() {
    let mut item = label("Save", u32::MAX, 20);
    assert!(target("click Save", std::slice::from_ref(&item)).is_none());
    item.x = 1;
    item.confidence = f32::NAN;
    assert!(target("click Save", std::slice::from_ref(&item)).is_none());
    item.confidence = 0.49;
    assert!(target("click Save", std::slice::from_ref(&item)).is_none());
    assert!(target("click the leftmost Save", &[item, label("Save", 130, 20)]).is_none());
    let many: Vec<_> = (0..100).map(|i| label("Save", i * 60, 20)).collect();
    assert!(target("Click the leftmost Save", &many).is_none());
}

// Reduced Mac Vision observations from the two synthetic workspace JPEGs.
// The row stays put; the section names trade places. Confidence 0.50 is
// what Vision actually returned for every copy of the button label.
#[test]
fn vision_row_follows_the_named_section_when_its_label_moves() {
    for (body_x, body_h, appendix_x, expected_x) in [(414, 26, 926, 544), (926, 24, 414, 1056)] {
        let observed = |name, x, h, confidence| Line {
            w: 46,
            h,
            confidence,
            ..label(name, x, 204)
        };
        let lines = [
            observed("封面", 158, 24, 0.5),
            observed("预览", 266, 26, 0.5),
            observed("预览", 522, 26, 0.5),
            observed("正文", body_x, body_h, 1.0),
            observed("插图", 670, 26, 1.0),
            observed("预览", 778, 26, 0.5),
            observed("附录", appendix_x, 24, 0.3),
            observed("预览", 1034, 26, 0.5),
        ];
        for text in [
            "用圆圈圈出正文右侧的预览按钮，只画一个圆圈，说出位置，不要点击。",
            "用圆圈圈出正文的预览按钮",
            "圈出“正文”的“预览”按钮",
        ] {
            let points = target(text, &lines)
                .unwrap_or_else(|| panic!("{text}"))
                .points;
            assert_eq!((points[0].x + points[1].x) / 2, expected_x, "{text}");
            assert_eq!((points[0].y + points[1].y) / 2, 216, "{text}");
        }
        for text in [
            "用圆圈圈出正文下方的预览按钮，只画一个圆圈，说出位置，不要点击。",
            "用圆圈圈出正文上方的预览按钮",
            "圈出预览按钮",
            "圈出附录的预览按钮",
            "不要圈出正文的预览按钮",
        ] {
            assert!(target(text, &lines).is_none(), "{text}");
        }
    }
}

#[test]
fn implicit_association_needs_two_labels_and_one_clear_close_neighbor() {
    let prompt = "圈出项目的下载按钮";
    let item = label("项目", 100, 100);
    let download = label("下载", 170, 100);
    expect(prompt, &[item.clone(), download.clone()], 170, 100);
    expect(prompt, &[item.clone(), label("下载", 100, 140)], 100, 140);
    assert!(target(prompt, std::slice::from_ref(&item)).is_none());
    assert!(target(prompt, std::slice::from_ref(&download)).is_none());
    for lines in [
        vec![item.clone(), download.clone(), label("下载", 28, 100)],
        vec![item.clone(), download.clone(), label("项目", 100, 200)],
        vec![item.clone(), label("下载", 175, 138)],
        vec![item, label("下载", 510, 100)],
    ] {
        assert!(target(prompt, &lines).is_none());
    }
}
