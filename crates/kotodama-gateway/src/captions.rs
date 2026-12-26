//! Whole-message caption color requests. Only the explicit /caption command
//! owns malformed input. Unrecognized prose belongs to the normal conversation.

type Rgb = [u8; 3];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Command {
    Set {
        text_color: Option<[u8; 3]>,
        background: Option<[u8; 3]>,
    },
    Help,
}

const RESET: Command = Command::Set {
    text_color: None,
    background: None,
};

fn hex(s: &str) -> Option<Rgb> {
    let digits = s.strip_prefix('#')?;
    if digits.len() != 6 || !digits.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let [_, r, g, b] = u32::from_str_radix(digits, 16).ok()?.to_be_bytes();
    Some([r, g, b])
}

fn color(s: &str) -> Option<Rgb> {
    Some(match s.trim() {
        "white" | "白色" | "白" => [255; 3],
        "black" | "黑色" | "黑" => [0; 3],
        "red" | "红色" | "红" => [255, 0, 0],
        "yellow" | "黄色" | "黄" => [255, 255, 0],
        "blue" | "蓝色" | "蓝" => [0, 0, 255],
        "green" | "绿色" | "绿" => [0, 128, 0],
        "cyan" | "青色" | "青" => [0, 255, 255],
        "purple" | "紫色" | "紫" => [128, 0, 128],
        "pink" | "粉色" | "粉" => [255, 192, 203],
        "orange" | "橙色" | "橙" => [255, 165, 0],
        "gray" | "grey" | "灰色" | "灰" => [128; 3],
        other => return hex(other),
    })
}

fn slash(mut words: std::str::SplitWhitespace<'_>) -> Option<Command> {
    match (words.next(), words.next(), words.next()) {
        (Some(word), None, None) if word.eq_ignore_ascii_case("reset") => Some(RESET),
        (Some(fg), Some(bg), None) => Some(Command::Set {
            text_color: Some(hex(fg)?),
            background: Some(hex(bg)?),
        }),
        _ => None,
    }
}

/// Match the longer alternatives first, retaining the entire unmatched suffix.
fn after<'a>(text: &'a str, prefixes: &[&str]) -> Option<&'a str> {
    prefixes
        .iter()
        .find_map(|prefix| text.strip_prefix(prefix).map(str::trim_start))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Field {
    Text,
    Background,
}

fn set(field: Field, value: Rgb, second: Option<(Field, Rgb)>) -> Option<Command> {
    if second.is_some_and(|(other, _)| other == field) {
        return None;
    }
    let other = second.map(|(_, rgb)| rgb);
    let (text_color, background) = match field {
        Field::Text => (Some(value), other),
        Field::Background => (other, Some(value)),
    };
    Some(Command::Set {
        text_color,
        background,
    })
}

// The first clause must name the captions. Only the second clause may
// abbreviate the subject to "背景" or "文字".
fn zh_clause(s: &str, first: bool) -> Option<(Field, &str)> {
    let s = s.trim();
    let caption = after(s, &["字幕的", "字幕"]);
    if first && caption.is_none() {
        return None;
    }
    let s = caption.unwrap_or(s);
    let (field, rest) = if let Some(rest) = after(s, &["背景颜色", "背景色", "背景", "底色"])
    {
        (Field::Background, rest)
    } else if let Some(rest) = after(
        s,
        &[
            "文字颜色",
            "字体颜色",
            "文本颜色",
            "文字",
            "字体",
            "文本",
            "字色",
            "前景色",
        ],
    ) {
        (Field::Text, rest)
    } else {
        caption?;
        (Field::Text, after(s, &["颜色"]).unwrap_or(s))
    };
    let value = after(
        rest,
        &[
            "设置为",
            "设置成",
            "设为",
            "设成",
            "改成",
            "改为",
            "改用",
            "换成",
            "换为",
            "调成",
            "调为",
            "使用",
            "用",
        ],
    )?;
    Some((field, value))
}

fn chinese(s: &str) -> Option<Command> {
    let s = after(s, &["请你", "请", "麻烦你", "麻烦"]).unwrap_or(s);
    let s = after(s, &["帮我"]).unwrap_or(s);
    if matches!(
        s,
        "恢复默认字幕颜色" | "重置字幕颜色" | "恢复字幕默认颜色" | "恢复默认字幕配色"
    ) {
        return Some(RESET);
    }
    let s = after(s, &["把", "将"]).unwrap_or(s);
    if matches!(
        s,
        "字幕颜色恢复默认" | "字幕颜色恢复为默认" | "字幕颜色重置为默认" | "字幕配色恢复默认"
    ) {
        return Some(RESET);
    }
    if let Some((left, right)) = s.split_once(['，', ',']) {
        let (field, value) = zh_clause(left, true)?;
        let right = right.trim_start();
        let right = after(right, &["把", "将"]).unwrap_or(right);
        let (other, second) = zh_clause(right, false)?;
        return set(field, color(value)?, Some((other, color(second)?)));
    }
    let (field, value) = zh_clause(s, true)?;
    if field == Field::Text {
        if let Some((fg, bg)) = value.strip_suffix('底').and_then(|v| v.split_once('字')) {
            return set(
                Field::Text,
                color(fg)?,
                Some((Field::Background, color(bg)?)),
            );
        }
        if let Some((bg, fg)) = value.strip_suffix('字').and_then(|v| v.split_once('底')) {
            return set(
                Field::Background,
                color(bg)?,
                Some((Field::Text, color(fg)?)),
            );
        }
    }
    set(field, color(value)?, None)
}

fn on_background(fg: &str, bg: &str) -> Option<Command> {
    let bg = bg
        .strip_suffix(" background")
        .map_or(bg, |s| s.strip_prefix("a ").unwrap_or(s));
    set(
        Field::Text,
        color(fg)?,
        Some((Field::Background, color(bg)?)),
    )
}

fn english(s: &str) -> Option<Command> {
    let s = s.strip_prefix("please ").unwrap_or(s);
    if matches!(
        s,
        "reset caption colors"
            | "reset caption color"
            | "restore default caption colors"
            | "reset the caption colors"
            | "restore the default caption colors"
    ) {
        return Some(RESET);
    }
    if let Some((fg, bg)) = s.split_once(" captions on ") {
        return on_background(fg, bg);
    }
    let (verb, rest) = s.split_once(' ')?;
    let rest = rest.strip_prefix("the ").unwrap_or(rest);
    let rest = after(rest, &["captions ", "caption "])?;
    let (field, value) = if let Some(bg) = rest.strip_prefix("background ") {
        (Field::Background, bg)
    } else {
        (Field::Text, rest.strip_prefix("text ").unwrap_or(rest))
    };
    let value = after(value, &["color ", "colour "]).unwrap_or(value);
    let value = match verb {
        "make" => value,
        "set" | "change" => value.strip_prefix("to ")?,
        _ => return None,
    };
    if field == Field::Text {
        if let Some((fg, bg)) = value.split_once(" on ") {
            return on_background(fg, bg);
        }
    }
    set(field, color(value)?, None)
}

pub(crate) fn parse(input: &str) -> Option<Command> {
    let input = input.trim();
    let mut words = input.split_whitespace();
    let explicit = words.next()?.eq_ignore_ascii_case("/caption");
    if input.len() > 512
        || input.contains(['\u{2028}', '\u{2029}'])
        || input.chars().any(|c| c.is_control() && c != '\t')
    {
        return explicit.then_some(Command::Help);
    }
    if explicit {
        return Some(slash(words).unwrap_or(Command::Help));
    }
    let normalized = input
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_ascii_lowercase();
    let s = normalized
        .strip_suffix(['。', '！', '.', '!'])
        .unwrap_or(&normalized)
        .trim_end();
    chinese(s).or_else(|| english(s))
}

#[derive(Default)]
pub(crate) struct Style {
    colors: Option<(Rgb, Rgb)>,
}

impl Style {
    pub fn change(&mut self, cmd: Command) -> (Option<kotodama_proto::GatewayMsg>, &'static str) {
        use kotodama_proto::{collaboration::caption_contrast, GatewayMsg};
        let companion = |color, previous: Option<Rgb>| {
            if let Some(other) = previous.filter(|&p| caption_contrast(p, color) >= 4.5) {
                return other;
            }
            if caption_contrast([0; 3], color) > caption_contrast([255; 3], color) {
                [0; 3]
            } else {
                [255; 3]
            }
        };
        let Command::Set {
            text_color,
            background,
        } = cmd
        else {
            return (None, "请输入 /caption #FFFFFF #1A2434 设置字幕文字和背景，或输入 /caption reset 恢复默认配色。");
        };
        self.colors = match (text_color, background) {
            (Some(fg), Some(bg)) if caption_contrast(fg, bg) < 4.5 => {
                return (None, "文字与背景对比度过低，已保留原配色。请试试白字蓝底。")
            }
            (Some(fg), Some(bg)) => Some((fg, bg)),
            (Some(fg), None) => Some((fg, companion(fg, self.colors.map(|p| p.1)))),
            (None, Some(bg)) => Some((companion(bg, self.colors.map(|p| p.0)), bg)),
            (None, None) => None,
        };
        let message = if self.colors.is_some() {
            "已更新本次会话的字幕配色。"
        } else {
            "已恢复默认字幕配色。"
        };
        (
            Some(GatewayMsg::CaptionStyle {
                text_color: self.colors.map(|p| p.0),
                background: self.colors.map(|p| p.1),
            }),
            message,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const WHITE: Rgb = [255; 3];
    const BLACK: Rgb = [0; 3];
    const RED: Rgb = [255, 0, 0];
    const YELLOW: Rgb = [255, 255, 0];
    const BLUE: Rgb = [0, 0, 255];

    #[test]
    fn style_preserves_legible_colors_and_rejects_invisible_captions() {
        let mut style = Style::default();
        style.change(parse("把字幕背景改成蓝色").unwrap());
        assert_eq!(style.colors, Some((WHITE, BLUE)));
        style.change(parse("把字幕改成黄色").unwrap());
        assert_eq!(style.colors, Some((YELLOW, BLUE)));
        assert!(style
            .change(parse("/caption #000000 #111111").unwrap())
            .0
            .is_none());
        assert_eq!(style.colors, Some((YELLOW, BLUE)));
        style.change(parse("make captions blue").unwrap());
        assert_eq!(style.colors, Some((BLUE, WHITE)));
        style.change(parse("/caption reset").unwrap());
        assert_eq!(style.colors, None);
    }

    fn expect(inputs: &[&str], text_color: Option<Rgb>, background: Option<Rgb>) {
        for input in inputs {
            assert_eq!(
                parse(input),
                Some(Command::Set {
                    text_color,
                    background
                }),
                "{input:?}"
            );
        }
    }

    #[test]
    fn single_field_does_not_choose_a_companion_color() {
        expect(
            &[
                "把字幕背景改成蓝色",
                "请帮我将字幕的背景色设置为蓝色！",
                "Change the caption background color to blue.",
                "make caption background blue",
            ],
            None,
            Some(BLUE),
        );
        expect(
            &[
                "将字幕文字设置为白色",
                "请把字幕字体颜色改为白色。",
                "set caption text to white",
            ],
            Some(WHITE),
            None,
        );
        expect(
            &[
                "make captions red",
                "Please MAKE   the captions RED!",
                "字幕颜色用红色",
                "set the caption colour to #ff0000",
            ],
            Some(RED),
            None,
        );
    }

    #[test]
    fn both_colors_keep_their_roles() {
        expect(
            &[
                "字幕用黄色，背景用黑色",
                "字幕背景设为黑色, 文字用黄色",
                "请把字幕文字改成黄色，将字幕背景改为黑色。",
                "yellow captions on black",
            ],
            Some(YELLOW),
            Some(BLACK),
        );
        expect(
            &[
                "把字幕改成白字蓝底",
                "字幕改为蓝底白字",
                "white captions on blue",
                "make captions white on a blue background",
                "set captions to white on blue",
            ],
            Some(WHITE),
            Some(BLUE),
        );
        expect(
            &[
                "/caption #FFFFFF #1A2434",
                "  /CAPTION  #ffffff\t#1a2434  ",
                "字幕用 #ffffff，背景用 #1A2434",
            ],
            Some(WHITE),
            Some([0x1a, 0x24, 0x34]),
        );
        // Pairing and contrast are the session's responsibility.
        expect(&["/caption #000000 #000000"], Some(BLACK), Some(BLACK));
    }

    #[test]
    fn only_resets_clear_both_fields() {
        expect(
            &[
                "恢复默认字幕颜色",
                "请把字幕颜色恢复默认。",
                "重置字幕颜色",
                "reset caption colors",
                "Restore the default caption colors!",
                "/caption reset",
            ],
            None,
            None,
        );
    }

    #[test]
    fn malformed_explicit_commands_return_help_without_partial_updates() {
        for input in [
            "/caption",
            "/caption help",
            "/caption reset later",
            "/caption red blue",
            "/caption #FFFFFF",
            "/caption #FFF #000",
            "/caption #112233 #00000000",
            "/caption #112233 #gggggg",
            "/caption #+12345 #000000",
            "/caption #000000 #白白",
            "/caption #112233 #445566 extra",
            "/caption #123456\n#abcdef",
            "/caption reset; click 1 2",
            &format!("/caption {}", "x".repeat(513)),
        ] {
            assert_eq!(parse(input), Some(Command::Help), "{input:?}");
        }
    }

    #[test]
    fn leaves_other_commands_questions_and_editing_tasks_alone() {
        for input in [
            "",
            "/captions reset",
            "/captioning #112233 #445566",
            "/clear",
            "say /caption reset",
            "type make captions red",
            "复制 /caption #ffffff #000000",
            "白字蓝底",
            "背景用黑色",
            "把文字改成白色",
            "把标题背景改成蓝色",
            "把视频里的字幕改成红色",
            "将这段字幕翻译为英文",
            "把字幕改成你好",
            "不要把字幕背景改成蓝色",
            "怎么把字幕背景改成蓝色？",
            "字幕用黄色吗",
            "把字幕改成白字蓝底并保存",
            "字幕用黄色，背景用黑色，关闭窗口",
            "字幕用黄色，背景用未知色",
            "字幕用黄色，文字用蓝色",
            "恢复默认字幕颜色然后退出",
            "字幕背景改成蓝色\n点击保存",
            "请把把字幕用黄色",
            "把字幕改成白字底",
            "white on blue",
            "red captions",
            "make the background blue",
            "make subtitles for a video",
            "Make the video captions red",
            "make captions red in this clip",
            "Don't make captions red",
            "how do I make captions red?",
            "make captions red?",
            "make captions red and save",
            "white captions on blue and delete it",
            "make captions reddish",
            "reset caption colors tomorrow",
            "change caption to 'red'",
            "make captions red\u{2028}then close",
            "make captions red; key enter",
        ] {
            assert_eq!(parse(input), None, "{input:?}");
        }
    }
}
