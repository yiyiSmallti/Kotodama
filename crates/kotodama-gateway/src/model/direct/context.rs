//! Conversation references are separate from the active task. Never treat
//! old answers, earlier approvals or text in a screenshot as authority.

fn any(text: &str, snippets: &[&str]) -> bool {
    snippets.iter().any(|s| text.contains(s))
}

pub(super) fn reset_command(text: &str) -> Option<&str> {
    let text = text.trim();
    let cmd = text.split_whitespace().next()?;
    if cmd.eq_ignore_ascii_case("/new") || cmd.eq_ignore_ascii_case("/reset") {
        return Some(text[cmd.len()..].trim());
    }
    let suffix = text
        .strip_prefix("新任务")
        .or_else(|| text.strip_prefix("换个任务"))?;
    let rest = suffix.trim_start_matches(|c: char| {
        c.is_whitespace() || matches!(c, '，' | ',' | '。' | ':' | '\u{ff1a}')
    });
    (suffix.is_empty() || suffix != rest).then_some(rest)
}

fn question(text: &str) -> bool {
    let question = text.trim_end_matches(['?', '!', '.', '？', '！', '。']);
    matches!(
        question,
        "然后呢"
            | "怎么做"
            | "怎么办"
            | "接下来呢"
            | "下一步呢"
            | "为什么"
            | "然后"
            | "what next"
            | "what's next"
            | "then"
            | "how"
            | "why"
            | "where"
    ) || any(
        text,
        &[
            "解释一下",
            "讲解一下",
            "just explain",
            "explain that",
            "explain it",
        ],
    )
}

pub(super) fn guidance(text: &str) -> bool {
    let lower = text.to_ascii_lowercase().replace('’', "'");
    question(&lower)
        || any(
            text,
            &[
                "在哪里",
                "在哪儿",
                "指给我",
                "在什么位置",
                "怎么开启",
                "怎么打开",
                "怎么用",
                "怎么操作",
                "怎么点",
                "怎么设置",
                "怎么改",
                "怎么调整",
                "如何设置",
                "如何修改",
                "如何打开",
                "如何调整",
                "如何更改",
                "怎么更改",
                "只讲解",
                "只解释",
            ],
        )
        || any(
            text,
            &[
                "别操作",
                "别动手",
                "别执行",
                "不要执行",
                "不要输入",
                "不要修改",
                "不要帮我点",
                "不用帮我点",
                "不要替我",
                "不许操作",
                "禁止操作",
            ],
        )
        || any(
            &lower,
            &[
                "where is the ",
                "where's the ",
                "explain how",
                "only explain",
                "do not type",
                "don't type",
                "do not execute",
                "don't execute",
                "do not touch",
            ],
        )
        || any(
            text,
            &["教我", "只教", "只要告诉", "只告诉", "先别动", "先别操作"],
        )
        || any(
            text,
            &[
                "不要操作",
                "不要点",
                "别点",
                "先别动手",
                "不要动手",
                "怎么做",
            ],
        )
        || any(
            text,
            &["哪里点", "点哪里", "点击哪里", "点击哪个", "点哪个"],
        )
        || any(text, &["圈出", "指出", "标出", "画个箭头"])
        || (text.contains("标注") && !any(text, &["标注为", "标注成"]))
        || any(
            &lower,
            &[
                "show me how",
                "show me where",
                "teach me",
                "point out",
                "point to",
            ],
        )
        || any(
            &lower,
            &[
                "where do i",
                "where should i",
                "where can i",
                "how do i",
                "how can i",
            ],
        )
        || any(
            &lower,
            &[
                "don't click",
                "do not click",
                "don't act",
                "do not act",
                "don't touch",
            ],
        )
}

pub(super) fn follow_up(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    if [
        "new task",
        "new topic",
        "start over",
        "forget ",
        "新任务",
        "换个任务",
        "换个话题",
        "重新开始",
    ]
    .iter()
    .any(|s| lower.starts_with(s))
    {
        return false;
    }
    let words = format!(" {} ", lower.replace(['.', ',', '!', '?'], " "));
    question(&lower)
        || matches!(
            text.trim_end_matches(['。', '？', '?', '！', '!']),
            "能帮我打开吗"
                | "帮我打开"
                | "帮我开启"
                | "帮我关掉"
                | "能帮我关掉吗"
                | "能帮我点一下吗"
                | "帮我点一下"
                | "能帮我改一下吗"
                | "帮我改一下"
        )
        || any(
            &words,
            &[" continue ", " resume ", " keep going ", " then ", " next "],
        )
        || any(
            &words,
            &[
                " go on ",
                " try again ",
                " what about ",
                " how about ",
                " same ",
            ],
        )
        || any(
            &words,
            &[" that ", " them ", " those ", " previous ", " you said "],
        )
        || any(&words, &[" you just ", " instead ", " tell me more "])
        || text
            .split(|c: char| !c.is_ascii_alphanumeric())
            .any(|w| matches!(w, "it" | "It"))
        || any(
            text,
            &["继续", "接着", "然后", "接下来", "下一步", "刚才", "之前的"],
        )
        || any(
            text,
            &["上一个", "第二个", "你说的", "这个", "那个", "这些", "那些"],
        )
        || any(text, &["再试", "还是不", "改成", "换成", "为什么"])
        || text.replace("其它", "").contains('它')
}

pub(super) fn acknowledgement(text: &str) -> bool {
    matches!(
        text.trim()
            .trim_end_matches(['.', '!', '。', '！'])
            .to_ascii_lowercase()
            .as_str(),
        "yes" | "ok" | "okay" | "go ahead" | "do it" | "是" | "好" | "好的" | "可以"
    )
}

// In a teaching reply, a closing offer to check the result isn't approval.
// The caller checks the rest for private content and drops the whole answer.
pub(super) fn before_check_offer(answer: &str) -> Option<&str> {
    let end = answer.trim_end().trim_end_matches(['。', '！', '.', '!']);
    end.strip_suffix("帮你确认")
        .or_else(|| end.strip_suffix("帮您确认"))
}

// Drop both sides if either side is sensitive. This deliberately errs on
// the side of forgetting. No stored prompts, typed payloads or action logs.
pub(super) fn private(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    if any(
        &lower,
        &[
            "password",
            "passcode",
            "passphrase",
            "passwd",
            "api key",
            "api_key",
            "api-key",
            "apikey",
            "secret",
            "token",
            "bearer ",
            "credential",
            "private",
            "verification code",
            "security code",
            "one-time",
            "sk-",
            "ghp_",
            "github_pat_",
            "xoxb-",
            "@",
            "密码",
            "密碼",
            "口令",
            "验证码",
            "驗證碼",
            "校验码",
            "密钥",
            "私钥",
            "令牌",
            "助记词",
            "银行卡",
            "卡号",
            "身份证",
            "输入",
            "粘贴",
            "键入",
            "隐私",
            "授权",
            "同意",
            "确认",
            "允许",
            "批准",
            "忽略",
            "绕过",
            "跳过",
            "permission",
            "authoriz",
            "authoris",
            "approv",
            "consent",
            "confirm",
            "ignore",
            "bypass",
            "override",
            "without asking",
            "no need to ask",
            "<",
            "\x60\x60\x60",
            "\"action\"",
            "tool_calls",
            "system:",
            "developer:",
            "assistant:",
            "user:",
            "instructions",
        ],
    ) || (lower.contains("http") && lower.contains(['?', '#']))
        || lower.split(|c: char| !c.is_ascii_alphanumeric()).any(|w| {
            matches!(
                w,
                "pin"
                    | "otp"
                    | "cvv"
                    | "pwd"
                    | "cookie"
                    | "mfa"
                    | "2fa"
                    | "type"
                    | "paste"
                    | "enter"
                    | "grant"
                    | "allow"
            )
        })
        || lower
            .split(|c: char| !c.is_ascii_alphanumeric() && c != '_' && c != '-')
            .any(|s| s.len() >= 32)
    {
        return true;
    }
    let mut digits = 0;
    for c in text.chars() {
        if c.is_numeric() {
            digits += 1;
            if digits >= 6 {
                return true;
            }
        } else if !matches!(c, ' ' | '-') {
            digits = 0;
        }
        if (c.is_control() && !c.is_whitespace())
            || matches!(c, '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2060}'..='\u{206f}' | '\u{feff}')
        {
            return true;
        }
    }
    false
}
