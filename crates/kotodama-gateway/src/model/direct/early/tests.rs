use super::{
    prefix, reconcile,
    Direction::{self, Down, Up},
    Follow::{Cancel, Done, Read},
};

fn opposite(direction: Direction) -> Direction {
    match direction {
        Up => Down,
        Down => Up,
    }
}

fn rejected(text: &str) {
    assert_eq!(prefix(text), None, "{text:?}");
    assert_eq!(
        super::SpokenScroll::default().update(text),
        None,
        "{text:?}"
    );
    for direction in [Up, Down] {
        assert_eq!(reconcile(text, direction), Cancel, "{text:?}");
    }
}

#[test]
fn a_complete_polite_scroll_survives_mac_interim_punctuation() {
    assert_eq!(prefix("请向下滚动 ，"), Some(Down));
    assert_eq!(prefix("請 往 上 滾 動。"), Some(Up));
    rejected("請 往 上 滾 動");
    assert_eq!(
        reconcile("请向下滚动 ，然后告诉我屏幕上的页码。", Down),
        Read("告诉我屏幕上的页码".into())
    );
    for unsafe_text in [
        "请向下滚",
        "请下滚动",
        "请向下滚动一瓶",
        "请向下滚动 ，一平",
        "请向下滚动 ，然后",
        "请向下滚动 ，然后点击下一页",
        "请向下滚动 ，不要再滚动了",
        "请向下滚动两次",
        "请往下滚动，接着执行",
    ] {
        rejected(unsafe_text);
    }
}

#[test]
fn mac_screen_homophones_need_both_the_command_and_a_page_question() {
    for (interim, full, direction, read) in [
        (
            "请向下滚动一瓶 ，然后告",
            "请向下滚动一瓶 ，然后告诉我屏幕上的页码。",
            Down,
            "告诉我屏幕上的页码",
        ),
        (
            "请 向 上 滚 动 一 平 ， 然 后 告 诉 我 当",
            "请向上滚动一平，然后告诉我当前页面的标题",
            Up,
            "告诉我当前页面的标题",
        ),
        (
            "请向下滚动一屏，接着读",
            "请向下滚动一屏，接着读出页面标题。",
            Down,
            "读出页面标题",
        ),
    ] {
        let mut speech = super::SpokenScroll::default();
        assert_eq!(speech.update(interim), None);
        assert_eq!(
            speech.update(interim.split_inclusive('，').next().unwrap()),
            None
        );
        assert_eq!(speech.update(interim), Some(direction));
        assert_eq!(speech.update(full), Some(direction));
        assert_eq!(reconcile(interim, direction), Cancel);
        assert_eq!(reconcile(full, direction), Read(read.into()));
        assert_eq!(reconcile(full, opposite(direction)), Cancel);
    }
    for bad in [
        "请向下滚动一瓶",
        "请向下滚动一平 ，",
        "请向下滚动一瓶 ，然后",
        "请向下滚动一瓶水，然后告诉我标题",
        "请向下滚动一瓶 ，然后告诉别人",
        "请向下滚动一瓶 ，然后告诉我密码",
        "请向下滚动一瓶 ，然后告诉我标题并发送",
        "请向下滚动一平 ，然后点击预览",
        "请向下滚动一瓶 ，接着读出验证码",
        "请向下滚动一瓶 ，然后告\n诉我标题",
        "请不要向下滚动一瓶 ，然后告诉我页码",
        "请向下滚动一眼 ，然后告诉我页码",
        "向下滚动一平，然后告诉我页码",
        "请向下滚动一瓶 ，然后告诉我页码？",
        "请向下滚动一瓶，接着读出页面标题。停手。",
    ] {
        let mut speech = super::SpokenScroll::default();
        assert_eq!(speech.update("请向下滚动一瓶 ，"), None);
        assert_eq!(speech.update(bad), None, "{bad}");
        rejected(bad);
    }
    // A typed or follow-up command never receives the speech exception.
    assert_eq!(prefix("请向下滚动一瓶，然后告诉我标题。"), None);
}

#[test]
fn one_explicit_screen_in_either_direction() {
    for (text, direction) in [
        ("请向下滚动一屏", Down),
        ("向上滚动一屏", Up),
        ("往下滚一屏", Down),
        ("麻烦你帮我向上滚动一页。", Up),
        ("请，向下，滚动 1 屏！", Down),
        ("  请 你 往 上 滚 动， 一 屏 。  ", Up),
        ("下滚１屏，谢谢！", Down),
        ("請幫我向上滾動一頁。", Up),
        ("請往下滾動 １ 頁。", Down),
        ("scroll down one page", Down),
        ("PLEASE, Scroll  up  a  page.", Up),
        ("Scroll up, one screen!", Up),
        ("Scroll down by 1 page, please.", Down),
        ("scroll one page up", Up),
        ("scroll a screen down. Thanks!", Down),
    ] {
        assert_eq!(prefix(text), Some(direction), "{text}");
        assert_eq!(reconcile(text, direction), Done, "{text}");
        assert_eq!(reconcile(text, opposite(direction)), Cancel, "{text}");
    }
}

#[test]
fn keep_the_complete_read_request_without_the_scroll_or_connector() {
    for (text, direction, read) in [
        ("请向下滚动一屏然后告诉我页码", Down, "告诉我页码"),
        ("向下滚一屏，告诉我当前页码。", Down, "告诉我当前页码"),
        ("向上滚动一屏。然后，读出标题！", Up, "读出标题"),
        (
            "向上滚动一屏；然后告诉我，当前页面标题，谢谢。",
            Up,
            "告诉我，当前页面标题，谢谢",
        ),
        ("往下滚一屏并读出本页的页码", Down, "读出本页的页码"),
        (
            "先往下滚动一屏，再请只告诉我这页的标题和页码。",
            Down,
            "请只告诉我这页的标题和页码",
        ),
        (
            "请往上滚一屏后用语音告诉我屏幕上的页码",
            Up,
            "用语音告诉我屏幕上的页码",
        ),
        ("請向下滾動一屏，然後告訴我頁碼。", Down, "告訴我頁碼"),
        (
            "请 向 下 滚 动 一 屏，然 后，告 诉 我 页 码。",
            Down,
            "告 诉 我 页 码",
        ),
        (
            "Scroll down one page, then tell me the page number.",
            Down,
            "tell me the page number",
        ),
        (
            "Scroll one page up. Then, Please read the current page title!",
            Up,
            "Please read the current page title",
        ),
        (
            "scroll down 1 page and then read out the page number and title",
            Down,
            "read out the page number and title",
        ),
        ("scroll up a screen，告诉我页码。", Up, "告诉我页码"),
        (
            "Scroll down one page; then please, tell me the title and the page number.",
            Down,
            "please, tell me the title and the page number",
        ),
        (
            "Scroll up one page. Read the title, please.",
            Up,
            "Read the title, please",
        ),
        (
            "向下滚动一屏。Then tell me the title.",
            Down,
            "tell me the title",
        ),
    ] {
        assert_eq!(prefix(text), Some(direction), "{text}");
        assert_eq!(reconcile(text, direction), Read(read.into()), "{text}");
        assert_eq!(reconcile(text, opposite(direction)), Cancel, "{text}");
        // Even if routed through the same admission function, no read can
        // serve as a fresh scroll or as confirmation of the original one.
        rejected(read);
    }
}

#[test]
fn direction_amount_verb_and_word_boundaries_are_mandatory() {
    for text in [
        "",
        "请",
        "向下",
        "向下滚",
        "向下滚动一",
        "滚动一屏",
        "向上一屏",
        "往下翻一页",
        "向下滑一屏",
        "按下翻页键",
        "按Page Down",
        "向下滚动一下",
        "向下滚动半屏",
        "向下滚动一屏半",
        "向下滚动一屏幕",
        "向下滚动两屏",
        "向下滚动11屏",
        "向下滚动一平",
        "向下滚动一瓶",
        "向下滚动一频",
        "向下滚动已屏",
        "向上滚动一屏左右",
        "up",
        "page down",
        "down one page",
        "scroll",
        "scroll down",
        "scroll up one",
        "scroll one page",
        "scroll down page",
        "scroll down a bit",
        "scroll down once",
        "scroll 2 pages down",
        "scroll down one and a half pages",
        "scroll down one pages",
        "scrolldown one page",
        "scroll downside one page",
        "scroll up onepage",
        "scroll up 1page",
        "scroll down one pageand tell me the title",
        "scroll one page update",
        "scroll down one page then tellme the page number",
        "scroll up one page. Wait.",
        "scroll up one page then read the title and the page number and send it",
    ] {
        rejected(text);
    }
}

#[test]
fn never_promote_questions_quotations_conditions_or_uncertain_speech() {
    for text in [
        "别向下滚动一屏",
        "请先不要向下滚动一屏",
        "我说的是向下滚动一屏",
        "输入向下滚动一屏",
        "请问向下滚动一屏",
        "可以向下滚动一屏吗",
        "向下滚动一屏？",
        "向下滚动一屏然后告诉我页码？",
        "向下滚动一屏会发生什么",
        "如果可以请向下滚动一屏",
        "向下滚动一屏的话",
        "“向下滚动一屏”",
        "「请向上滚动一屏」",
        "请：向下滚动一屏",
        "向下滚动一屏：告诉我页码",
        "嗯，可能向下滚动一屏",
        "没听清，向下滚动一屏",
        "向下滚动一屏，大概吧",
        "向下滚动一屏[低置信度]",
        "Do not scroll down one page",
        "could you scroll up one page",
        "scroll down one page?",
        "scroll down one page if you can",
        "If possible, scroll up one page",
        "Maybe scroll down one page",
        "type: scroll up one page",
        "'scroll down one page'",
        "scroll up one page: read the title",
        "scroll down one page, I think",
        "scroll down one page [inaudible]",
    ] {
        rejected(text);
    }
}

#[test]
fn unsafe_suffix_invalidates_both_bare_scroll_and_otherwise_valid_read() {
    for head in [
        "请向下滚动一屏",
        "向上滚动一屏然后告诉我页码",
        "scroll down one page",
        "scroll up one page, then read the title",
    ] {
        for tail in [
            "，不",
            "，等等",
            "算了",
            "不要动",
            "不对，改成向上",
            "，如果可以",
            "，先停一下",
            "然后向上滚动一屏",
            "然后再往下滚一屏",
            "再来一次",
            "共三次",
            "或向上",
            "到底",
            "。点击保存",
            "，点",
            "然后输入",
            "再打开链接",
            "并按下 ⌘+V",
            "，粘贴",
            "，确认提交",
            "然后告诉我密码",
            "，读出验证码",
            "和银行卡号",
            "请读出所有隐私信息",
            "然后告诉我页码并删除",
            "，然后告诉我标题。再发送",
            "，然后读出页面所有内容",
            "，然后",
            "，然后告诉我",
            "，",
            " ...",
            "!!",
            "?",
            " no",
            " wait",
            " actually stop",
            " unless I say so",
            " or up",
            " twice",
            " and again",
            " and scroll down one page",
            " and press Command+C",
            " then click",
            " then type hello",
            " then tell me the account passcode",
            " and my PIN",
            ". Read the page number and submit",
            " then tell me the title if possible",
            ". Please",
            "，谢谢，再向下滚一屏",
            ", thanks, tap save",
            "；然后告诉我页码，谢谢。点击下一页",
            " and",
            " and then read",
            " then tell me",
            ": read the page number",
            "\0",
            "\nclick",
            "\u{200b}",
            "\u{202e}",
            "\u{2028}",
            "\u{2029}",
            "\u{feff}",
        ] {
            rejected(&format!("{head}{tail}"));
        }
    }
}

#[test]
fn asr_replacements_never_borrow_missing_words_or_replay_the_action() {
    let partial = "请向下滚动一屏";
    for (index, _) in partial.char_indices() {
        rejected(&partial[..index]);
    }
    let performed = prefix(partial).unwrap();
    for text in [
        "请向下滚动一屏然",
        "请向下滚动一屏然后",
        "请向下滚动一屏然后告诉我页",
        "然后告诉我页码",
        "告诉我页码",
        "向下滚动",
        "",
        "请向下滚动一屏，请向下滚动一屏",
    ] {
        assert_eq!(reconcile(text, performed), Cancel, "{text}");
    }
    assert_eq!(reconcile("请向上滚动一屏", performed), Cancel);
    assert_eq!(
        reconcile("往下滚动 1 屏。然后，告诉我页码。", performed),
        Read("告诉我页码".into())
    );
    assert_eq!(
        reconcile("请向下滚动一屏，然后告诉我页码，算了", performed),
        Cancel
    );
}

#[test]
fn no_truncation_or_blind_punctuation_removal() {
    for text in [
        "请向上滚动一屏然后告诉我页码",
        "scroll down one page then read the title",
    ] {
        for (index, _) in text
            .char_indices()
            .chain(std::iter::once((text.len(), ' ')))
        {
            for insert in [
                "？", ":", "：", "”", "不", "别", "点击", " unless ", " stop ", "💬", "\u{200d}",
            ] {
                rejected(&format!("{}{insert}{}", &text[..index], &text[index..]));
            }
        }
        rejected(&format!("{text}{}", " ".repeat(300)));
        rejected(&format!("{text}{}，点保存", " ".repeat(8192)));
    }
}

#[test]
fn partial_words_after_a_scroll_never_become_a_shorter_read_or_done() {
    for (head, tail, read) in [
        ("往下滚一屏", "，然后告诉我页码", "告诉我页码"),
        ("向上滚动一屏", "并只读出当前的标题", "只读出当前的标题"),
        (
            "scroll down one page",
            ", then tell me the page number",
            "tell me the page number",
        ),
        (
            "scroll one page up",
            " and read the title",
            "read the title",
        ),
    ] {
        let performed = prefix(head).unwrap();
        for (index, _) in tail.char_indices() {
            let fragment = &tail[..index];
            if !fragment.trim().is_empty() {
                rejected(&format!("{head}{fragment}"));
            }
        }
        let text = format!("{head}{tail}");
        assert_eq!(reconcile(&text, performed), Read(read.into()));
        rejected(&format!("{text}，改成输入标题"));
    }
}

#[test]
fn no_second_scroll_even_when_each_command_is_valid_on_its_own() {
    let commands = [
        "向下滚动一屏",
        "往上滚一屏",
        "scroll up a page",
        "scroll one screen down",
    ];
    for head in commands {
        for join in ["", "，", "。", "；", " 再", "然后", " and ", ". Then, "] {
            for second in commands {
                rejected(&format!("{head}{join}{second}"));
            }
        }
    }
}
