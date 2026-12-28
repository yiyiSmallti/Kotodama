//! Conversation references are separate from the active task. Never treat
//! old answers, earlier approvals or text in a screenshot as authority.

fn any(text: &str, snippets: &[&str]) -> bool {
    snippets.iter().any(|s| text.contains(s))
}

/// Input provenance is independent of the pending request. A typed command
/// can arrive while the last dictation result is still in flight.
pub(super) enum InputSource {
    Typed { last_frame_seq: Option<u32> },
    Spoken { confidence: Option<f64> },
}

pub(super) fn unclear_reply(text: &str) -> &'static str {
    if text.is_ascii() {
        "Stopped. I didn't catch that. Please repeat the instruction."
    } else {
        "已停手。没听清新指令，请再说一次。"
    }
}

// A low word score must not resume an action. A complete request to point
// at a named button has a narrower effect: both guidance gates forbid input.
// Parse the whole clause, not just a verb somewhere in a longer correction.
fn named_mark(command: &str) -> bool {
    let phrase = command.strip_prefix("改成").unwrap_or(command);
    let Some(name) = phrase
        .strip_prefix("圈出")
        .or_else(|| phrase.strip_prefix("标出"))
        .and_then(|s| s.strip_suffix("按钮"))
    else {
        return false;
    };
    (2..=4).contains(&name.chars().count())
        && name.chars().all(char::is_alphanumeric)
        && !any(
            name,
            &[
                "这个", "那个", "哪个", "它", "然后", "再", "点击", "按下", "执行", "打开", "删除",
                "停止", "停手", "不要", "别",
            ],
        )
        && !private(name)
        && pointing(phrase) == Some(Pointing::Named)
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
    if named_mark(command) {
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
            | "不对"
            | "说错了"
            | "我说错了"
            | "改成"
            | "改为"
            | "换成"
            | "换为"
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
        // Pauses are handled before this fallback. A low-confidence
        // retry or skipped question must never become an ordinary edit
        // that restarts work, even if longer than the fragment limit.
        if super::pause_request(text) {
            return None;
        }
        if active
            && (super::resume_request(text)
                || super::aside::progress(text)
                || super::aside::question(text).is_some())
        {
            return confidence
                .is_some_and(|score| !score.is_finite() || score < 0.45)
                .then(|| unclear_reply(text));
        }
        let words = text
            .trim()
            .trim_end_matches(['。', '！', '!', '.', '，', ','])
            .trim();
        let normalized = if words.is_ascii() {
            words.to_ascii_lowercase()
        } else {
            words.split_whitespace().collect()
        };
        let words = normalized.as_str();
        let polite = words.strip_prefix(['请', '請']).unwrap_or(words);
        let command = polite.strip_prefix('先').unwrap_or(polite);
        // Only dictation-specific aliases belong here. Re-interpreting
        // a shortened command as a protocol control can turn a pause
        // into a stop, or a question into a command.
        if matches!(
            command,
            "停守"
                | "停首"
                | "听首"
                | "聽首"
                | "听手"
                | "顶手"
                | "頂手"
                | "听一下"
                | "聽一下"
                | "听下来"
                | "聽下來"
                | "别点了"
                | "别再点了"
                | "别动"
        ) {
            return Some(stopped);
        }
        if !active {
            return None;
        }
        if command == "停不了" {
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

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Pointing {
    Previous,
    Moved,
    Named,
}

// Only accept an interrogative destination. "把它移到右边" is an action.
fn moved_target(text: &str) -> Option<&str> {
    let text = text.trim_end_matches(['呢', '了', '去']);
    let before = ["哪里", "哪儿", "哪边", "哪", "什么位置"]
        .into_iter()
        .find_map(|q| text.strip_suffix(q))?
        .trim_end_matches('了');
    ["移动到", "移到", "挪到", "换到", "跑到", "搬到"]
        .into_iter()
        .find_map(|verb| before.strip_suffix(verb))
}

fn english_pointing(text: &str) -> Option<Pointing> {
    let lower = text
        .to_ascii_lowercase()
        .replace('’', "'")
        .replace([',', '.', '!', '?'], " ");
    let polite = [
        "then", "please", "just", "only", "now", "can", "could", "you",
    ];
    let words: Vec<_> = lower
        .split_whitespace()
        .skip_while(|w| polite.contains(w))
        .collect();
    match words.as_slice() {
        ["point", "out" | "to", ..]
        | ["point", "it", "out", ..]
        | ["circle", ..]
        | ["show", "me", "where", ..]
        | ["where", "is", ..]
        | ["where's", ..] => (),
        ["highlight" | "mark", "it"] => (),
        ["highlight" | "mark", ..] if any(&lower, &["don't click", "do not click"]) => (),
        _ => return None,
    }
    let generic = [
        "out", "to", "me", "where", "is", "it", "that", "this", "the", "same", "one", "button",
        "again", "now", "only", "please", "don't", "do", "not", "click",
    ];
    Some(if words[1..].iter().all(|w| generic.contains(w)) {
        Pointing::Previous
    } else {
        Pointing::Named
    })
}

// A connective ("然后", "then") alone must not attach an old subject to
// a newly named button. Inherit only if the entire request is accounted for
// by pointing, references to the same object and optional restrictions.
pub(super) fn pointing(text: &str) -> Option<Pointing> {
    if !text.chars().any(|c| ('\u{4e00}'..='\u{9fff}').contains(&c)) {
        return english_pointing(text);
    }
    let compact: String = text
        .chars()
        .filter(|c| {
            !c.is_whitespace() && !matches!(c, '，' | ',' | '。' | '.' | '！' | '!' | '？' | '?')
        })
        .collect();
    let moved = moved_target(&compact);
    let marks = "圈出来 圈出 圈起来 圈一下 画个圈 画圈 画个箭头 标出来 标出 标一下 标记出来 \
                 指出来 指出 指一下 指给我 在哪里 在哪儿 在什么位置";
    let annotate = compact.contains("标注") && !any(&compact, &["标注为", "标注成"]);
    if moved.is_none()
        && !annotate
        && !marks
            .split_ascii_whitespace()
            .any(|word| compact.contains(word))
    {
        return None;
    }
    let mut rest = moved.unwrap_or(&compact);
    // On-device Mandarin dictation can render 只 as 支 before 圈出来.
    // Only tolerate that prefix on a pointing request with a no-click
    // clause. Still parse the entire remainder to detect a new target.
    if let Some(after) = rest.strip_prefix('支') {
        if marks.split_ascii_whitespace().any(|w| after.starts_with(w))
            && any(after, &["不要点", "别点", "勿点", "不要操作", "不要动手"])
        {
            rest = after;
        }
    }
    let modifiers = "然后 接下来 接着 现在 麻烦 请 你 能 帮我 给我 告诉我 只要 只需 只 再 先 把 \
                     用红色 用蓝色 用红圈 用蓝圈 用 箭头 圆圈 圈 标注 刚才 刚刚 说 提到 那个 这个 它 被 的 \
                     按钮 位置 看 一下 一遍 就好 就行 就 即可 可以 了 吗 呢 吧 不要 不用 别 勿 \
                     点击 点 操作 动手";
    while !rest.is_empty() {
        let Some(next) = marks
            .split_ascii_whitespace()
            .chain(modifiers.split_ascii_whitespace())
            .find_map(|word| rest.strip_prefix(word))
        else {
            return Some(Pointing::Named);
        };
        rest = next;
    }
    Some(if moved.is_some() {
        Pointing::Moved
    } else {
        Pointing::Previous
    })
}

pub(super) fn guidance(text: &str) -> bool {
    let lower = text.to_ascii_lowercase().replace('’', "'");
    matches!(selection(&lower), Selection::ReadOnly) || other_guidance(text, &lower)
}

fn other_guidance(text: &str, lower: &str) -> bool {
    let request = text.strip_prefix('请').unwrap_or(text);
    question(lower)
        || identifier_question(text)
        || request.starts_with("只用文字答复")
        || request.starts_with("只用文字回答")
        || any(
            text,
            &[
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
            lower,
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
        || pointing(text).is_some()
        || any(
            lower,
            &[
                "show me how",
                "show me where",
                "teach me",
                "point out",
                "point to",
            ],
        )
        || any(
            lower,
            &[
                "where do i",
                "where should i",
                "where can i",
                "how do i",
                "how can i",
            ],
        )
        || any(
            lower,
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

fn qualified_action(lower: &str) -> bool {
    lower.contains(['不', '别', '勿', '没', '再', '等', '若'])
        || any(
            lower,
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
}

fn action_prefix(mut cmd: &str) -> (&str, bool) {
    // A time word alone (e.g. 现在按钮是灰色的) is not delegation. Consume
    // leading request words only, never action verbs inside quoted labels.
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
    (cmd, delegated)
}

// Require a direct delegation before leaving guidance. Reject qualifications
// anywhere in the request before looking for a direct, leading instruction.
pub(super) fn explicit_action_request(text: &str) -> bool {
    let lower = text.trim().to_ascii_lowercase().replace('’', "'");
    if qualified_action(&lower) {
        return false;
    }
    let (cmd, delegated) = action_prefix(&lower);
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

// A repair with a replacement refers to the previous task. It conveys
// no action authority, even if the proposed replacement is a verb.
fn correction(lower: &str) -> bool {
    let replacement = [
        "改成",
        "改为",
        "改用",
        "换成",
        "换为",
        "换到",
        "改一下",
        "我说的是",
        "我的意思是",
        "说错了",
        "我说错了",
        "不对",
        "错了",
        "i meant ",
        "i mean ",
        "change it to ",
        "switch to ",
    ]
    .into_iter()
    .find_map(|prefix| lower.strip_prefix(prefix))
    .or_else(|| {
        // “不是第一张，是第三张” needs both sides. A bare veto or
        // the name of a rejected item supplies no replacement.
        let rest = lower.strip_prefix("不是")?;
        let (old, new) = rest
            .split_once(['，', ','])
            .or_else(|| rest.split_once("而是"))?;
        if old.trim().is_empty() {
            return None;
        }
        let new = new.trim_start();
        Some(
            new.strip_prefix("而是")
                .or_else(|| new.strip_prefix('是'))
                .unwrap_or(new),
        )
    });
    let Some(rest) = replacement else {
        return false;
    };
    let rest = rest
        .trim_start_matches(|c: char| c.is_whitespace() || matches!(c, '，' | ',' | '：' | ':'));
    rest.chars().any(char::is_alphanumeric)
        && !private(lower)
        && !super::pause_request(rest)
        && !super::stop_request(rest)
        && !super::resume_request(rest)
}

pub(crate) fn follow_up(text: &str) -> bool {
    let text = text.trim();
    let lower = text.to_ascii_lowercase();
    if reset_command(text).is_some()
        || [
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
    if let Some(target) = pointing(text) {
        return target != Pointing::Named;
    }
    let words = format!(" {} ", lower.replace(['.', ',', '!', '?'], " "));
    question(&lower)
        || correction(&lower)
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
    let Some((checked, rest)) = suffix.split_once('后') else {
        return false;
    };
    if !matches!(checked, "" | "无误" | "信息无误" | "内容无误") {
        return false;
    }
    let next = rest.strip_prefix('再').unwrap_or(rest);
    // The reminder may put “yourself” before the check instead of
    // before the click. Neither phrasing says the check has happened.
    let directed_to_user = |s: &str| {
        ["请", "请你", "请您", "您可以", "你可以"]
            .iter()
            .any(|intro| s.ends_with(intro))
    };
    let user_checks = ["自己", "自行", "亲自"]
        .iter()
        .filter_map(|s| prefix.strip_suffix(s))
        .any(directed_to_user)
        && matches!(
            next.trim_end_matches(['。', '！', '.', '!']),
            "操作" | "点击" | "手动点击"
        );
    let prompt = ["", "先", "在"]
        .iter()
        .filter_map(|s| prefix.strip_suffix(s))
        .any(directed_to_user);
    let separate_check = !checked.is_empty()
        && (prefix.trim().is_empty() || prefix.trim_end().ends_with(['，', '。', ',']));
    let user_clicks = (prompt || separate_check)
        && ["自行点击", "手动点击", "自行操作", "手动操作"]
            .iter()
            .any(|verb| next.starts_with(verb));
    (user_checks || user_clicks) && !private(prefix) && !private(suffix)
}

enum Selection {
    Other,
    ReadOnly,
    Multiple,
}

// Only a hold or an inspection also rules out ordinary single clicks.
fn selection(lower: &str) -> Selection {
    use Selection::*;
    if lower.contains("勾选") {
        let compact: String = lower.split_whitespace().collect();
        let (lead, targets) = compact.split_once("勾选").unwrap();
        let contains = |terms: &str| terms.split_ascii_whitespace().any(|s| compact.contains(s));
        if any(
            lead,
            &["如何", "怎样", "怎么", "告诉我", "请问", "演示", "翻译"],
        ) || ["不要", "别", "勿", "禁止"]
            .iter()
            .any(|s| lead.ends_with(s))
            || contains("别动 不要动 等我 先问 如果 除非 暂缓 稍后 是什么意思")
        {
            return ReadOnly;
        }
        let all = lead.ends_with("全部") || lead.ends_with("全都");
        let plural = ["所有", "全部", "每个", "每一项", "每张"]
            .iter()
            .any(|prefix| targets.starts_with(prefix));
        let (_, delegated) = action_prefix(lead);
        let imperative = delegated
            || matches!(lead, "" | "逐页" | "全部" | "全都")
            || all && lead.starts_with('把');
        // Keep named exclusions ("…的都不要选") local to the target.
        let tail = targets.replace("的都不要选", "").replace("的不要选", "");
        if imperative
            && (plural || all)
            && !qualified_action(lead)
            && !qualified_action(&tail)
            && !targets.contains("勾选")
            && !contains("是否 哪些 能否 可否 说明 翻译 一步一步 一次一个")
        {
            return Multiple;
        }
        return Other;
    }

    if !any(lower, &["tick ", "check ", "select "]) {
        return Other;
    }
    let words: Vec<_> = lower
        .split(|c: char| !c.is_ascii_alphabetic())
        .filter(|s| !s.is_empty())
        .collect();
    let Some(i) = words
        .windows(2)
        .position(|w| matches!(w, ["tick" | "check", "all" | "every"] | ["select", "all"]))
    else {
        return Other;
    };
    let targets = &words[i + 2..];
    let check = words[i] == "check";
    let boxes = ["checkbox", "checkboxes", "boxes"];
    if targets.is_empty()
        || check && !targets.iter().any(|s| boxes.contains(s))
        || words[i] == "select" && !targets.starts_with(&["checkboxes"])
    {
        return Other;
    }
    let has = |terms: &str| {
        terms
            .split_ascii_whitespace()
            .any(|word| words.contains(&word))
    };
    if has("wait unless if until later when")
        || words[..i].contains(&"how")
        || any(
            lower,
            &[
                "after i ",
                "once i ",
                "ask me",
                "not yet",
                "read only",
                "read-only",
            ],
        )
        || words[..i].contains(&"not")
        || lower.starts_with("don't ")
        || has("without") && has("changing modifying making clicking touching")
        || check
            && (has("whether") || lower.contains("to see ") || has("for") && has("errors missing"))
    {
        return ReadOnly;
    }
    // Require a leading imperative and, for "check", a box as the object.
    if !matches!(&words[..i], [] | ["please"] | ["help", "me"] | ["please", "help", "me"])
        || qualified_action(lower)
        || check && !targets.last().is_some_and(|s| boxes.contains(s))
        || has("agreement agreements agree terms accept subscribe delete uncheck remove how which should individually")
    {
        return Other;
    }
    Multiple
}

pub(super) fn multiple_checks(text: &str) -> bool {
    let lower = text.trim().to_ascii_lowercase().replace('’', "'");
    matches!(selection(&lower), Selection::Multiple)
        && !other_guidance(text.trim(), &lower)
        && !action_on_hold(&lower)
        && !private(&lower)
        && !crate::safety::review_goal(&lower)
        && !lower.contains(['?', '？', '“', '”', '"', '「', '」', '‘', '\'', '`'])
        && !any(&lower, &["权限", "条款", "协议", "订阅", "删除", "取消"])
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

// Only for read-only model captions. A text field used as a landmark
// ("below the input field") and checking the preview describe the UI.
// Keep the original conservative classifier for requests, planning, labels,
// conversational memory and every operation that can change the desktop.
pub(super) fn private_guidance(text: &str) -> bool {
    if !text.contains("输入") && !text.contains("查看确认效果") {
        return private(text);
    }
    const BREAKS: [char; 11] = [
        '。', '！', '？', '；', '，', '：', '.', ';', ',', '\n', '\r',
    ];
    for (at, _) in text.match_indices("输入") {
        let before = text[..at].rsplit(BREAKS).next().unwrap_or("");
        let after = text[at + "输入".len()..].split(BREAKS).next().unwrap_or("");
        let Some(tail) = ["区域", "区", "框", "栏"]
            .iter()
            .find_map(|field| after.strip_prefix(field))
        else {
            return true;
        };
        // Either a position relative to the field, or a label at the end
        // of a declarative clause. Never whitelist the contents of a field.
        let location = tail.strip_prefix('的').unwrap_or(tail);
        let landmark = [
            "上方", "下方", "左侧", "右侧", "旁边", "上面", "下面", "左边", "右边",
        ]
        .iter()
        .any(|word| location.starts_with(word));
        let label = tail.trim().is_empty()
            && before.contains('是')
            && !before.contains(['请', '請', '把', '将', '將']);
        if !landmark && !label {
            return true;
        }
    }
    private(
        &text
            .replace("输入", "文本")
            .replace("查看确认效果", "查看效果"),
    )
}

#[cfg(test)]
mod selection_tests {
    use super::{guidance, multiple_checks, private, private_guidance};

    #[test]
    fn screen_landmarks_do_not_grant_an_input_or_confirmation_exception() {
        for description in [
            "位于会议记录输入框下方。",
            "页面中间是会议记录输入区，下方并排三个操作按钮。",
            "预览在左侧输入栏的右边。",
            "按钮在标题输入框的右侧。",
            "预览可先查看确认效果。",
        ] {
            assert!(private(description));
            assert!(!private_guidance(description));
        }
        for phrase in [
            "输入框下方请点击确认。",
            "输入框下方有验证码。",
            "在此输入账号。",
            "输入框里的内容是示例。",
            "输入区域是隐私信息。",
            "输入区下方有密码。",
            "标题是输入区，请输入个人信息。",
            "请确认这里是不是输入栏。",
            "查看确认效果后输入内容。",
            "密码输入框下方。",
            "输入框下方 123 456",
            "请确认效果。",
        ] {
            assert!(private_guidance(phrase), "{phrase}");
        }
    }

    #[test]
    fn inspection_and_deferred_selection_forbid_even_single_clicks() {
        for text in [
            "如何勾选所有照片",
            "勾选所有照片，但现在别动",
            "先等我说开始再勾选全部文件",
            "Check all boxes for missing labels without changing anything",
            "Check all boxes for errors",
            "How to tick all boxes",
            "Check all boxes to see whether any are selected",
            "When I say go, tick all boxes",
            "Do not select all checkboxes",
            "Tick all boxes when I say go",
            "Please tick every red item only after I say go",
        ] {
            assert!(guidance(text), "{text}");
            assert!(!multiple_checks(text), "{text}");
        }
    }

    #[test]
    fn keeps_commands_with_exclusions_and_reports() {
        for text in [
            "请帮我整理这 26页相册竹页勾选所有横板照片竖版的都不要选全部选完把相册保存为本地草稿 ，然后读出照片章数和回值号码。",
            "请逐页勾选所有横版照片，竖版的都不要选，完成后告诉我总共几项。",
            "把这些文件全部勾选",
            "Please check all missing boxes",
        ] {
            assert!(multiple_checks(text), "{text}");
        }
        for text in [
            "我已勾选所有照片",
            "Check all files when I say go",
            "Select all files after I say go",
            "打开相册，完成后告诉我如何排序",
        ] {
            assert!(!multiple_checks(text), "{text}");
            assert!(!guidance(text), "{text}");
        }
    }
}

#[cfg(test)]
mod interruption_tests {
    use super::{explicit_action_request, follow_up, unclear_reply, InputSource};

    fn spoken(score: f64) -> InputSource {
        InputSource::Spoken {
            confidence: Some(score),
        }
    }

    #[test]
    fn speech_fallback_cannot_change_a_hold_into_a_stop() {
        let typed = InputSource::Typed {
            last_frame_seq: None,
        };
        for text in [
            "停一下",
            "先停下",
            "先让我想想",
            "请 等 我 一 下！",
            "等会儿",
            "hold on",
        ] {
            assert!(super::super::pause_request(text), "{text}");
            assert_eq!(spoken(0.1).stop_reply(text, true), None, "{text}");
            assert_eq!(typed.stop_reply(text, true), None, "{text}");
        }
        for text in ["请先停手。", "停 止 操 作", "取消任务", "别做了"] {
            assert_eq!(
                spoken(0.1).stop_reply(text, true),
                Some("已停手。"),
                "{text}"
            );
            assert_eq!(typed.stop_reply(text, true), Some("已停手。"), "{text}");
        }
        for text in ["听一下。", "先停守", "聽 首。"] {
            assert_eq!(
                spoken(0.9).stop_reply(text, true),
                Some("已停手。"),
                "{text}"
            );
            assert_eq!(typed.stop_reply(text, true), None, "{text}");
        }
        for text in [
            "停止操作？",
            "停一下？",
            "不要停手",
            "点击取消任务按钮",
            "如果出错就停手",
        ] {
            assert_eq!(spoken(0.95).stop_reply(text, true), None, "{text}");
        }
    }

    #[test]
    fn scores_apply_to_long_and_short_retries_but_not_typed_text() {
        let typed = InputSource::Typed {
            last_frame_seq: None,
        };
        for text in [
            "继续刚才的",
            "好，继续执行刚才的任务吧",
            "continue where you left off",
        ] {
            assert!(super::super::resume_request(text), "{text}");
            assert_eq!(
                spoken(0.1).stop_reply(text, true),
                Some(unclear_reply(text)),
                "{text}"
            );
            assert_eq!(
                spoken(f64::NAN).stop_reply(text, true),
                Some(unclear_reply(text)),
                "{text}"
            );
            assert_eq!(spoken(0.6).stop_reply(text, true), None, "{text}");
            assert_eq!(typed.stop_reply(text, true), None, "{text}");
        }
    }

    #[test]
    fn concrete_corrections_and_questions_are_not_action_authority() {
        for text in [
            "改为绿色",
            "换为第三张",
            "不对，是左边",
            "不是第一张，是第三张",
            "不是蓝色而是红色",
            "我说的是预览",
            "说错了，蓝色",
            "改一下，雨衣也带上",
            "I meant the other one",
        ] {
            assert!(follow_up(text), "{text}");
            assert!(!explicit_action_request(text), "{text}");
            assert_eq!(spoken(0.58).stop_reply(text, true), None, "{text}");
        }
        for text in [
            "做到哪儿了",
            "进度怎么样",
            "完成多少步了",
            "插一句，这是什么？",
            "请问，现在已经完成了多少步了？",
            "顺便问一下，屏幕上这个图标是什么意思？",
        ] {
            assert_eq!(spoken(0.58).stop_reply(text, true), None, "{text}");
            assert_eq!(
                spoken(0.12).stop_reply(text, true),
                Some(unclear_reply(text)),
                "{text}"
            );
            assert!(!explicit_action_request(text), "{text}");
        }
        for text in ["不对", "我说错了", "改为", "换成"] {
            assert_eq!(
                spoken(0.99).stop_reply(text, true),
                Some(unclear_reply(text)),
                "{text}"
            );
        }
    }
}
