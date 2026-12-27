//! Conversation references are separate from the active task. Never treat
//! old answers, earlier approvals or text in a screenshot as authority.

fn any(text: &str, snippets: &[&str]) -> bool {
    snippets.iter().any(|s| text.contains(s))
}

/// Input provenance is independent of the pending request. A typed command
/// can arrive while the last dictation result is still in flight.
pub(super) enum InputSource {
    Typed,
    Spoken { confidence: Option<f64> },
}

pub(crate) fn pause_request(text: &str) -> bool {
    matches!(
        text.trim()
            .trim_end_matches(['。', '！', '!', '.', '，', ','])
            .trim()
            .to_ascii_lowercase()
            .as_str(),
        "暂停"
            | "暫停"
            | "先暂停"
            | "暂停一下"
            | "暂停操作"
            | "暂停任务"
            | "先暂停一下"
            | "pause"
            | "pause task"
            | "pause the task"
            | "please pause"
    )
}

pub(super) fn unclear_reply(text: &str) -> &'static str {
    if text.is_ascii() {
        "Stopped. I didn't catch that. Please repeat the instruction."
    } else {
        "已停手。没听清新指令，请再说一次。"
    }
}

/// A bare fragment does not tell us what to change in the old task. Be
/// stricter with short, uncertain Mandarin dictation, but keep concrete
/// references and edits usable. This never authorizes an action.
fn unclear_interruption(words: &str, command: &str, confidence: Option<f64>) -> bool {
    let short = if words.is_ascii() {
        words.split_whitespace().count() <= 3
    } else {
        // A brief interruption can gain several spurious syllables during
        // recognition. Leave longer corrections with names and clauses alone.
        words.chars().filter(|c| c.is_alphanumeric()).count() <= 8
    };
    if !short {
        return false;
    }
    if confidence.is_some_and(|score| score < 0.45) {
        return true;
    }
    if !words
        .chars()
        .any(|c| ('\u{4e00}'..='\u{9fff}').contains(&c))
    {
        return false;
    }
    // A dropped word can turn "停止操作" into "操作". "助手" and
    // "住手" sound alike. Never resume on these fragments without a target.
    if matches!(
        command,
        "是否"
            | "询问一下"
            | "詢問一下"
            | "其实会操作"
            | "操作"
            | "助手"
            | "手"
            | "行一下"
            | "平下"
            | "给问一下"
            | "因为"
            | "因為"
            | "停不下来"
            | "停不下來"
            | "丢一下"
            | "丟一下"
    ) {
        return true;
    }
    // Use the score for an open-ended name. A veto with no clear object
    // must not be handed back to the model as a reason to keep working.
    let veto = command.starts_with(['别', '別']);
    if !veto && confidence.is_none_or(|score| score >= 0.8) {
        return false;
    }
    let concrete = follow_up(command)
        || super::resume_request(command)
        || command.starts_with(['第', '左', '右'])
        || explicit_action_request(command)
        || [
            "点",
            "點",
            "输入",
            "輸入",
            "打開",
            "打开",
            "勾选",
            "勾選",
            "选择",
            "選擇",
            "换到",
            "換到",
            "移到",
            "往上",
            "往下",
            "改一下",
            "别选",
            "別選",
            "不要选",
            "不要選",
            "保存",
            "取消",
        ]
        .iter()
        .any(|verb| command.starts_with(verb))
        || command.ends_with(['色', '吗', '嗎', '呢'])
        || matches!(
            command,
            "是" | "是的"
                | "好"
                | "好的"
                | "可以"
                | "不是"
                | "不要停止"
                | "不要停"
                | "大一点"
                | "小一点"
                | "再大一点"
                | "再小一点"
        );
    !concrete
}

impl InputSource {
    pub(super) fn stop_reply(&self, text: &str, active: bool) -> Option<&'static str> {
        let stopped = if text.is_ascii() {
            "Stopped."
        } else {
            "已停手。"
        };
        if super::stop_request(text) {
            return Some(stopped);
        }
        let Self::Spoken { confidence } = self else {
            return None;
        };
        let words = text
            .trim_end_matches(['。', '！', '!', '.', '？', '?', '，', ','])
            .trim();
        // Speech can add whitespace between Mandarin syllables. Never look
        // for a stop as a substring of a quoted, negated or longer request.
        let normalized = if words.is_ascii() {
            words.to_ascii_lowercase()
        } else {
            words.split_whitespace().collect()
        };
        let words = normalized.as_str();
        let polite = words.strip_prefix(['请', '請']).unwrap_or(words);
        let command = polite.strip_prefix('先').unwrap_or(polite);
        if super::stop_request(command)
            || matches!(
                command,
                "停守"
                    | "听手"
                    | "听一下"
                    | "聽一下"
                    | "听下来"
                    | "聽下來"
                    | "停止执行"
                    | "停止執行"
                    | "停止任务"
                    | "停止任務"
                    | "停一停"
                    | "别点了"
                    | "别再点了"
                    | "别动"
                    | "住手"
                    | "别再操作了"
                    | "stop it"
                    | "stop working"
                    | "stop the task"
                    | "please stop now"
            )
        {
            return Some(stopped);
        }
        if !active {
            return None;
        }
        if matches!(
            command,
            "等一下"
                | "等一等"
                | "等会"
                | "等会儿"
                | "等等"
                | "让我想想"
                | "算了"
                | "不做了"
                | "打住"
                | "停不了"
                | "hold on"
                | "wait"
        ) {
            return Some(stopped);
        }
        unclear_interruption(words, command, *confidence).then(|| unclear_reply(text))
    }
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

// In "帮我点击保存，然后只告诉我结果", 只 limits the report, not the
// preceding explicit delegation. Keep ambiguous or qualified requests read-only.
fn explanation_only(text: &str) -> bool {
    let phrases = ["只告诉", "只要告诉"];
    if !any(text, &phrases) {
        return false;
    }
    let Some((task, report)) = text.split_once("然后") else {
        return true;
    };
    if any(task, &phrases) || !explicit_action_request(text) || !explicit_action_request(task) {
        return true;
    }
    let report = report.trim().trim_end_matches(['。', '.', '!', '！']);
    let Some(result) = report
        .strip_prefix("只告诉我")
        .or_else(|| report.strip_prefix("只要告诉我"))
    else {
        return true;
    };
    let result = result
        .strip_prefix("屏幕上的")
        .or_else(|| result.strip_prefix("页面上的"))
        .unwrap_or(result);
    !matches!(
        result,
        "结果" | "最终结果" | "状态" | "回执" | "编号" | "号码" | "回执号" | "回执号码" | "代号"
    )
}

// Match whole read-only clauses. An identifier mentioned in a request to
// click, submit or report a result is not enough, even in teaching mode.
pub(super) fn identifier_question(goal: &str) -> bool {
    let mut asked = false;
    for clause in goal.split(['，', ',', '。', '.', '？', '?', '\n']) {
        let clause = clause.trim().trim_start_matches('请');
        if matches!(
            clause,
            "" | "不要点击"
                | "不要点"
                | "不要操作"
                | "不要做其他事"
                | "禁止任何操作"
                | "只用文字答复"
                | "只用文字回答"
        ) {
            continue;
        }
        let Some(target) = [
            "只读出",
            "只读",
            "只告诉我",
            "只回答",
            "只回复",
            "只用文字回答",
            "只答",
        ]
        .into_iter()
        .find_map(|prefix| clause.strip_prefix(prefix)) else {
            return false;
        };
        let field = target.trim_start_matches("这张").trim_start_matches("当前");
        let field = ["屏幕", "页面", "截图", "图片", "新图", "图"]
            .into_iter()
            .find_map(|place| field.strip_prefix(place))
            .unwrap_or(field)
            .trim_start_matches(['上', '中'])
            .trim_start_matches("显示")
            .trim_start_matches('的');
        if !matches!(
            field,
            "代号" | "编号" | "单号" | "工单代号" | "工单号" | "工单编号" | "回执号" | "回执号码"
        ) {
            return false;
        }
        asked = true;
    }
    asked
}

pub(super) fn guidance(text: &str) -> bool {
    let lower = text.to_ascii_lowercase().replace('’', "'");
    let request = text.strip_prefix('请').unwrap_or(text);
    question(&lower)
        || identifier_question(text)
        || request.starts_with("只用文字答复")
        || request.starts_with("只用文字回答")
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
                "禁止任何操作",
                "不要做任何操作",
                "不要进行任何操作",
                "不要实际操作",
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
        || any(text, &["教我", "只教", "先别动", "先别操作"])
        || explanation_only(text)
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

// A request to wait for permission applies even if this is the first message.
pub(super) fn action_on_hold(text: &str) -> bool {
    any(
        text,
        &[
            "等我确认",
            "等我同意",
            "等我批准",
            "等我允许",
            "等我说",
            "先问我",
            "先征得",
            "确认才",
            "批准才",
            "同意才",
            "不要帮我",
            "别帮我",
            "不用帮我",
            "先别改",
            "先别点",
        ],
    ) || text
        .rsplit_once('再')
        .is_some_and(|(before, _)| any(before, &["确认", "同意", "批准", "允许", "等我"]))
        || any(
            &text.to_ascii_lowercase().replace('’', "'"),
            &[
                "wait for my confirmation",
                "wait for my approval",
                "wait for me to",
                "until i ",
                "after i confirm",
                "ask me first",
                "only with my permission",
                "don't modify",
                "do not modify",
            ],
        )
}

// Require a direct delegation before leaving guidance. Reject qualifications
// anywhere in the request before looking for a direct, leading instruction.
pub(super) fn explicit_action_request(text: &str) -> bool {
    let lower = text.trim().to_ascii_lowercase().replace('’', "'");
    if lower.contains(['不', '别', '勿', '没', '再', '等', '若'])
        || any(
            &lower,
            &[
                "禁止",
                "暂缓",
                "稍后",
                "如果",
                "之前",
                "以后",
                "先问",
                "除非",
                "才能",
                "才可以",
            ],
        )
        || lower
            .split(|c: char| !c.is_ascii_alphabetic() && c != '\'')
            .any(|word| {
                matches!(
                    word,
                    "no" | "not"
                        | "never"
                        | "don't"
                        | "wait"
                        | "later"
                        | "unless"
                        | "until"
                        | "if"
                        | "when"
                        | "once"
                        | "before"
                        | "after"
                        | "without"
                        | "hold"
                        | "ask"
                )
            })
    {
        return false;
    }
    // A time word alone (e.g. 现在按钮是灰色的) is not delegation. Consume
    // leading request words only, never action verbs inside quoted labels.
    let mut cmd = lower.as_str();
    let mut delegated = false;
    while let Some(prefix) = [
        "现在可以",
        "现在",
        "请你",
        "请",
        "麻烦你",
        "麻烦",
        "你能",
        "你可以",
        "能否",
        "可以",
        "能",
        "你来",
        "你帮我",
        "你替我",
        "你直接",
        "直接",
        "帮我",
        "替我",
        "代我",
        "马上",
        "now ",
        "can you ",
        "could you ",
        "would you ",
        "please ",
    ]
    .into_iter()
    .find(|p| cmd.starts_with(p))
    {
        delegated |= !matches!(
            prefix,
            "现在" | "你能" | "你可以" | "能否" | "可以" | "能" | "now "
        );
        cmd = cmd[prefix.len()..].trim_start_matches([' ', '，', ',']);
    }
    if cmd.starts_with("按钮") || cmd.starts_with("选项") {
        return false;
    }
    if let Some(target) = cmd.strip_prefix('把') {
        let clause = target.split(['，', ',', '。']).next().unwrap_or_default();
        return delegated
            && (any(clause, &["移到", "改成", "拖到"])
                || ["点一下", "选中", "打开", "关闭", "勾选"]
                    .iter()
                    .any(|verb| clause.ends_with(verb)));
    }
    let verbs = [
        "点", "打开", "开启", "关闭", "关掉", "选", "勾选", "改", "修改", "移动", "拖", "操作",
        "执行", "按", "填写", "输入", "保存",
    ];
    let english = [
        "click", "open", "close", "select", "check", "press", "move", "drag", "edit", "change",
        "type", "save",
    ];
    (delegated && verbs.iter().any(|verb| cmd.starts_with(verb)))
        || cmd
            .split_whitespace()
            .next()
            .is_some_and(|verb| english.contains(&verb))
}

pub(crate) fn follow_up(text: &str) -> bool {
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
            "还有呢"
                | "这一步呢"
                | "这里呢"
                | "下一个"
                | "能帮我打开吗"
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

// Used only to choose what to evict from older, non-sensitive corrections.
// This is not a permission check. A more recent correction always takes priority.
pub(super) fn constraint(text: &str) -> bool {
    any(
        text,
        &[
            "不要",
            "不能",
            "禁止",
            "不许",
            "不得",
            "不准",
            "别",
            "只",
            "必须",
            "务必",
            "保留",
            "保持",
            "避免",
            "最多",
            "至少",
            "不超过",
            "始终",
            "仅限",
            "限制",
        ],
    ) || text
        .to_ascii_lowercase()
        .replace('’', "'")
        .split(|c: char| !c.is_ascii_alphabetic() && c != '\'')
        .any(|word| {
            matches!(
                word,
                "not"
                    | "no"
                    | "never"
                    | "don't"
                    | "only"
                    | "must"
                    | "keep"
                    | "preserve"
                    | "avoid"
                    | "without"
                    | "always"
                    | "limit"
            )
        })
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

// A closing offer to check the result or a note about pointing out a
// location conveys no approval. Only match these complete endings.
fn before_check_offer(answer: &str) -> Option<&str> {
    let end = answer.trim_end().trim_end_matches(['。', '！', '.', '!']);
    if let Some(prefix) = end
        .strip_suffix("帮你确认")
        .or_else(|| end.strip_suffix("帮您确认"))
    {
        return Some(prefix);
    }
    // A location reminder may end with a separate "do not click" clause.
    // Never discard arbitrary trailing text or treat it as consent.
    let location = match end.rsplit_once(['，', ',', '。']) {
        Some((before, after)) if matches!(after.trim(), "不要点击" | "请勿点击" | "请不要点击") => {
            before.trim_end()
        }
        _ => end,
    };
    let prefix = location
        .strip_suffix("确认位置")
        .or_else(|| location.strip_suffix("确认按钮位置"))?;
    ["仅供", "仅供你", "仅供您", "请", "请您", "请先", "请您先"]
        .into_iter()
        .find_map(|intro| prefix.strip_suffix(intro))
}

// Some teaching replies ask the user to check and click for themselves.
// Retain only the user's subject. Screen both sides of the matched 确认
// so another confirmation or sensitive material still vetoes the reference.
pub(super) fn subject_only(answer: &str) -> bool {
    if let Some(prefix) = before_check_offer(answer) {
        return !private(prefix);
    }
    let Some((prefix, suffix)) = answer.split_once("确认") else {
        return false;
    };
    let Some(next) = suffix
        .strip_prefix("无误")
        .unwrap_or(suffix)
        .strip_prefix('后')
    else {
        return false;
    };
    let next = next.strip_prefix('再').unwrap_or(next);
    ["请", "请您", "请先", "请您先"]
        .iter()
        .any(|s| prefix.ends_with(s))
        && (next.starts_with("自行点击") || next.starts_with("手动点击"))
        && !private(prefix)
        && !private(suffix)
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
