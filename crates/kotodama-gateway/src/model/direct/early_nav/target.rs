//! A single unambiguous, isolated Vision label in stream-frame coordinates.
use super::super::context;
use super::{command, VideoFrame};
use kotodama_ocr::Line;
use kotodama_proto::Point;

fn risk(text: &str) -> bool {
    const ZH: &str = "删除 刪除 清空 移除 注销 登出 登录 登入 确定 確定 確認 取消 保存 儲存 关闭 關閉 \
        同意 允许 允許 拒绝 权限 權限 授權 付款 支付 購買 訂閱 發送 上傳 分享 提交 安装 安裝 下载 下載 \
        执行 執行 下一步 继续 繼續 警告 弹窗 对话框 是否 正在加载 加载中 暂停 禁用 不可用 末页 \
        不要 别点 別點 请勿 請勿 禁止 忽略 指令 工具 作废 风险";
    const EN: &str = "delete erase remove discard trash clear login logout unlock authorize accept agree \
        deny ok yes no cancel close save confirm apply payment subscribe install download execute run \
        proceed continue disabled unavailable loading warning alert error modal dialog stop wait not \
        never unless ignore tool tools";
    context::private(text)
        || crate::safety::review_goal(text)
        || context::guidance(text)
        || context::action_on_hold(text)
        || ZH.split_ascii_whitespace().any(|s| text.contains(s))
        || ["sign in", "log in", "next step", "don’t", "don't", "do not"]
            .iter()
            .any(|s| text.contains(s))
        || text
            .split(|c: char| !c.is_ascii_alphabetic())
            .any(|word| !word.is_empty() && EN.split_ascii_whitespace().any(|s| word == s))
}

fn normalized(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for part in text.split_whitespace() {
        if !out.is_empty()
            && (part.starts_with(|c: char| c.is_ascii()) || out.ends_with(|c: char| c.is_ascii()))
        {
            out.push(' ');
        }
        out.push_str(part);
    }
    out.make_ascii_lowercase();
    out
}

// Fold decoration and full-width ASCII only to disqualify a possible
// duplicate or warning. Never obtain the target from this looser spelling.
fn veto(text: &str, aliases: &[String]) -> bool {
    let compact: String = text
        .chars()
        .filter(|c| c.is_alphanumeric())
        .map(|c| {
            if ('！'..='～').contains(&c) {
                ((c as u32 - 0xfee0) as u8 as char).to_ascii_lowercase()
            } else {
                c
            }
        })
        .collect();
    aliases.iter().any(|s| compact.contains(s.as_str()))
        || risk(text)
        || (compact != text && risk(&compact))
}

// Vision may split "Next Page" or "删 除" into separate observations.
// Reassemble nearby fragments only for vetoes, never to infer a point.
fn split_veto(lines: &mut [(&Line, String)], aliases: &[String]) -> bool {
    let center = |l: &Line| l.y + l.h / 2;
    lines.sort_unstable_by_key(|(l, _)| center(l));
    for row in
        lines.chunk_by_mut(|(a, _), (b, _)| center(a).abs_diff(center(b)) <= a.h.min(b.h) / 2)
    {
        row.sort_unstable_by_key(|(l, _)| l.x);
        for run in row.chunk_by(|(a, _), (b, _)| b.x <= a.x + a.w + a.h.max(b.h)) {
            if run.len() > 1 {
                let joined: String = run.iter().map(|(_, s)| s.as_str()).collect();
                if veto(&joined, aliases) {
                    return true;
                }
            }
        }
    }
    false
}

pub(super) fn point(name: &str, frame: &VideoFrame, lines: &[Line]) -> Option<Point> {
    let aliases: Vec<_> = command::label(name)?
        .iter()
        .map(|s| s.replace(' ', ""))
        .collect();
    let (w, h) = (u32::from(frame.width), u32::from(frame.height));
    // Bound the local work well below the OCR truncation limit of 4096.
    // Never search just a subset of a busy screen.
    if !(160..=8192).contains(&w) || !(120..=8192).contains(&h) || lines.len() > 512 {
        return None;
    }
    let mut target = None;
    let mut others = Vec::with_capacity(lines.len());
    for line in lines {
        if line.w == 0
            || line.h == 0
            || line.w > w.saturating_sub(line.x)
            || line.h > h.saturating_sub(line.y)
            || !(0.0..=1.0).contains(&line.confidence)
            || line.text.len() > 2048
            || line.text.contains(char::is_control)
            || line.text.contains(['\u{2028}', '\u{2029}'])
        {
            return None;
        }
        let text = normalized(&line.text);
        // A warning elsewhere can be a modal over the requested control.
        if text.is_empty() {
            return None;
        }
        if text == name {
            if target.replace(line).is_some() {
                return None;
            }
        } else {
            // Weak, translated, decorated and merged observations can veto
            // the click, but can never supply its point.
            if veto(&text, &aliases) {
                return None;
            }
            others.push((line, text));
        }
    }
    let line = target?;
    let margin = (line.h / 3).max(4);
    let chars = name.chars().count() as u32;
    // Vision often assigns exactly 0.5 to AppKit's short Chinese controls.
    // Require a plausible horizontal glyph box away from edges and neighbours.
    if line.confidence < 0.5
        || !(8..=96.min(h / 6)).contains(&line.h)
        || line.w < 8
        || line.w > w / 3
        || line.w * 6 < chars * line.h
        || line.w > chars * line.h * 2
        || line.x < margin
        || line.y < margin.max(h / 32)
        || line.x + line.w + margin > w
        || line.y + line.h + margin > h
        || split_veto(&mut others, &aliases)
        || others.iter().any(|(other, _)| {
            line.x < other.x + other.w + margin
                && other.x < line.x + line.w + margin
                && line.y < other.y + other.h + margin
                && other.y < line.y + line.h + margin
        })
    {
        return None;
    }
    Some(Point::new(
        (line.x + line.w / 2) as i32,
        (line.y + line.h / 2) as i32,
    ))
}
