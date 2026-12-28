//! Only independently readable sentences from an explicitly read-only reply
//! may reach the speaker early. The ordinary reply parser still owns actions,
//! annotations, history, final captions and completion.

use super::{context, voice, Session};
use tokio::sync::mpsc;

pub(super) const HINT: &str = r#"
For this spoken explanation only, begin your JSON with {"action":null,"text":" and give short natural sentences. When explaining several controls, give each its own sentence ending with a full stop. Describe what a control does, e.g. “保存草稿会暂存内容。” Put annotations last. Keep locations in annotations only. Describe effects, without coordinates, suggested next actions or requests for confirmation. Never include secrets or identifiers."#;

impl Session {
    pub(super) fn stream_explanation(&self) -> bool {
        self.flash
            && self.spoken
            && self.steps == 0
            && self.dialogue.guidance
            && self.dialogue.can_resume()
            && self.dialogue.instructions.trim().is_empty()
            && explanation(self.dialogue.latest_request())
    }
}

fn explanation(question: &str) -> bool {
    let q = question.to_ascii_lowercase();
    !q.is_empty()
        && !context::private(&q)
        && voice::requested(&q)
        && context::pointing(&q).is_none()
        && !context::identifier_question(&q)
        && !context::explicit_action_request(&q)
        && ![
            "点击",
            "打开",
            "输入",
            "click ",
            "open ",
            "在哪",
            "哪里",
            "位置",
            "坐标",
            "编号",
            "数字",
            "号码",
            "标出",
            "画个",
            "圈",
            "where",
            "position",
            "locate",
            "coordinate",
            "number",
            "code",
        ]
        .iter()
        .any(|w| q.contains(w))
}

pub(super) struct Sentence {
    pub revision: u64,
    // Cumulative, so a full channel skips intermediate audio, never words.
    pub prefix: String,
}

pub(super) struct Feed {
    revision: u64,
    tx: mpsc::Sender<Sentence>,
    raw: String,
    delivered: usize,
    pending_dot: bool,
    disabled: bool,
}

const STOPS: [char; 8] = ['。', '！', '？', '；', ';', '.', '!', '?'];

impl Feed {
    pub fn new(revision: u64, tx: mpsc::Sender<Sentence>) -> Self {
        Self {
            revision,
            tx,
            raw: String::new(),
            delivered: 0,
            pending_dot: false,
            disabled: false,
        }
    }

    pub fn push(&mut self, delta: &str) {
        if self.disabled {
            return;
        }
        if self.raw.len().saturating_add(delta.len()) > 8192 {
            self.disabled = true;
            return;
        }
        self.raw.push_str(delta);
        if !self.pending_dot && !delta.contains(STOPS) && !delta.contains('"') {
            return;
        }
        // Wait for a decoded character after a period, even if a JSON
        // whitespace escape spans several tokens. A closing quote ends the wait.
        let Some(s) = prefix(&self.raw) else { return };
        self.pending_dot = self.raw.ends_with('.') && s.ends_with('.');
        let s = s.trim_start();
        let Some((end, punctuation)) = s.rmatch_indices(STOPS).find(|(i, p)| {
            // A dot in an unfinished ASCII word can still be part of
            // an address. A full answer is always handled at seal.
            *p != "." || s[*i + 1..].starts_with(char::is_whitespace)
        }) else {
            return;
        };
        let s = &s[..end + punctuation.len()];
        if s.len() <= self.delivered || s.len() > 1200 {
            return;
        }
        // Do not release digits, addresses, executable text, partial codes,
        // location claims or instructions before the full response is known.
        let lower = s.to_ascii_lowercase();
        if s.chars().any(|c| c.is_numeric() || c.is_control())
            || s.contains([
                '@', '/', '=', ':', '：', '<', '>', '#', '$', '*', '%', '[', ']', '_',
            ])
            || [
                "像素",
                "坐标",
                "左侧",
                "右侧",
                "左下",
                "左上",
                "右下",
                "右上",
                "屏幕中间",
                "已圈",
                "已标",
                "已点击",
                "已完成",
                "left corner",
                "right corner",
                "password",
                "token",
                "secret",
                "private key",
            ]
            .iter()
            .any(|w| lower.contains(w))
            || voice::answer(s, false).as_deref() != Some(s)
        {
            self.disabled = true;
            return;
        }
        if self
            .tx
            .try_send(Sentence {
                revision: self.revision,
                prefix: s.to_owned(),
            })
            .is_ok()
        {
            self.delivered = s.len();
        }
    }
}

// Accept only the requested leading pair. Never search inside a quoted
// string, reasoning field, annotation, tool call or nested object. Decode
// JSON escapes with serde rather than handing partial escape sequences to TTS.
fn prefix(input: &str) -> Option<String> {
    let mut rest = input;
    for token in ["{", "\"action\"", ":", "null", ",", "\"text\"", ":"] {
        rest = rest.trim_start().strip_prefix(token)?;
    }
    let raw = rest.trim_start();
    let tail = raw.strip_prefix('"')?;
    let mut escaped = false;
    for (i, c) in tail.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if c == '\\' {
            escaped = true;
            continue;
        }
        if c == '"' {
            return serde_json::from_str(&raw[..i + 2]).ok();
        }
    }
    if escaped {
        return None;
    }
    serde_json::from_str(&format!("{raw}\"")).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn segments_require_an_explicit_read_only_prefix() {
        let (tx, mut rx) = mpsc::channel(4);
        let mut f = Feed::new(3, tx);
        f.push(r#"{"action":na"#);
        f.push(r#"ll,"text":"无效。"#);
        assert!(rx.try_recv().is_err());
        let mut f = Feed::new(7, f.tx.clone());
        f.push(r#" { "action": null, "text": "这是第一句"#);
        assert!(rx.try_recv().is_err());
        f.push(r#"。再说\""#);
        let s = rx.try_recv().unwrap();
        assert_eq!(s.revision, 7);
        assert_eq!(s.prefix, "这是第一句。");
        f.push(r#"第二句\"。","annotations":[]"#);
        assert_eq!(
            rx.try_recv().unwrap().prefix,
            "这是第一句。再说\"第二句\"。"
        );
        f.push("}");
        assert!(rx.try_recv().is_err());
    }
    #[test]
    fn complete_clauses_can_play_before_following_text() {
        let (tx, mut rx) = mpsc::channel(4);
        let mut f = Feed::new(1, tx);
        f.push(r#"{"action":null,"text":"保存草稿可以暂存内容；预览"#);
        assert_eq!(rx.try_recv().unwrap().prefix, "保存草稿可以暂存内容；");
        f.push(r#"可以查看效果。"#);
        assert_eq!(
            rx.try_recv().unwrap().prefix,
            "保存草稿可以暂存内容；预览可以查看效果。"
        );
        f.push(r#"剩下的内容是"#);
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn punctuation_or_its_lookahead_can_be_a_separate_token() {
        let (tx, mut rx) = mpsc::channel(4);
        let mut f = Feed::new(2, tx);
        f.push(r#"{"action":null,"text":"草稿会保留"#);
        f.push("；");
        assert_eq!(rx.try_recv().unwrap().prefix, "草稿会保留；");
        f.push("Preview shows the result");
        f.push(";");
        assert_eq!(
            rx.try_recv().unwrap().prefix,
            "草稿会保留；Preview shows the result;"
        );
        f.push(" Changes stay local.");
        assert!(rx.try_recv().is_err());
        f.push(" ");
        assert_eq!(
            rx.try_recv().unwrap().prefix,
            "草稿会保留；Preview shows the result; Changes stay local."
        );
        f.push("More details");
        assert!(rx.try_recv().is_err());

        let mut f = Feed::new(3, f.tx.clone());
        f.push(r#"{"action":null,"text":"internal."#);
        f.push("example");
        assert!(rx.try_recv().is_err());
        for escape in [r"\n", r"\t", r"\u0020"] {
            let mut f = Feed::new(4, f.tx.clone());
            f.push(r#"{"action":null,"text":"Preview is ready."#);
            for ch in escape.chars() {
                assert!(rx.try_recv().is_err());
                f.push(&ch.to_string());
            }
            assert_eq!(rx.try_recv().unwrap().prefix, "Preview is ready.");
        }
    }

    #[test]
    fn streaming_allows_labels_but_never_releases_a_command_or_its_continuation() {
        for (safe, command) in [
            ("删除按钮用于移除草稿；", "请点击保存。"),
            ("这里是发送按钮。", "发送消息！"),
            ("The Delete button removes a row; ", "Press Delete!"),
            ("A click opens a preview. ", "Click Send. "),
        ] {
            let (tx, mut rx) = mpsc::channel(4);
            let mut f = Feed::new(5, tx);
            f.push(r#"{"action":null,"text":""#);
            f.push(safe);
            assert_eq!(rx.try_recv().unwrap().prefix, safe.trim_end());
            for ch in command.chars() {
                f.push(&ch.to_string());
            }
            f.push(r#"This is another sentence!"}"#);
            assert!(rx.try_recv().is_err(), "{command}");
        }
    }

    #[test]
    fn never_narrate_tool_payloads_or_unsafe_fragments() {
        for s in [
            r#"{"text":"做完了。","intent":"post"}"#,
            r#"{"action":{"type":"click"},"text":"完成。"}"#,
            r#"{"thought":{"action":null,"text":"推理。"#,
            r#"{"action":null,"text":"验证码是。"#,
            r#"{"action":null,"text":"1234。"#,
            r#"{"action":null,"text":"左侧。"#,
            r#"{"action":null,"text":"点击保存。"#,
            r#"{"action":null,"text":"Press Delete!"#,
            r#"{"action":null,"text":"https://invalid.example."#,
            r#"{"action":null,"text":"internal."#,
            r#"{"action":null,"text":"\uD800。"#,
        ] {
            let (tx, mut rx) = mpsc::channel(1);
            Feed::new(9, tx).push(s);
            assert!(rx.try_recv().is_err(), "{s}");
        }
        assert!(explanation(
            "请告诉我这三个按钮分别有什么作用，请用语音回答我。"
        ));
        for t in [
            "圈出保存草稿",
            "预览在哪里",
            "读取工单编号",
            "只用文字回答",
            "点击保存按钮",
        ] {
            assert!(!explanation(t), "{t}");
        }
    }
}
