//! Closed vocabulary for the offline demo. A reply can only contain an
//! annotation and explanatory text. It never goes through the action parser.

use kotodama_proto::{Annotation, AnnotationKind as Kind, Point, Size};

const ZH_HELP: &str = "离线演示只能按方位标注画面四角和中间，不能识别按钮。\n\
    每次发一句，试试「帮我圈出屏幕右上角」「用箭头指向屏幕中间」「把它移到左下角」「清除标注」。\
    「它」只指本次会话中用短句画出的最后一个标注。也可以问「怎么复制」。这些短句不会操作鼠标或键盘。\n\
    用坐标标注可输入 point 100 100。需要识别画面时，请在「设置 → 模型」配置模型，再开始新会话。";
const EN_HELP: &str = "This offline demo can mark the four corners and center. It cannot recognize on-screen buttons.\n\
    Try “Circle the top right”, “Draw an arrow to the center”, “Move it to the bottom left” and “Clear all annotations” in separate messages. \
    “It” means the last mark made with a phrase in this session. Try “How do I copy?” for shortcut help. These phrases never use the mouse or keyboard.\n\
    To interpret screen contents, configure a model in Settings → Model and start a new session.";

pub(super) fn help(input: &str) -> &'static str {
    if chinese(input) {
        ZH_HELP
    } else {
        EN_HELP
    }
}

fn chinese(input: &str) -> bool {
    input
        .chars()
        .any(|c| ('\u{4e00}'..='\u{9fff}').contains(&c))
}

pub(super) struct Example {
    zh: bool,
    request: Request,
}

enum Request {
    Help,
    Shortcut(Shortcut),
    Clear,
    Mark(Kind, Region),
    Move(Region),
}

enum Shortcut {
    Copy,
    Paste,
    Undo,
    Save,
    All,
}

#[derive(Clone, Copy)]
enum Region {
    TopLeft,
    TopRight,
    Center,
    BottomLeft,
    BottomRight,
}

impl Region {
    fn parse(s: &str) -> Option<Self> {
        let s = s.trim_start();
        let s = s.strip_prefix("屏幕").unwrap_or(s);
        let s = s
            .strip_prefix('的')
            .or_else(|| s.strip_prefix("the "))
            .unwrap_or(s);
        let s = s.strip_suffix(" of the screen").unwrap_or(s);
        let s = s.strip_suffix(" corner").unwrap_or(s);
        Some(match s.replace('-', " ").as_str() {
            "左上角" | "左上" | "top left" | "upper left" => Self::TopLeft,
            "右上角" | "右上" | "top right" | "upper right" => Self::TopRight,
            "中间" | "中心" | "中央" | "center" | "centre" | "middle" => Self::Center,
            "左下角" | "左下" | "bottom left" | "lower left" => Self::BottomLeft,
            "右下角" | "右下" | "bottom right" | "lower right" => Self::BottomRight,
            _ => return None,
        })
    }

    fn name(self, zh: bool) -> &'static str {
        let (cn, en) = match self {
            Self::TopLeft => ("左上角", "top left"),
            Self::TopRight => ("右上角", "top right"),
            Self::Center => ("中间", "center"),
            Self::BottomLeft => ("左下角", "bottom left"),
            Self::BottomRight => ("右下角", "bottom right"),
        };
        if zh {
            cn
        } else {
            en
        }
    }

    fn points(self, kind: Kind, size: Size) -> Option<Vec<Point>> {
        let w = i32::try_from(size.width).ok()?;
        let h = i32::try_from(size.height).ok()?;
        if w.min(h) < 3 {
            return None;
        }
        // Keep the outline inside the stream, including on portrait displays.
        let (left, top) = ((w / 8).max(1), (h / 8).max(1));
        let (right, bottom) = (w - 1 - left, h - 1 - top);
        let (x, y) = match self {
            Self::TopLeft => (left, top),
            Self::TopRight => (right, top),
            Self::Center => (w / 2, h / 2),
            Self::BottomLeft => (left, bottom),
            Self::BottomRight => (right, bottom),
        };
        let r = (w.min(h) / 14).max(1);
        Some(match kind {
            Kind::Circle | Kind::Highlight => {
                vec![Point::new(x - r, y - r), Point::new(x + r, y + r)]
            }
            Kind::Arrow => {
                // Aim the tip at the requested position and start farther inland.
                let dx = if x > w / 2 { -left } else { left };
                let dy = if y > h / 2 { -top } else { top };
                vec![Point::new(x + dx, y + dy), Point::new(x, y)]
            }
            Kind::Point => vec![Point::new(x, y)],
            _ => return None,
        })
    }
}

// Match the whole message. Do not extract a verb or a location from a longer
// request, or interpret a second clause as a command.
pub(super) fn parse(input: &str) -> Option<Example> {
    // A phrase followed by a script is not a script batch. In particular
    // "clear annotations" would otherwise also fit the old "clear ID" syntax.
    let (input, has_tail) = match input.split_once(';') {
        Some((first, rest)) => (first, !rest.trim().is_empty()),
        None => (input, false),
    };
    if input.len() > 256 {
        return None;
    }
    let zh = chinese(input);
    let normalized = input
        .trim()
        .trim_end_matches(['?', '？', '!', '！', '.', '。'])
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_ascii_lowercase();
    let s = normalized
        .strip_prefix("please ")
        .or_else(|| normalized.strip_prefix('请'))
        .unwrap_or(&normalized)
        .trim_start();
    let s = s.strip_prefix("帮我").unwrap_or(s).trim_start();
    let request = match s {
        "怎么开始"
        | "如何开始"
        | "怎么用"
        | "帮助"
        | "help"
        | "how do i start"
        | "how to start"
        | "how do i get started"
        | "how to get started"
        | "get started" => Request::Help,
        "清除标注"
        | "清空标注"
        | "清除所有标注"
        | "清除全部标注"
        | "clear annotations"
        | "clear the annotations"
        | "clear all annotations" => Request::Clear,
        _ => {
            if let Some(task) = ["怎么", "如何", "how do i ", "how to ", "how can i "]
                .iter()
                .find_map(|prefix| s.strip_prefix(prefix))
            {
                Request::Shortcut(match task {
                    "复制" | "copy" => Shortcut::Copy,
                    "粘贴" | "paste" => Shortcut::Paste,
                    "撤销" | "undo" => Shortcut::Undo,
                    "保存" | "save" => Shortcut::Save,
                    "复制/粘贴/撤销/保存" | "copy/paste/undo/save" => Shortcut::All,
                    _ => return None,
                })
            } else if let Some(place) = [
                "把它移到",
                "把标注移到",
                "把它移动到",
                "move it to ",
                "move the mark to ",
            ]
            .iter()
            .find_map(|prefix| s.strip_prefix(prefix))
            {
                Request::Move(Region::parse(place)?)
            } else {
                let (kind, place) = [
                    ("圈出", Kind::Circle),
                    ("圈一下", Kind::Circle),
                    ("circle ", Kind::Circle),
                    ("draw a circle in ", Kind::Circle),
                    ("draw a circle at ", Kind::Circle),
                    ("用箭头指向", Kind::Arrow),
                    ("画箭头指向", Kind::Arrow),
                    ("draw an arrow to ", Kind::Arrow),
                    ("point an arrow at ", Kind::Arrow),
                    ("point an arrow to ", Kind::Arrow),
                    ("draw an arrow pointing to ", Kind::Arrow),
                    ("draw an arrow pointing at ", Kind::Arrow),
                    ("use an arrow to point to ", Kind::Arrow),
                    ("高亮", Kind::Highlight),
                    ("highlight ", Kind::Highlight),
                    ("标记", Kind::Point),
                    ("mark ", Kind::Point),
                    ("point to ", Kind::Point),
                ]
                .into_iter()
                .find_map(|(prefix, kind)| s.strip_prefix(prefix).map(|p| (kind, p)))?;
                Request::Mark(kind, Region::parse(place)?)
            }
        }
    };
    Some(Example {
        zh,
        request: if has_tail { Request::Help } else { request },
    })
}

fn shortcut(task: Shortcut, platform: &str, zh: bool) -> String {
    let platform = platform.trim_start().to_ascii_lowercase();
    let os = platform
        .split(|c: char| !c.is_ascii_alphanumeric())
        .next()
        .unwrap_or_default();
    let keys = |key| match os {
        "macos" | "mac" | "darwin" | "osx" => format!("Command+{key} (⌘{key})"),
        "windows" | "win32" | "win64" | "linux" => format!("Ctrl+{key}"),
        _ => format!("macOS Command+{key} / Windows & Linux Ctrl+{key}"),
    };
    let (key, cn, en) = match task {
        Shortcut::Copy => ('C', "先选中要复制的内容", "Select what you want to copy"),
        Shortcut::Paste => (
            'V',
            "先把光标放在要粘贴的位置",
            "Place the cursor where you want to paste",
        ),
        Shortcut::Undo => (
            'Z',
            "切换到要撤销上一步操作的应用",
            "Focus the app where you want to undo the last edit",
        ),
        Shortcut::Save => (
            'S',
            "切换到要保存的文档",
            "Focus the document you want to save",
        ),
        Shortcut::All => {
            let [c, v, z, s] = ['C', 'V', 'Z', 'S'].map(keys);
            return if zh {
                format!("常见图形应用的快捷键为复制 {c}、粘贴 {v}、撤销 {z}、保存 {s}。演示不会替你按键。")
            } else {
                format!("In most graphical apps, use {c} to copy, {v} to paste, {z} to undo and {s} to save. No keys were pressed.")
            };
        }
    };
    let keys = keys(key);
    if zh {
        format!("{cn}，再按 {keys}。这是常见图形应用的快捷键，演示不会替你按键。")
    } else {
        format!("{en}, then press {keys}. This works in most graphical apps. No keys were pressed.")
    }
}

#[derive(Default)]
pub(super) struct Examples {
    serial: u64,
    last: Option<(Kind, String)>,
}

impl Examples {
    pub(super) fn forget(&mut self) {
        self.last = None;
    }

    // Anonymous script marks cannot be replaced individually. Never move an
    // older mark by mistake or wipe out other marks to simulate a move.
    pub(super) fn script_mark(&mut self, mark: &Annotation) {
        if mark.kind != Kind::Clear
            || mark.id.is_empty()
            || self.last.as_ref().is_some_and(|(_, id)| *id == mark.id)
        {
            self.forget();
        }
    }

    pub(super) fn reply(
        &mut self,
        example: Example,
        size: Size,
        platform: &str,
    ) -> (Option<Annotation>, String) {
        let Example { zh, request } = example;
        let (kind, region, id) = match request {
            Request::Help => return (None, if zh { ZH_HELP } else { EN_HELP }.into()),
            Request::Shortcut(task) => return (None, shortcut(task, platform, zh)),
            Request::Clear => {
                self.forget();
                return (
                    Some(Annotation::default()),
                    if zh {
                        "已发送清除全部标注的请求。"
                    } else {
                        "Requested removal of all annotations."
                    }
                    .into(),
                );
            }
            Request::Mark(kind, region) => {
                self.serial += 1;
                (kind, region, format!("mock-guide-{}", self.serial))
            }
            Request::Move(region) => {
                let Some((kind, id)) = &self.last else {
                    return (
                        None,
                        if zh {
                            "还没有可移动的标注。先试试「帮我圈出屏幕右上角」。"
                        } else {
                            "There is no mark to move. Try “Circle the top right” first."
                        }
                        .into(),
                    );
                };
                (*kind, region, id.clone())
            }
        };
        let mark = Annotation {
            kind,
            id,
            points: region.points(kind, size).unwrap_or_default(),
            ..Default::default()
        };
        if mark.validate(size).is_err() {
            return (
                None,
                if zh {
                    "当前画面尺寸不适合标注。"
                } else {
                    "The stream size does not support this mark."
                }
                .into(),
            );
        }
        self.last = Some((kind, mark.id.clone()));
        let place = region.name(zh);
        let text = if zh {
            format!("已向画面{place}发送标注，没有移动鼠标。")
        } else {
            format!("Sent a mark for the {place} of the frame. The mouse has not moved.")
        };
        (Some(mark), text)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shortcut_answers_follow_the_reported_host() {
        let mut demo = Examples::default();
        for (zh, en, letter) in [
            ("怎么复制", "How do I copy?", 'C'),
            ("怎么粘贴", "How can I paste?", 'V'),
            ("怎么撤销", "How to undo?", 'Z'),
            ("怎么保存", "How do I save?", 'S'),
        ] {
            for question in [zh, en] {
                for (platform, mac, ctrl) in [
                    ("macOS 15, 2 displays", true, false),
                    ("Darwin", true, false),
                    ("Windows 11", false, true),
                    ("Linux", false, true),
                    ("", true, true),
                ] {
                    let (mark, tip) =
                        demo.reply(parse(question).unwrap(), Size::new(0, 0), platform);
                    assert!(mark.is_none());
                    assert_eq!(tip.contains(&format!("Command+{letter}")), mac, "{tip}");
                    assert_eq!(tip.contains(&format!("Ctrl+{letter}")), ctrl, "{tip}");
                }
            }
        }
        let (_, tip) = demo.reply(
            parse("怎么复制/粘贴/撤销/保存").unwrap(),
            Size::new(0, 0),
            "Linux",
        );
        assert!(["Ctrl+C", "Ctrl+V", "Ctrl+Z", "Ctrl+S"]
            .iter()
            .all(|key| tip.contains(key)));
    }

    #[test]
    fn fixed_regions_fit_portrait_landscape_and_small_streams() {
        let mut demo = Examples::default();
        for (input, kind) in [
            (
                "Please circle the top-right corner of the screen!",
                Kind::Circle,
            ),
            ("Draw an arrow to the middle of the screen", Kind::Arrow),
            ("Highlight the lower left", Kind::Highlight),
            ("标记屏幕右下角", Kind::Point),
            ("请帮我圈出屏幕的左上角。", Kind::Circle),
        ] {
            for size in [Size::new(240, 851), Size::new(777, 121), Size::new(8, 8)] {
                let (mark, _) = demo.reply(parse(input).unwrap(), size, "");
                let mark = mark.unwrap();
                assert_eq!(mark.kind, kind);
                mark.validate(size).unwrap();
            }
            for size in [
                Size::new(0, 2),
                Size::new(1, 1),
                Size::new(u32::MAX, u32::MAX),
            ] {
                assert!(demo.reply(parse(input).unwrap(), size, "").0.is_none());
            }
        }
    }

    #[test]
    fn script_commands_keep_their_grammar_and_cannot_move_an_unrelated_mark() {
        for script in [
            "move 50 40",
            "point 1 2",
            "circle 1 2 3 4",
            "clear tip",
            "key ctrl+s",
            "say 怎么开始",
        ] {
            assert!(parse(script).is_none());
        }
        let mut demo = Examples::default();
        let size = Size::new(80, 60);
        let mark = demo
            .reply(parse("Circle the top right").unwrap(), size, "")
            .0
            .unwrap();
        let follow_up = || parse("Move it to the center").unwrap();
        demo.script_mark(&Annotation {
            id: "unrelated".into(),
            ..Default::default()
        });
        assert_eq!(demo.reply(follow_up(), size, "").0.unwrap().id, mark.id);
        demo.script_mark(&Annotation {
            id: mark.id,
            ..Default::default()
        });
        assert!(demo.reply(follow_up(), size, "").0.is_none());
        demo.reply(parse("Mark the center").unwrap(), size, "");
        demo.script_mark(&Annotation {
            kind: Kind::Point,
            points: vec![Point::new(1, 1)],
            ..Default::default()
        });
        assert!(demo.reply(follow_up(), size, "").0.is_none());
    }
}
