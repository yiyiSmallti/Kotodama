//! Apply caption commands parsed identically by the desktop and gateway.

pub(crate) use kotodama_proto::captions::{parse, Command};

type Rgb = [u8; 3];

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
