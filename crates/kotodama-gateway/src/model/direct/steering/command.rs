//! Whole-clause grammar. A request must end at the button noun. In
//! particular, never salvage a label from a longer instruction or question.

use super::super::context;

fn han(c: char) -> bool {
    ('一'..='鿿').contains(&c)
}

// Dictation can split every Han character. Keep English word boundaries:
// "Save As" and "SaveAs" are different labels, even in OCR.
pub(super) fn normalize(text: &str) -> String {
    let mut result = String::with_capacity(text.len());
    for part in text.split_whitespace() {
        if !result.is_empty() && !(result.ends_with(han) && part.starts_with(han)) {
            result.push(' ');
        }
        result.push_str(part);
    }
    result
}

fn prefix<'a>(text: &'a str, options: &[&str]) -> Option<&'a str> {
    options.iter().find_map(|p| {
        let (head, tail) = text.split_at_checked(p.len())?;
        head.eq_ignore_ascii_case(p).then(|| tail.trim_start())
    })
}

fn chinese(text: &str) -> Option<&str> {
    let mut s = text.strip_suffix("按钮")?.trim_end();
    if let Some(rest) = prefix(s, &["不对", "错了"]) {
        s = rest.strip_prefix(['，', ',']).unwrap_or(rest).trim_start();
    }
    s = prefix(s, &["请帮我", "麻烦帮我", "请你", "请", "帮我", "麻烦"]).unwrap_or(s);
    let correction = prefix(s, &["改成", "改为", "换成", "换为"]);
    s = correction.unwrap_or(s);
    s = prefix(s, &["只要", "只需", "只"]).unwrap_or(s);
    // A bare replacement is meaningful only in the caller's guidance context.
    prefix(
        s,
        &[
            "用圆圈圈出",
            "圈出来",
            "圈出",
            "圈一下",
            "标出来",
            "标出",
            "标注",
            "标一下",
            "标记",
            "高亮显示",
            "高亮",
        ],
    )
    .or(correction)
}

fn english(text: &str) -> Option<&str> {
    let mut s = prefix(text, &["no,", "actually,", "instead,"]).unwrap_or(text);
    s = prefix(s, &["please "]).unwrap_or(s);
    s = prefix(s, &["just ", "only "]).unwrap_or(s);
    let correction = prefix(s, &["switch to ", "change it to ", "change to "]);
    s = prefix(
        correction.unwrap_or(s),
        &[
            "circle ",
            "mark ",
            "highlight ",
            "point out ",
            "put a circle around ",
        ],
    )
    .or(correction)?;
    s = prefix(s, &["the "]).unwrap_or(s);
    // Match the suffix case-insensitively without changing the user's label.
    let lower = s.to_ascii_lowercase();
    let name = lower
        .strip_suffix(" button instead")
        .or_else(|| lower.strip_suffix(" button"))?;
    Some(&s[..name.len()])
}

pub(super) fn parse(text: &str) -> Option<String> {
    if text.len() > 256
        || text.contains(char::is_control)
        || text.contains(['\u{2028}', '\u{2029}'])
    {
        return None;
    }
    let text = normalize(text);
    let text = text
        .strip_suffix(['。', '！', '.', '!'])
        .unwrap_or(&text)
        .trim_end();
    let name = chinese(text).or_else(|| english(text))?;
    let name = [
        ('“', '”'),
        ('「', '」'),
        ('‘', '’'),
        ('"', '"'),
        ('\'', '\''),
    ]
    .into_iter()
    .find_map(|(a, b)| name.strip_prefix(a)?.strip_suffix(b))
    .unwrap_or(name)
    .trim();
    label(name).then(|| name.to_owned())
}

// Keep this check independent of the command grammar. The worker must
// reject an unsafe, ambiguous or noncanonical name even if called directly.
pub(super) fn label(name: &str) -> bool {
    // Up to eight Han characters or 24 ASCII bytes, with no mixed scripts.
    if !(2..=24).contains(&name.len()) || context::private(name) {
        return false;
    }
    let lower = name.to_ascii_lowercase();
    if crate::safety::review_goal(&lower) {
        return false;
    }
    if name.chars().all(han) {
        // No other control, deictic/relative qualifier, second clause,
        // directed input or sensitive operation inside the label.
        const EXCLUDE: &str = "图标 链接 菜单项 这 那 哪 它 其他 其它 同名 随便 任意 \
            第 最 左 右 上方 下方 上面 下面 上边 下边 上侧 下侧 顶部 底部 旁边 附近 中间 角落 \
            屏幕 窗口里 之前 刚才 红色 蓝色 绿色 灰色 黄色 白色 黑色 全部 所有 两个 一个 \
            的 和 与 跟 及 或 再 并 然后 接着 同时 顺便 如果 先 等 不 别 勿 只 请 帮我 给我 \
            改成 改为 换成 换为 停手 停止 暂停 圈 标注 标出 标记 高亮 解释 说明 讲解 作用 \
            怎么 如何 什么 告诉 说出 位置 方位 坐标 指令 命令 操作 执行 点 按 单击 双击 \
            轻触 敲击 打开 开启 关闭 选中 选择 勾选 拖 移动 滚动 填写 复制 运行 安装 \
            删除 移除 清空 清除 重置 注销 登录 登入 注册 账号 账户 手机号 电话 邮箱 地址 \
            权限 敏感 密 验证 认证 收款 银行 二维码 订阅 转帐 刪除 驗證 授權 輸入 點 打開";
        return name.chars().count() >= 2
            && !EXCLUDE.split_ascii_whitespace().any(|s| name.contains(s));
    }
    // No punctuation, mixed scripts, numbers, fragments or invisible
    // separators. Match whole words so "Settings" isn't rejected as "in".
    const EXCLUDE: &str = "button buttons the this that it one other same these those all both any \
        left right top bottom middle center above below near next last first second third upper lower \
        leftmost rightmost another either nearby red green blue yellow gray grey black white \
        and or then also with after before if instead not no never stop wait please just only \
        do to for of in on me my you \
        circle mark highlight point show tell explain describe where why what how location position \
        click tap hit press hold select check open close drag move scroll execute run command action \
        switch change input fill write copy paste install download delete remove erase clear transfer \
        payment order subscribe login signin log sign account email phone address card bank key code \
        security passkey recovery seed access authenticate reset";
    let compact = lower.replace(' ', "");
    lower.split(' ').count() <= 3
        && lower.split(' ').all(|w| {
            w.len() >= 2
                && w.bytes().all(|b| b.is_ascii_alphabetic())
                && !EXCLUDE.split_ascii_whitespace().any(|s| s == w)
        })
        && !context::private(&compact)
        && !crate::safety::review_goal(&compact)
        && !["click", "delete", "submit", "transfer", "passkey"]
            .iter()
            .any(|verb| compact.contains(verb))
}
