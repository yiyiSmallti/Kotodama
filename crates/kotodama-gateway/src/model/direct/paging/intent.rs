//! Additional scope check on the user's original list instruction. Neither an
//! item quantifier alone nor a label seen on screen grants permission to page.

fn contains(text: &str, terms: &str) -> bool {
    terms
        .split_ascii_whitespace()
        .any(|term| text.contains(term))
}

pub(super) fn allows(goal: &str) -> bool {
    if goal.len() > 2048
        || goal.contains([
            '?', '？', '“', '”', '"', '「', '」', '‘', '’', '\'', '`', '\n', '\r',
        ])
    {
        return false;
    }
    let goal = goal
        .trim()
        .to_ascii_lowercase()
        .replace('頁', "页")
        .replace("勾選", "勾选");
    let words: Vec<_> = goal
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|s| !s.is_empty())
        .collect();
    // Veto constraints anywhere, including a correction in the other language.
    let veto =
        "not no never dont stop wait hold pause skip unless if until when later before after once
        without ask confirm whether how which should would could explain show only current this
        manually individually submit delete agree terms uncheck deselect except but avoid nothing
        approval permission demonstrate example instead stay just";
    if veto.split_ascii_whitespace().any(|s| words.contains(&s)) {
        return false;
    }
    let compact: String = goal.split_whitespace().collect();
    // As in grouped checks, preserve a named item exclusion. A page exclusion
    // or another negative in the same instruction is still a veto.
    let command = compact.replace("的都不要选", "").replace("的不要选", "");
    if command.contains([
        '不', '别', '勿', '若', '等', '没', '禁', '吗', '么', '待', '仅', '只', '停',
    ]) || contains(
        &compact,
        "页的都不要选 页的不要选 本页 当前页 这一页 第一页 前几页
            跳过 除了 除外 除非 如果 之前 之后再 再翻 暂缓 稍后 先问 确认 是否 能否
            如何 怎样 教我 说明 演示 翻译 问一下 一步一步 手动 自己 由我 我来 我翻
            我操作 我处理 我负责 下一步 提交 删除 协议 条款 授权 权限 取消
            翻页前 翻页按钮 翻页键 翻页功能 翻页时 翻页后 页码 无需 无须 暂时",
    ) {
        return false;
    }
    match command.split_once("勾选") {
        Some((lead, targets)) if !targets.contains("勾选") => chinese(lead, targets),
        Some(_) => false,
        None => english(&words),
    }
}

fn chinese(mut lead: &str, targets: &str) -> bool {
    while let Some(prefix) = "请你 請你 请 請 麻烦你 麻烦 帮我 幫我 替我 直接 现在 ， ,"
        .split_ascii_whitespace()
        .find(|p| lead.starts_with(p))
    {
        lead = &lead[prefix.len()..];
    }
    // Allow “把所有页的匹配项全部勾选” as well as a leading imperative.
    let postposed = lead.starts_with(['把', '将'])
        && ["全部", "全都", "都"].iter().any(|p| lead.ends_with(p))
        && targets.trim_end_matches(['。', '！']).is_empty();
    let object = targets
        .split(['，', ',', '。', '；', ';'])
        .next()
        .unwrap_or("");
    let object = object
        .strip_prefix("所有")
        .or_else(|| object.strip_prefix("全部"))
        .unwrap_or(object);
    if !postposed && (object.is_empty() || matches!(object, "页" | "页面" | "每页" | "每一页"))
        || object.starts_with("翻页")
        || object.starts_with("逐页")
        || contains(lead, "告诉我 报告 统计 提示 介绍 查找 阅读 帮助 示例")
    {
        return false;
    }

    // Only scope the selection clause. Page words in a subsequent count,
    // report or button name do not confer authority.
    let lead = lead.trim_start_matches(['在', '把', '将', '为']);
    let scope = "每一页 每页 所有页 全部页 各页 逐页 一页一页 一页页 跨页";
    let starts = |s: &str, terms: &str| terms.split_ascii_whitespace().any(|p| s.starts_with(p));
    let setup = starts(lead, "整理 遍历 浏览 查看 从头到尾 依次");
    if starts(lead, scope) || setup && contains(lead, scope) {
        return true;
    }
    if setup && complete_collection(lead, targets) {
        return true;
    }
    let direct = lead.is_empty() || matches!(lead, "全部" | "所有" | "全都" | "依次" | "逐个");
    let turn = |s: &str| {
        matches!(
            s,
            "翻页" | "请翻页" | "自动翻页" | "翻页继续" | "并翻页" | "逐页处理" | "逐页完成"
        )
    };
    turn(lead.trim_end_matches(['，', ',', '并']))
        || (direct || setup)
            && !targets.contains("下一页")
            && (starts(targets, "每一页 每页 所有页 全部页 各页")
                || targets
                    .split(['，', ',', '。', '；', ';'])
                    .skip(1)
                    .any(turn)
                || targets.trim_end_matches(['。', '！']).ends_with("并翻页"))
}

// Independent positive evidence for a compound instruction, even if part
// of the dictation was garbled. Never autocorrect a homophone into consent.
fn complete_collection(lead: &str, targets: &str) -> bool {
    let Some(scope) = lead.strip_prefix("整理") else {
        return false;
    };
    let scope = ["这", "所有", "全部", "共"]
        .into_iter()
        .find_map(|p| scope.strip_prefix(p))
        .unwrap_or(scope);
    let Some((count, collection)) = scope.split_once('页') else {
        return false;
    };
    let Some(items) = targets
        .strip_prefix("所有")
        .or_else(|| targets.strip_prefix("全部"))
    else {
        return false;
    };
    let multi = matches!(
        count,
        "多" | "两" | "二" | "三" | "四" | "五" | "六" | "七" | "八" | "九" | "十"
    ) || count.bytes().all(|c| c.is_ascii_digit())
        && count.parse::<u32>().is_ok_and(|n| n >= 2);
    multi
        && collection.chars().any(char::is_alphanumeric)
        && ["全部选完", "全都选完", "全部选好", "全部勾完"]
            .iter()
            .any(|phrase| {
                items
                    .split_once(phrase)
                    .is_some_and(|(object, _)| object.chars().any(char::is_alphanumeric))
            })
}

fn english(words: &[&str]) -> bool {
    let words = words.strip_prefix(&["please"]).unwrap_or(words);
    let words = words.strip_prefix(&["help", "me"]).unwrap_or(words);
    let Some(i) = words
        .iter()
        .position(|s| matches!(*s, "select" | "tick" | "check"))
    else {
        return false;
    };
    let (lead, action) = words.split_at(i);
    let targets = &action[1..];
    if targets.is_empty()
        || action[0] == "check"
            && !targets
                .iter()
                .any(|s| matches!(*s, "box" | "boxes" | "checkbox" | "checkboxes"))
        || targets.iter().any(|w| {
            matches!(
                *w,
                "errors"
                    | "see"
                    | "check"
                    | "select"
                    | "tick"
                    | "whether"
                    | "verify"
                    | "find"
                    | "inspect"
            )
        })
    {
        return false;
    }
    let scope = |w: &[&str]| {
        matches!(
            w,
            ["all", "pages"] | ["each" | "every", "page"] | ["page", "by", "page"]
        ) || matches!(w,["all",n,"pages"] if n.parse::<u32>().is_ok_and(|n|n>=2))
    };
    let lead = lead.strip_suffix(&["and"]).unwrap_or(lead);
    if !lead.is_empty() {
        let prefix = match lead {
            ["go" | "work" | "page", "through", rest @ ..]
            | ["on" | "across" | "for" | "through", rest @ ..] => rest,
            ["go", "page", "by", "page"] => &lead[1..],
            _ => lead,
        };
        return scope(prefix);
    }
    let end = targets
        .iter()
        .position(|w| matches!(*w, "then" | "and" | "report" | "say" | "tell"))
        .unwrap_or(targets.len());
    let object = &targets[..end];
    object.ends_with(&["page", "by", "page"]) && object.len() > 3
        || object.iter().enumerate().any(|(i, w)| {
            i > 0
                && matches!(*w, "on" | "across" | "for" | "through" | "in")
                && scope(&object[i + 1..])
        })
}
