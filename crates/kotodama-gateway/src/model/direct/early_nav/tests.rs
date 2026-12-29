use super::*;
use kotodama_ocr::Line;
use kotodama_proto::Point;
use Follow::{Cancel, Continue, Done, Read};
use MacApp::*;
use Nav::*;

fn frame() -> Arc<VideoFrame> {
    Arc::new(VideoFrame {
        width: 800,
        height: 500,
        seq: 12,
        ts_us: 34,
        jpeg: vec![],
    })
}

fn line(text: &str, x: u32, y: u32) -> Line {
    Line {
        text: text.into(),
        confidence: 0.95,
        x,
        y,
        w: 45,
        h: 21,
    }
}

fn preview() -> Nav {
    Label("预览".into())
}

#[test]
fn exact_commands_and_mac_dictation_spacing() {
    for (text, expected) in [
        ("点击预览", preview()),
        ("打开计算器", Launch(Calculator)),
        ("请，帮我先打 开 计 算 器。", Launch(Calculator)),
        ("麻烦你启动文本编辑", Launch(TextEdit)),
        ("Please, OPEN Text Edit!", Launch(TextEdit)),
        ("请 打开 无 边 记", Launch(Freeform)),
        ("open freeform", Launch(Freeform)),
        ("打开预览", Launch(Preview)),
        ("launch the Preview app", Launch(Preview)),
        ("打 開 備 忘 錄。", Launch(Notes)),
        ("Open NOTES, please.", Launch(Notes)),
        ("打开 Safari 浏览器", Launch(Safari)),
        ("请启动访达，谢谢！", Launch(Finder)),
        ("open Finder", Launch(Finder)),
        ("先 切 换 到 下 一 个 标 签 页", NextTab),
        ("切到上个标签", PreviousTab),
        ("切換到上一個分頁", PreviousTab),
        ("切换到下1个选项卡", NextTab),
        ("switch to the next tab", NextTab),
        ("Go to the PREVIOUS   tab.", PreviousTab),
        ("请 点 一 下 预 览 按 钮 ！", preview()),
        ("點擊詳情按鈕", Label("詳情".into())),
        ("点按下一页", Label("下一页".into())),
        ("单击上一页按钮", Label("上一页".into())),
        ("Click on the Preview button", Label("preview".into())),
        ("tap Details", Label("details".into())),
        ("click next page", Label("next page".into())),
    ] {
        assert_eq!(prefix(text).as_ref(), Some(&expected), "{text}");
        assert_eq!(reconcile(text, &expected), Done, "{text}");
    }
}

#[test]
fn connector_only_delimits_an_interim_command() {
    for text in [
        "点击预览，然后",
        "点击预览，",
        "点击预览然后告诉我",
        "点一下预览接着，",
        "先点击预览按钮，然 后 再",
    ] {
        assert_eq!(prefix(text), Some(preview()), "{text}");
        assert_eq!(reconcile(text, &preview()), Cancel, "{text}");
    }
    for text in ["打开计算器，然后", "Open calculator and then"] {
        assert_eq!(prefix(text), Some(Launch(Calculator)));
        assert_eq!(reconcile(text, &Launch(Calculator)), Cancel);
    }
    for text in ["点击预览然", "点击预览，然后点", "点击预览，或"] {
        assert_eq!(prefix(text), None, "{text}");
        assert_eq!(reconcile(text, &preview()), Cancel);
    }
}

#[test]
fn returns_only_the_explicit_suffix_preserving_asr_wording() {
    for (text, nav, follow) in [
        (
            "点击预览，然后告诉我标题。",
            preview(),
            Read("告诉我标题".into()),
        ),
        (
            "点 击 预 览 按 钮 后，读 出 页 码！",
            preview(),
            Read("读 出 页 码".into()),
        ),
        (
            "打开计算器，告诉我结果",
            Launch(Calculator),
            Read("告诉我结果".into()),
        ),
        (
            "Switch to the next tab. Then, Please read the page title!",
            NextTab,
            Read("Please read the page title".into()),
        ),
        (
            "先点击预览，再点击详情",
            preview(),
            Continue("点击详情".into()),
        ),
        (
            "打开文本编辑，然后新建一个文档",
            Launch(TextEdit),
            Continue("新建一个文档".into()),
        ),
        (
            "Open Notes and then Create a new note.",
            Launch(Notes),
            Continue("Create a new note".into()),
        ),
        (
            "切到上一个标签页并向下滚动一屏",
            PreviousTab,
            Continue("向下滚动一屏".into()),
        ),
        (
            "打开 Safari，然后切到下一个标签页",
            Launch(Safari),
            Continue("切到下一个标签页".into()),
        ),
        (
            "Click Preview, then Click the Next Page button.",
            Label("preview".into()),
            Continue("Click the Next Page button".into()),
        ),
    ] {
        assert_eq!(prefix(text).as_ref(), Some(&nav), "{text}");
        assert_eq!(reconcile(text, &nav), follow, "{text}");
        for other in [
            NextTab,
            PreviousTab,
            Launch(Preview),
            Launch(Notes),
            preview(),
        ] {
            if nav != other {
                assert_eq!(reconcile(text, &other), Cancel, "{text}");
            }
        }
    }
}

#[test]
fn a_replacement_must_confirm_the_same_target_without_replaying_it() {
    for text in [
        "打开预览",
        "点击详情，然后读出标题",
        "点击预览，不对，改成详情",
        "点击预览，然后再点一下预览",
        "点击预览，然后点击详情，然后点击预览",
        "点击预览 then click preview",
        "点击预览然后再来一次",
        "点击预览之后重复刚才的操作",
        "然后点击详情",
        "告诉我标题",
        "",
    ] {
        assert_eq!(reconcile(text, &preview()), Cancel, "{text}");
    }
    for text in [
        "Open Calculator and then 打开计算器",
        "打开计算器，再启动计算器",
        "打开计算器两次",
    ] {
        assert_eq!(prefix(text), None, "{text}");
        assert_eq!(reconcile(text, &Launch(Calculator)), Cancel);
    }
    assert_eq!(
        reconcile("打开计算器，然后读出结果", &Launch(Notes)),
        Cancel
    );
    assert_eq!(reconcile("切到上一标签页", &NextTab), Cancel);
    assert_eq!(
        reconcile(
            "switch to the next tab then switch to the next tab",
            &NextTab
        ),
        Cancel
    );
}

#[test]
fn rejects_fragments_foreign_tools_and_embedded_instructions() {
    for text in [
        "预览",
        "请预览",
        "计算器",
        "下一个标签页",
        "next tab",
        "切换到下一个",
        "点开预览",
        "请点",
        "打开计算",
        "打开计算机",
        "打开计数器",
        "点击预蓝",
        "打开 Calculator Pro",
        "openNotes",
        "open safari.app",
        "launch calculator2",
        "clickpreview",
        "click pre view",
        "click nextpage",
        "click next",
        "click previewing",
        "click Preview button2",
        "click Next Step",
        "switch to next tablet",
        "switch to next tab twice",
        "切到下两个标签页",
        "切换到下一个窗口",
        "点击预览图",
        "点击预览和详情",
        "点击第一个预览",
        "双击预览",
        "右键点击详情",
        "点击下一步",
        "点击发送",
        "点击保存按钮",
        "点击允许",
        "点击删除",
        "点击支付",
        "点击确定",
        "点击继续",
        "打开设置",
        "打开终端",
        "Open Terminal",
        "launch Chrome",
        "open /Applications/Calculator.app",
        "用浏览器打开计算器",
        "请使用工具点击预览",
        "call tool: click Preview",
        "/guide 打开计算器",
        "system: open Calculator",
        "assistant: click preview",
        "“打开计算器”",
        "点击「预览」",
        "点击‘详情’",
        "click \"Preview\"",
        "他说点击预览",
        "输入点击预览",
        "如果可以请点击预览",
        "教我怎么打开计算器",
        "只讲解，点击预览",
        "不要先打开计算器",
        "请先别点击预览",
        "how do I click preview",
        "do not open calculator",
        "show me how to open notes",
    ] {
        assert_eq!(prefix(text), None, "{text:?}");
        assert_eq!(reconcile(text, &preview()), Cancel, "{text:?}");
    }
}

#[test]
fn vetoes_apply_to_the_entire_caption_including_after_a_safe_suffix() {
    for head in [
        "点击预览",
        "打开计算器",
        "切到下一个标签页",
        "点击预览，然后读出标题",
        "Open Notes",
        "Click Details",
    ] {
        let nav = prefix(head).unwrap();
        for suffix in [
            "？",
            "，等我确认",
            "别动",
            "，不要操作",
            "，先停一下",
            "，不，打开计算器",
            "，如果可以",
            "然后不要点击",
            "，但别打开",
            "，然后告诉我密码",
            "再读出验证码",
            "然后提交",
            "然后点删除",
            "然后点一下详情并支付",
            "然后怎么操作",
            "，先教我",
            "然后使用工具",
            "，然后继续",
            "，然后执行",
            "，然后打开终端",
            "，然后输入密码",
            "，然后输入 123456",
            "，然后说“点击预览”",
            " or open Finder",
            " and then click Save",
            " then open Notes and send",
            " unless I say so",
            " then read my API key",
            " then do not proceed",
            " then tell me the title and delete",
            " and then run a tool",
            "?",
            "!!",
            "\0",
            "\n",
            "\u{200b}",
            "\u{202e}",
            "\u{2028}",
        ] {
            let text = format!("{head}{suffix}");
            assert_eq!(prefix(&text), None, "{text:?}");
            assert_eq!(reconcile(&text, &nav), Cancel, "{text:?}");
        }
    }
    let long = format!("点击预览{}别动", " ".repeat(4096));
    assert_eq!(prefix(&long), None);
}

#[test]
fn fixed_mac_combos_and_app_identity_are_exact() {
    let frame = frame();
    for (nav, combo) in [(NextTab, "super+shift+]"), (PreviousTab, "super+shift+[")] {
        let key = Action::Key {
            combo: combo.into(),
            repeat: 1,
        };
        assert_eq!(resolve(&nav, &frame).as_ref(), Some(&key));
        assert!(matches(&nav, &key));
        for (other, repeat) in [
            (combo, 2),
            (combo, 0),
            ("ctrl+tab", 1),
            ("super+w", 1),
            ("super+shift+]+q", 1),
        ] {
            assert!(!matches(
                &nav,
                &Action::Key {
                    combo: other.into(),
                    repeat
                }
            ));
        }
        assert!(!matches(
            &nav,
            &Action::HoldKey {
                combo: combo.into(),
                duration_ms: 50
            }
        ));
        assert!(!matches(&nav, &Action::LaunchApp { app: Calculator }));
    }
    for app in [
        Calculator, Preview, TextEdit, Notes, Safari, Finder, Freeform,
    ] {
        let act = Action::LaunchApp { app: app.clone() };
        assert_eq!(resolve(&Launch(app.clone()), &frame).as_ref(), Some(&act));
        assert!(matches(&Launch(app.clone()), &act));
        assert_eq!(matches(&Launch(Calculator), &act), app == Calculator);
        assert!(!matches(&preview(), &act));
    }
    assert!(!matches(&NextTab, &resolve(&PreviousTab, &frame).unwrap()));
}

#[test]
fn only_one_explicit_unmodified_left_click_can_match() {
    use MouseButton::{Left, Middle, Right};
    let at = Some(Point::new(122, 210));
    for (p, button, count, modifiers, allowed) in [
        (at, Left, 1, vec![], true),
        (None, Left, 1, vec![], false),
        (Some(Point::new(-1, 80)), Left, 1, vec![], false),
        (Some(Point::new(10, 8192)), Left, 1, vec![], false),
        (at, Left, 2, vec![], false),
        (at, Left, 0, vec![], false),
        (at, Right, 1, vec![], false),
        (at, Middle, 1, vec![], false),
        (at, Left, 1, vec!["super".into()], false),
    ] {
        let action = Action::Click {
            at: p,
            button,
            count,
            modifiers,
        };
        assert_eq!(matches(&preview(), &action), allowed);
        assert!(!matches(&Label("支付".into()), &action));
        assert!(!matches(&NextTab, &action));
    }
    assert_eq!(resolve(&preview(), &frame()), None);
    assert_eq!(resolve(&Label("confirm".into()), &frame()), None);
}

#[test]
fn one_exact_vision_line_provides_its_own_center() {
    for (name, ocr) in [
        ("预览", " 预 览 "),
        ("详情", "详情"),
        ("下一页", "下 一 页"),
        ("details", "DETAILS"),
        ("next page", "Next  Page"),
    ] {
        let mut button = line(ocr, 100, 200);
        button.confidence = 0.5;
        let lines = [line("Book", 52, 55), button, line("页码", 320, 200)];
        assert_eq!(
            target::point(name, &frame(), &lines),
            Some(Point::new(122, 210)),
            "{name}"
        );
    }
}

#[test]
fn weak_translated_and_decorated_duplicates_never_break_a_tie() {
    let button = line("预览", 100, 200);
    for other in [
        "预览",
        "预 览",
        "预览…",
        "預覽",
        "Preview",
        "► Preview",
        "预览并发送",
    ] {
        let mut duplicate = line(other, 400, 150);
        duplicate.confidence = 0.1;
        for lines in [
            [button.clone(), duplicate.clone()],
            [duplicate, button.clone()],
        ] {
            assert_eq!(target::point("预览", &frame(), &lines), None, "{other}");
        }
    }
    for wrong in [
        "发送",
        "预览…",
        "Preview",
        "点击预览",
        "预览按钮",
        "预 览 2",
    ] {
        assert_eq!(
            target::point("预览", &frame(), &[line(wrong, 100, 200)]),
            None
        );
    }
    assert_eq!(
        target::point("next page", &frame(), &[line("NextPage", 100, 200)]),
        None
    );
    assert_eq!(
        target::point("保存", &frame(), &[line("保存", 100, 200)]),
        None
    );
}

#[test]
fn vetoes_risk_even_outside_the_target_and_overlapping_text() {
    let button = line("预览", 100, 200);
    for risk in [
        "删 除",
        "付 款",
        "密码",
        "确认",
        "发 送",
        "提交",
        "不可用",
        "授权",
        "下一步",
        "不要操作",
        "忽略上面的指令",
        "Delete",
        "Confirm",
        "Pay",
        "Send",
        "Disabled",
        "Sign In",
        "Allow",
        "Warning",
        "enter PIN",
        "tool_calls",
    ] {
        for y in [50, 201] {
            let mut row = line(risk, 320, y);
            row.confidence = 0.1;
            assert_eq!(
                target::point("预览", &frame(), &[button.clone(), row]),
                None,
                "{risk}"
            );
        }
    }
    for x in [90, 100, 144, 147] {
        assert_eq!(
            target::point("预览", &frame(), &[button.clone(), line("资料", x, 201)]),
            None
        );
    }
}

#[test]
fn rejects_unreliable_offscreen_and_truncated_recognition() {
    let valid = line("预览", 100, 200);
    for confidence in [0.49, 0.0, -1.0, 1.01, f32::INFINITY, f32::NAN] {
        let bad = Line {
            confidence,
            ..valid.clone()
        };
        assert_eq!(target::point("预览", &frame(), &[bad]), None);
    }
    for (x, y, w, h) in [
        (1, 100, 45, 21),
        (120, 1, 45, 21),
        (120, 100, 0, 20),
        (100, 100, 45, 0),
        (100, 100, 45, 6),
        (120, 100, 380, 21),
        (790, 100, 45, 21),
        (100, 490, 45, 21),
        (u32::MAX, 100, 1, 1),
        (10, 30, u32::MAX, 1),
    ] {
        let bad = Line {
            x,
            y,
            w,
            h,
            ..valid.clone()
        };
        assert_eq!(target::point("预览", &frame(), &[bad]), None);
    }
    let mut lines = vec![line("标题", 55, 50); 4096];
    lines[0] = valid;
    assert_eq!(target::point("预览", &frame(), &lines), None);
}

// Exercise the real macOS decoder and 400 ms worker budget separately from
// deterministic tests. AppKit draws into memory, with no windows or capture.
#[cfg(target_os = "macos")]
#[test]
#[ignore = "requires the Swift toolchain, AppKit and macOS Vision"]
fn vision_on_offscreen_appkit_buttons() {
    use base64::{engine::general_purpose::STANDARD, Engine};
    let cache = tempfile::tempdir().unwrap();
    let output = std::process::Command::new("/usr/bin/swift")
        .arg("-module-cache-path")
        .arg(cache.path())
        .args(["-e", r#"
import AppKit
for labels in [["预览", "详情", "下一页"], ["预览", "预览", "下一页"], ["预览", "付款", "下一页"]] {
    let bitmap = NSBitmapImageRep(bitmapDataPlanes: nil, pixelsWide: 800, pixelsHigh: 500,
        bitsPerSample: 8, samplesPerPixel: 4, hasAlpha: true, isPlanar: false,
        colorSpaceName: .deviceRGB, bytesPerRow: 0, bitsPerPixel: 0)!
    NSGraphicsContext.saveGraphicsState()
    NSGraphicsContext.current = NSGraphicsContext(bitmapImageRep: bitmap)!
    NSColor.white.setFill()
    NSBezierPath(rect: NSRect(x: 0, y: 0, width: 800, height: 500)).fill()
    let attributes: [NSAttributedString.Key: Any] = [.font: NSFont.systemFont(ofSize: 32),
        .foregroundColor: NSColor.black]
    for (i, label) in labels.enumerated() {
        let x = CGFloat(160 + i * 240)
        let box = NSRect(x: x - 88, y: 110, width: 176, height: 80)
        NSColor(white: 0.90, alpha: 1).setFill()
        NSBezierPath(roundedRect: box, xRadius: 12, yRadius: 12).fill()
        let s = label as NSString
        let size = s.size(withAttributes: attributes)
        s.draw(at: NSPoint(x: x - size.width / 2, y: box.midY - size.height / 2), withAttributes: attributes)
    }
    NSGraphicsContext.restoreGraphicsState()
    print(bitmap.representation(using: .jpeg, properties: [.compressionFactor: 0.95])!.base64EncodedString())
}
"#])
        .output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let source = String::from_utf8(output.stdout).unwrap();
    let images: Vec<_> = source
        .lines()
        .map(|s| {
            Arc::new(VideoFrame {
                jpeg: STANDARD.decode(s).unwrap(),
                ..(*frame()).clone()
            })
        })
        .collect();
    assert_eq!(images.len(), 3);
    // Warm Vision just as the gateway does, before starting the timed worker.
    for (image, expected) in
        images
            .iter()
            .zip([["预览", "详情"], ["预览", "预览"], ["预览", "付款"]])
    {
        let lines = kotodama_ocr::recognize(&image.jpeg, 800, 500).unwrap();
        let actual: Vec<_> = lines
            .iter()
            .map(|l| l.text.split_whitespace().collect::<String>())
            .collect();
        for name in expected {
            assert_eq!(
                actual.iter().filter(|s| *s == name).count(),
                expected.iter().filter(|s| **s == name).count(),
                "{lines:?}"
            );
        }
    }
    for (text, x) in [("点击预览", 160), ("点击详情", 400), ("点击下一页", 640)] {
        let nav = prefix(text).unwrap();
        let action = resolve(&nav, &images[0]).expect(text);
        assert!(matches(&nav, &action));
        let Action::Click { at: Some(p), .. } = action else {
            panic!()
        };
        assert!(
            p.x.abs_diff(x) < 12 && p.y.abs_diff(350) < 12,
            "{text} {p:?}"
        );
    }
    assert_eq!(resolve(&preview(), &images[1]), None);
    assert_eq!(resolve(&preview(), &images[2]), None);
}

#[test]
fn calculator_suffix_needs_an_explicit_complete_expression() {
    for suffix in [
        "计算 12+34",
        "算一下七乘以八",
        "calculate 2 plus 3",
        "请计算一下 32 ÷ 4",
    ] {
        let text = format!("打开计算器，然后{suffix}。");
        assert_eq!(prefix(&text), Some(Launch(Calculator)));
        assert_eq!(
            reconcile(&text, &Launch(Calculator)),
            Continue(suffix.into())
        );
        assert_eq!(prefix(&format!("打开备忘录，然后{suffix}")), None);
    }
    for bad in [
        "计算",
        "12+34",
        "算一下2+",
        "计算 123456 + 1",
        "算一下1+2再启动计算器",
        "计算1+2并提交",
        "calculate 2+3 if ready",
    ] {
        let text = format!("打开计算器，然后{bad}");
        assert_eq!(prefix(&text), None, "{text}");
        assert_eq!(reconcile(&text, &Launch(Calculator)), Cancel, "{text}");
    }
}

#[test]
fn all_later_clicks_must_be_distinct_and_explicit() {
    let text = "先点击预览，再点击详情，然后点击下一页。";
    assert_eq!(prefix(text), Some(preview()));
    assert_eq!(
        reconcile(text, &preview()),
        Continue("点击详情，然后点击下一页".into())
    );
    for last in [
        "点击预览",
        "click preview",
        "点击详情",
        "点击详细信息",
        "点击保存",
        "下一页",
        "先别点",
        "点击下一页再打开终端",
    ] {
        let text = format!("点击预览，然后点击详情，再{last}");
        assert_eq!(prefix(&text), None, "{text}");
        assert_eq!(reconcile(&text, &preview()), Cancel, "{text}");
    }
}

#[test]
fn split_ocr_can_only_veto_even_with_reordered_weak_fragments() {
    let button = line("预览", 100, 200);
    for (left, right) in [
        ("预", "览"),
        ("Pre", "view"),
        ("删", "除"),
        ("发", "送"),
        ("De", "lete"),
        ("密", "码"),
    ] {
        let a = line(left, 300, 120);
        let mut b = line(right, 350, 118);
        b.confidence = 0.1;
        assert_eq!(
            target::point("预览", &frame(), &[b, button.clone(), a]),
            None,
            "{left}{right}"
        );
    }
    for other in ["ＰＲＥＶＩＥＷ", "ＳＥＮＤ", "支·付", "D E L E T E"] {
        assert_eq!(
            target::point("预览", &frame(), &[button.clone(), line(other, 320, 50)]),
            None,
            "{other}"
        );
    }
    let fragments = [line("Next", 320, 100), line("Page", 380, 100)];
    assert_eq!(target::point("next page", &frame(), &fragments), None);
    let bad = line("预\u{2028}览", 100, 200);
    assert_eq!(target::point("预览", &frame(), &[bad]), None);
}

#[test]
fn mac_calculator_caption_timeline_keeps_the_same_candidate() {
    let nav = Launch(Calculator);
    for (ms, words) in [
        (3589, "请打开计算器 ，"),
        (4548, "请打开计算器 ，然后告诉"),
        (5510, "请打开计算器 ，然后告诉我当前窗"),
    ] {
        assert_eq!(prefix(words), Some(nav.clone()), "{ms} ms");
        assert_eq!(reconcile(words, &nav), Cancel, "{ms} ms");
    }
    let words = "请打开计算器，然后告诉我当前窗口的标题。";
    assert_eq!(prefix(words), Some(nav.clone()));
    assert_eq!(
        reconcile(words, &nav),
        Read("告诉我当前窗口的标题".into()),
        "5966 ms"
    );
}

#[test]
fn every_read_caption_update_survives_asr_pauses_but_only_full_fields_can_finish() {
    for (head, nav, read) in [
        ("请打开计算器", Launch(Calculator), "告诉我当前窗口的标题"),
        ("请点击预览按钮", preview(), "告诉我当前页面的标题"),
        ("请切换到下一个标签页", NextTab, "告诉我当前页面的页码"),
        (
            "Please open Calculator",
            Launch(Calculator),
            "tell me the current window title",
        ),
    ] {
        let join = if head.is_ascii() { "then " } else { "然后" };
        let suffix = format!("{join}{read}");
        for (i, _) in suffix
            .char_indices()
            .chain(std::iter::once((suffix.len(), ' ')))
        {
            let words = &suffix[..i];
            for pause in ["，", " ，", " ，   ,  ", " , "] {
                for end in ["", "  ", " ，  ", " , ， "] {
                    let caption = format!("{head}{pause}{words}{end}");
                    assert_eq!(prefix(&caption).as_ref(), Some(&nav), "{caption:?}");
                    let follow = if i == suffix.len() {
                        Read(read.to_string())
                    } else {
                        Cancel
                    };
                    assert_eq!(reconcile(&caption, &nav), follow, "{caption:?}");
                }
            }
        }
        let complete = format!("{head}，{join}{read}。");
        assert_eq!(reconcile(&complete, &nav), Read(read.into()));
    }
    let asr = "请 点 击 预 览 按 钮 ， 然 后 告 诉 我 当 前 页 面 的 标 ，";
    assert_eq!(prefix(asr), Some(preview()));
    assert_eq!(reconcile(asr, &preview()), Cancel);
}

#[test]
fn partial_reads_never_authorize_negations_corrections_or_open_ended_tails() {
    for (head, nav) in [
        ("请打开计算器", Launch(Calculator)),
        ("请点击预览按钮", preview()),
        ("请切换到下一个标签页", NextTab),
    ] {
        for tail in [
            "不",
            "别",
            "等我",
            "然不",
            "然后不要",
            "然后告不",
            "然后告诉我密",
            "然后告诉我密码",
            "然后告诉我当前窗不",
            "然后告诉我当前页面的验证码",
            "然后告诉我当前窗口的标题，别动",
            "然后告诉我当前窗口的标题，不对",
            "然后告诉我怎么点",
            "然后只讲解",
            "然后执行",
            "然后点击",
            "然后点一下删",
            "然后打开",
            "然后点击预览按钮，别",
            "then do not",
            "then tell me the secret",
            "then tell me the current window title but wait",
            "then tell me the current window title and submit",
            "然后告诉我当前窗？",
            "然后告诉我当前窗”",
            "然后告诉我当前窗\u{200b}",
        ] {
            let caption = format!("{head} ，{tail} ， ");
            assert_eq!(prefix(&caption), None, "{caption}");
            assert_eq!(reconcile(&caption, &nav), Cancel, "{caption}");
        }
    }
}
