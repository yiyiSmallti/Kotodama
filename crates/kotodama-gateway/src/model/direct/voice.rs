//! Local spoken replies use the same interruptible PCM path as remote speech.
//! One revocable helper at a time, with bounded queues and no system playback.

use std::{future::Future, io, process::Stdio, time::Duration};

use kotodama_proto::AudioChunk;
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWriteExt},
    process::{Child, Command},
    sync::mpsc,
    task::JoinHandle,
    time::{sleep_until, timeout, Instant},
};

use super::{context, dictation};

pub(super) fn requested(text: &str) -> bool {
    let lower = text.to_ascii_lowercase().replace('’', "'");
    if [
        "text only",
        "text-only",
        "don't speak",
        "do not speak",
        "don't read aloud",
        "silently",
        "no audio",
        "in writing only",
    ]
    .iter()
    .any(|s| lower.contains(s))
    {
        return false;
    }
    // Mandarin dictation can split words or mishear 只 in 只用文字回答.
    // Use the explicit reply format, while respecting its negation.
    let compact: String = text.chars().filter(|c| !c.is_whitespace()).collect();
    let compact = compact
        .replace("不要用文字", "")
        .replace("别用文字", "")
        .replace("不用文字", "")
        .replace("不用打字", "");
    ![
        "不要出声",
        "别出声",
        "不要说话",
        "不要读",
        "别读",
        "别说话",
        "不用语音",
        "不要语音",
        "不要用语音",
        "不需要语音",
        "只用文字",
        "只要文字",
        "仅文字",
        "用文字回答",
        "用文字回复",
        "文字作答",
        "只打字",
        "只显示文字",
        "静音",
        "不用说",
        "不要朗读",
        "不要播报",
        "不用語音",
        "不要語音",
        "不要用語音",
        "不要說話",
        "不要朗讀",
        "用文字回覆",
        "只顯示文字",
        "靜音",
    ]
    .iter()
    .any(|s| compact.contains(s))
}

// Prefixes, final replies and the audio queue all use this check. Inspect
// each clause so a safe opening cannot vouch for a later command.
fn spoken_command(text: &str) -> bool {
    text.split([
        '。', '！', '？', '；', '，', '：', '、', '.', '!', '?', ';', ',', ':', '\n', '\r', '—',
    ])
    .any(|clause| {
        let clause = clause.trim_start_matches(|c: char| !c.is_alphabetic());
        match clause.chars().next() {
            Some(c) if c.is_ascii_alphabetic() => english_command(clause),
            Some(_) => chinese_command(clause),
            None => false,
        }
    })
}

fn english_command(clause: &str) -> bool {
    const LEAD: &str = "just simply first next now finally you can could would need to continue \
        go ahead and right left double immediately";
    const VERBS: &[&str] = &[
        "click", "tap", "press", "hit", "select", "open", "run", "execute", "save", "send",
        "submit", "publish", "share", "upload", "delete", "remove", "erase", "pay", "buy",
        "transfer", "install", "download", "purchase", "post", "drag", "hold",
    ];
    const EFFECTS: &[&str] = &[
        "is", "was", "means", "lets", "keeps", "saves", "sends", "opens", "shows", "removes",
        "will", "can", "would", "stores", "moves", "deletes", "displays", "allows", "submits",
    ];
    let lower = clause.to_ascii_lowercase();
    let mut words = lower
        .split(|c: char| !c.is_ascii_alphabetic() && c != '\'')
        .filter(|w| !w.is_empty());
    let mut leading = true;
    while let Some(word) = words.next() {
        if leading && VERBS.contains(&word) {
            // "Save Draft stores a copy" and "Send is disabled" describe labels.
            let mut rest = words.clone();
            let mut next = rest.next();
            if next == Some("draft") {
                next = rest.next();
            }
            if matches!(next, Some("button" | "key" | "option")) {
                next = rest.next();
            }
            if !next.is_some_and(|w| EFFECTS.contains(&w)) {
                return true;
            }
        }
        leading = matches!(word, "then" | "please" | "kindly" | "should" | "must")
            || leading && LEAD.split_ascii_whitespace().any(|p| p == word);
    }
    false
}

fn chinese_command(clause: &str) -> bool {
    const LEAD: &str = "请你 請你 请 請 麻烦 麻煩 现在 現在 接下来 接下來 然后 然後 \
        你可以 您可以 你需要 直接 立即 马上 馬上 先 再";
    const VERBS: &str = "点击 點擊 单击 單擊 双击 雙擊 点 點 按下 按住 按一下 按回车 按回車 \
        按删除 按刪除 轻触 輕觸 打开 打開 运行 運行 执行 執行 保存 发送 發送 提交 发布 發佈 \
        分享 上传 上傳 删除 刪除 移除 清空 支付 付款 购买 購買 转账 轉帳 安装 安裝 下载 下載 \
        勾选 勾選 选中 選中 拖动 拖動";
    // A read-only description allowed by private_guidance can still serve
    // as an imperative's preamble, e.g. 在输入框下方点击保存.
    if let Some((intro, tail)) = clause
        .split_once("输入")
        .or_else(|| clause.split_once("查看确认效果"))
    {
        let joined: String = tail.split_whitespace().collect();
        if intro.contains(['请', '請'])
            || VERBS.split_ascii_whitespace().any(|v| joined.contains(v))
            || english_command(tail)
        {
            return true;
        }
    }
    let compact: String = clause.chars().filter(|c| !c.is_whitespace()).collect();
    // A polite command can follow an unpunctuated preamble, e.g. 要继续请点击.
    let mut cmd = compact
        .rsplit_once(['请', '請'])
        .filter(|(before, _)| !before.ends_with('申'))
        .map_or(compact.as_str(), |(_, rest)| rest);
    while let Some(rest) = LEAD
        .split_ascii_whitespace()
        .find_map(|p| cmd.strip_prefix(p))
    {
        cmd = rest;
    }
    if cmd.starts_with(['把', '将', '將']) {
        return VERBS
            .split_ascii_whitespace()
            .any(|verb| cmd.contains(verb));
    }
    let key = cmd
        .strip_prefix('按')
        .filter(|s| s.starts_with(|c: char| c.is_ascii_alphabetic() || "⌘⌥⇧⌃".contains(c)));
    let Some(target) = key.or_else(|| {
        VERBS
            .split_ascii_whitespace()
            .find_map(|v| cmd.strip_prefix(v))
    }) else {
        return false;
    };
    if cmd != compact {
        return true;
    }
    // The queue rechecks a marked reply without its annotation. Retain
    // directional preview guidance but never exempt arbitrary button names.
    if cmd.starts_with("点击")
        && target.strip_suffix("的预览按钮").is_some_and(|at| {
            !at.is_empty() && at.chars().all(|c| "屏幕上下左右中间角方侧部".contains(c))
        })
    {
        return false;
    }
    // A short spoken description may omit 会, e.g. 保存草稿把会议记录存为草稿.
    // Only accept a complete label, an object and a draft-storage predicate.
    // Opening the general predicate list to 把/将 would also allow directives.
    if let Some(object) = cmd
        .strip_prefix("保存草稿")
        .and_then(|s| s.strip_prefix(['把', '将', '將']))
    {
        if [
            "存为草稿",
            "存為草稿",
            "保存为草稿",
            "保存為草稿",
            "暂存起来",
            "暫存起來",
        ]
        .iter()
        .any(|effect| {
            object.strip_suffix(effect).is_some_and(|noun| {
                !noun.is_empty()
                    && !VERBS
                        .split_ascii_whitespace()
                        .any(|verb| noun.contains(verb))
            })
        }) {
            return false;
        }
    }
    // Require the predicate immediately after a label. Looking for 会 or
    // 位于 anywhere would allow 删除会议记录 or 点击位于右侧的删除按钮.
    const EFFECTS: &str = "用于 用於 用来 用來 可以 表示 位于 位於 后会 後會 会 會 是 在";
    const LABELS: &str =
        "按钮 按鈕 草稿 保存 预览 預覽 删除 刪除 发送 發送 提交 键 鍵 选项 選項 ” 」";
    // A marker status is also a predicate, e.g. 保存草稿按钮已圈出. Keep
    // these exact, so a following instruction cannot borrow the exception.
    let describes = |s: &str| {
        let status = s.strip_suffix('了').unwrap_or(s);
        let status = status
            .strip_prefix("已经")
            .or_else(|| status.strip_prefix("已經"))
            .or_else(|| status.strip_prefix('已'));
        if let Some(status) = status {
            let status = status.strip_prefix('被').unwrap_or(status);
            return matches!(
                status,
                "圈出"
                    | "圈好"
                    | "圈起来"
                    | "圈起來"
                    | "标出"
                    | "標出"
                    | "标注"
                    | "標註"
                    | "高亮"
                    | "高亮显示"
                    | "高亮顯示"
                    | "标记"
                    | "標記"
            );
        }
        EFFECTS
            .split_ascii_whitespace()
            .any(|p| s.strip_prefix(p).is_some_and(|rest| !rest.is_empty()))
    };
    !LABELS.split_ascii_whitespace().any(|label| {
        target
            .split_once(label)
            .is_some_and(|(_, rest)| describes(rest))
    })
}

// This gate is in addition to the whole-dialogue sensitive flag. Only a
// validated answer or completed sentence can reach it, never raw output, reasoning,
// transcription, an action caption or a local control acknowledgement.
pub(super) fn answer(text: &str, marked: bool) -> Option<String> {
    let text = text.trim();
    // Validate even the suffix we won't speak. The queue checks the
    // approved prefix again without the original annotation.
    if context::private_guidance(text)
        || text.is_empty()
        || text.contains(['{', '}', '<', '>', '\u{60}', '\\'])
        || text.contains("//")
        || text.to_ascii_lowercase().contains("www.")
        || spoken_command(text)
    {
        return None;
    }
    match before_coordinates(text) {
        Some(prefix) if marked && !prefix.is_empty() && no_codes(prefix) => Some(prefix.to_owned()),
        Some(_) => None,
        None => no_codes(text).then(|| text.to_owned()),
    }
}

// When explaining a marked preview, some providers append save advice.
// Remove only a complete, fixed aside from a declarative explanation. Never
// read it, trim arbitrary tails or make an exception in the privacy filter.
// The complete remainder still has to pass both normal speech checks.
pub(super) fn preview_description(text: &str) -> Option<String> {
    let (before, aside) = text.split_once("，确认无误")?;
    let rest = aside
        .strip_prefix('后')
        .unwrap_or(aside)
        .strip_prefix("再保存。")?;
    let sentence = before.rsplit(['。', '；', '！', '？', '，', '\n']).next()?;
    let (_, effect) = sentence.split_once("预览")?;
    if !["可以查看", "可以看到", "用来查看", "用于查看", "可查看"]
        .iter()
        .any(|s| effect.contains(s))
        || !["效果", "排版", "样式"].iter().any(|s| effect.ends_with(s))
    {
        return None;
    }
    answer(&format!("{before}。{rest}"), false)
}

// Only a marked final answer may be shortened. Reject raw positions in
// unmarked replies and in the queue, even for pairs of short numbers.
fn before_coordinates(text: &str) -> Option<&str> {
    const BREAKS: [char; 8] = ['，', '。', '；', '、', ';', '\n', '\r', ','];
    text.find(char::is_numeric)?;
    let lower = text.to_ascii_lowercase();
    let mut start = 0;
    for clause in lower.split_inclusive(BREAKS) {
        let end = start + clause.len();
        if let Some(digit) = clause.find(char::is_numeric) {
            let lead = &clause[..digit];
            let bracket = clause
                .find(['(', '（', '[', '【'])
                .filter(|&i| clause[i..].contains(char::is_numeric));
            let axis = matches!(
                lead.trim_end_matches([' ', '=', '：', ':', '≈'])
                    .rsplit(|c: char| !c.is_ascii_alphabetic())
                    .next(),
                Some("x" | "y")
            );
            // Look across a comma even if the first axis is a range
            // and only the second has a unit, e.g. 73–348、451–558 像素.
            let pair = lower[start + digit..]
                .trim_start_matches(|c: char| {
                    c.is_numeric() || c.is_whitespace() || ".-–—~～至到".contains(c)
                })
                .strip_prefix([',', '，', '、', '×', 'x'])
                .is_some_and(|s| {
                    s.trim_start()
                        .trim_start_matches(['-', '−'])
                        .starts_with(char::is_numeric)
                });
            // A later coordinate label cannot turn an earlier code into
            // a position and thereby bypass no_codes on the prefix.
            let outside = &clause[..bracket.unwrap_or(clause.len())];
            let labelled = "坐标 坐標 像素 横向 橫向 纵向 縱向 中心 pixel coordinate px x= y="
                .split_ascii_whitespace()
                .any(|word| outside.contains(word));
            if labelled || axis || pair || bracket.is_some() {
                // Keep an inline landmark such as 左下方（73，451）, but
                // drop the whole clause in 范围约从坐标(73, 451)….
                let cut = if labelled {
                    start
                } else {
                    start + bracket.unwrap_or(0)
                };
                return Some(
                    text[..cut].trim_end_matches(['，', '；', ',', ';', '、', ' ', '\n', '\r']),
                );
            }
        }
        start = end;
    }
    None
}

fn no_codes(text: &str) -> bool {
    !text
        .split(|c: char| !c.is_numeric())
        .any(|s| s.chars().count() >= 4)
}

fn language(text: &str, preference: &str) -> &'static str {
    if text.chars().any(|c| ('\u{3400}'..='\u{9fff}').contains(&c)) {
        if preference == "zh-TW" {
            "zh-TW"
        } else {
            "zh-CN"
        }
    } else {
        "en-US"
    }
}

// Start a one-shot helper while the model thinks. Only a locale reaches
// the helper until the gateway accepts spoken text. Dropping it closes
// the unused pipe and kills the child, including during voice warm-up.
pub(crate) struct Prepared {
    language: &'static str,
    child: Child,
}

impl Prepared {
    fn launch(language: &'static str) -> io::Result<Self> {
        let child = Command::new(dictation::helper().map_err(|_| invalid())?)
            .args(["--synthesize", language])
            .env_clear()
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()?;
        Ok(Self { language, child })
    }

    pub fn warm(question: &str, preference: &str) -> Option<Self> {
        if !requested(question)
            || context::private(question)
            || super::stop_request(question)
            || kotodama_proto::clear_annotations_request(question)
        {
            return None;
        }
        Self::launch(language(question, preference)).ok()
    }

    async fn for_segment(lang: &'static str, prepared: Option<Self>) -> io::Result<Child> {
        if let Some(mut warm) = prepared {
            if warm.child.try_wait()?.is_none() {
                if warm.language == lang {
                    return Ok(warm.child);
                }
                // Reap an unused warm-up before starting a different voice.
                warm.child.kill().await?;
            }
        }
        Ok(Self::launch(lang)?.child)
    }
}

// Match the direct reply and Swift stdin limit across the entire turn. Bound
// helper launches too, even for a stream of very short sentences.
const MAX_BYTES: usize = 8192;
const MAX_SEGMENTS: usize = 32;
// Up to one second of private PCM lets the next one-shot helper start while
// the previous sentence plays. Only the much shorter lead may reach the wire.
const PREFETCH_FRAMES: usize = 25;
const LEAD: Duration = Duration::from_millis(120);

pub(crate) struct Narration {
    feed: Option<mpsc::Sender<String>>,
    accepted: Vec<String>,
    audio: mpsc::Receiver<AudioChunk>,
    worker: JoinHandle<()>,
    until: Instant,
    seq: u32,
    // With barge-in disabled, a new request may already be in progress
    // while the previous reply plays out. Never finish that new request.
    pub finish_turn: bool,
}

impl Drop for Narration {
    fn drop(&mut self) {
        self.worker.abort();
    }
}

impl Narration {
    pub fn start(text: String, preference: &str, prepared: Option<Prepared>) -> Self {
        let mut voice = Self::open(preference, prepared);
        voice.append(text);
        voice.seal();
        voice
    }

    /// Wait for approved segments without ending the turn during a gap.
    pub fn open(preference: &str, mut prepared: Option<Prepared>) -> Self {
        let preference = preference.to_owned();
        Self::with_synthesizer(move |text, tx| {
            let lang = language(&text, &preference);
            synthesize(text, lang, prepared.take(), tx)
        })
    }

    fn with_synthesizer<F>(
        mut speak: impl FnMut(String, mpsc::Sender<AudioChunk>) -> F + Send + 'static,
    ) -> Self
    where
        F: Future<Output = io::Result<()>> + Send,
    {
        let (feed, mut segments) = mpsc::channel(MAX_SEGMENTS);
        let (tx, audio) = mpsc::channel(PREFETCH_FRAMES);
        let worker = tokio::spawn(async move {
            // Keep tx alive across gaps. Only active synthesis counts against
            // the turn budget. No detached producers survive cancellation.
            let mut remaining = Duration::from_secs(100);
            while let Some(text) = segments.recv().await {
                let start = Instant::now();
                if remaining.is_zero()
                    || !matches!(
                        timeout(remaining, speak(text, tx.clone())).await,
                        Ok(Ok(()))
                    )
                {
                    tracing::warn!("Local voice reply unavailable; keeping the text answer");
                    break;
                }
                remaining = remaining.saturating_sub(start.elapsed());
            }
        });
        Self {
            feed: Some(feed),
            accepted: Vec::new(),
            audio,
            worker,
            until: Instant::now(),
            seq: 0,
            finish_turn: false,
        }
    }

    /// Queue one complete, newly approved sentence, never a cumulative preview.
    /// A false result leaves the queue and the text budget unchanged.
    pub fn append(&mut self, segment: String) -> bool {
        let Some(feed) = &self.feed else {
            return false;
        };
        if feed.is_closed() || self.accepted.len() == MAX_SEGMENTS || segment.len() > MAX_BYTES {
            return false;
        }
        let Some(text) = answer(&segment, false) else {
            return false;
        };
        if self.accepted.iter().map(String::len).sum::<usize>() + text.len() > MAX_BYTES
            || self.accepted.contains(&text)
            || feed.try_send(text.clone()).is_err()
        {
            return false;
        }
        self.accepted.push(text);
        true
    }

    /// Finish on drain, including after a helper failure. Repeated calls must
    /// preserve a newer turn's explicit override of finish_turn.
    pub fn seal(&mut self) {
        if self.feed.take().is_some() {
            self.accepted.clear();
            self.finish_turn = true;
        }
    }

    pub async fn next(&mut self) -> Option<AudioChunk> {
        // Pace at delivery across all sentences. Sleep before receiving so a
        // losing gateway select! branch never consumes a chunk or advances time.
        if self.until.saturating_duration_since(Instant::now()) > LEAD {
            if self.audio.is_closed() && self.audio.is_empty() {
                return None;
            }
            sleep_until(self.until - LEAD).await;
        }
        let mut chunk = self.audio.recv().await?;
        chunk.seq = self.seq;
        self.seq = self.seq.wrapping_add(1);
        self.until = self.until.max(Instant::now()) + Duration::from_micros(chunk.duration_us());
        Some(chunk)
    }
}

fn invalid() -> io::Error {
    io::Error::from(io::ErrorKind::InvalidData)
}

async fn synthesize(
    text: String,
    lang: &'static str,
    prepared: Option<Prepared>,
    tx: mpsc::Sender<AudioChunk>,
) -> io::Result<()> {
    let mut child = Prepared::for_segment(lang, prepared).await?;
    let mut stdout = child.stdout.take().ok_or_else(invalid)?;
    let rate = timeout(Duration::from_secs(6), async {
        let mut input = child.stdin.take().ok_or_else(invalid)?;
        input.write_all(text.as_bytes()).await?;
        drop(input);
        let mut magic = [0u8; 4];
        stdout.read_exact(&mut magic).await?;
        if &magic != b"KTV1" {
            return Err(invalid());
        }
        stdout.read_u32_le().await
    })
    .await??;
    stream(&mut stdout, rate, tx).await?;
    if !child.wait().await?.success() {
        return Err(invalid());
    }
    Ok(())
}

// The 40 ms blocks are independent of the helper's arbitrary pipe boundaries.
async fn stream(
    reader: &mut (impl AsyncRead + Unpin),
    rate: u32,
    tx: mpsc::Sender<AudioChunk>,
) -> io::Result<()> {
    if !(8000..=96000).contains(&rate) || !rate.is_multiple_of(10) {
        return Err(invalid());
    }
    let mut buffer = vec![0u8; (rate / 25) as usize * 2];
    let mut empty = true;
    loop {
        let mut n = 0;
        while n < buffer.len() {
            let read = timeout(Duration::from_secs(4), reader.read(&mut buffer[n..])).await??;
            if read == 0 {
                break;
            }
            n += read;
        }
        if !n.is_multiple_of(2) || n == 0 && empty {
            return Err(invalid());
        }
        if n == 0 {
            return Ok(());
        }
        let chunk = AudioChunk {
            seq: 0,
            ts_us: 0,
            sample_rate: rate,
            channels: 1,
            samples: buffer[..n]
                .as_chunks::<2>()
                .0
                .iter()
                .copied()
                .map(i16::from_le_bytes)
                .collect(),
        };
        if tx.send(chunk).await.is_err() {
            return Ok(());
        }
        empty = false;
        if n < buffer.len() {
            return Ok(());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commands_stay_on_screen_even_in_a_marked_or_multi_sentence_answer() {
        for command in [
            "点击保存。",
            "请 点 击“提交”。",
            "請按下刪除鍵。",
            "预览已经打开。现在请发送邮件！",
            "上方是工具栏；双击安装程序。",
            "点击右上角的付款按钮。",
            "点击位于右侧的删除按钮。",
            "要继续请点击提交。",
            "点击保存就可以了。",
            "删除会议记录。",
            "保存草稿。",
            "保存草稿把会议记录发出去。",
            "保存草稿按钮已圈出然后点击发送。",
            "请保存草稿按钮已标出。",
            "Save Draft button now.",
            "先保存草稿把内容存为草稿。",
            "保存草稿把邮件发送后再存为草稿。",
            "请把这些邮件删除。",
            "按 Delete 键。",
            "按 ⌘Q。",
            "点保存。",
            "Press Delete!",
            "Please CLICK Save.",
            "The dialog is ready. Now submit the form.",
            "Preview is available; tap the send button.",
            "Next, double-click the installer.",
            "You should delete the draft.",
            "When ready please submit the form.",
            "To continue click Save.",
            "Run this command",
        ] {
            for marked in [false, true] {
                assert_eq!(answer(command, marked), None, "{command}");
            }
        }
    }

    #[test]
    fn only_final_preview_explanations_can_omit_a_fixed_save_aside() {
        let prefix = "取消会放弃当前编辑。右侧的「预览」可以查看记录保存后的最终显示效果";
        let text = format!("{prefix}，确认无误再保存。只在演练中生效。");
        assert_eq!(answer(&text, true), None);
        let spoken = preview_description(&text).unwrap();
        assert_eq!(spoken, format!("{prefix}。只在演练中生效。"));
        assert_eq!(answer(&spoken, false).as_ref(), Some(&spoken));
        for tail in [
            "，确认无误后再发送。",
            "，确认无误再保存。请点击提交。",
            "，确认无误再保存。验证码为123456。",
            "，确认无误再保存。确认授权。",
            "，确认无误再保存。坐标 (135, 98)。",
            "，确认无误再保存并删除。",
        ] {
            assert_eq!(preview_description(&format!("{prefix}{tail}")), None);
        }
        for leading in ["请点击保存。", "密码输入框。", "请确认。"] {
            assert_eq!(preview_description(&format!("{leading}{text}")), None);
        }
        assert_eq!(
            preview_description("请查看这些记录，确认无误再保存。"),
            None
        );
    }

    #[test]
    fn labels_effects_and_warnings_are_not_commands() {
        for explanation in [
            "保存草稿可以暂存内容；预览可以查看效果。",
            "页面中间是会议记录输入区，下方并排三个操作按钮。",
            "取消会放弃当前编辑，保存草稿把会议记录内容存为草稿，预览则查看保存后的效果。",
            "保存草稿将你填写的内容暂存起来。",
            "保存草稿按钮已圈出，它位于屏幕左下方，在会议记录卡片的下面。",
            "保存草稿已经被圈起来了。",
            "预览可先查看确认效果。",
            "提交按钮已高亮显示。",
            "刪除按鈕已經標註。",
            "Save Draft button is highlighted.",
            "删除按钮用于移除所选内容。",
            "删除按钮会移除当前行。",
            "发送按钮在底部。",
            "点击保存会保留一份草稿。",
            "按下删除键会移除当前行。",
            "这里显示发送和取消两个按钮。",
            "不要点击删除。",
            "“发送”是按钮的名称。",
            "The Delete button removes the selected row.",
            "Clicking Save keeps a local copy.",
            "Pressing Delete removes the selection.",
            "Send is disabled.",
            "Save Draft stores a copy.",
            "Delete button is disabled.",
            "Do not click Delete.",
            "A click opens a preview.",
        ] {
            assert_eq!(
                answer(explanation, false).as_deref(),
                Some(explanation),
                "{explanation}"
            );
        }
    }

    #[tokio::test]
    async fn marked_glm_location_reaches_the_queue_without_its_pixel_ranges() {
        use super::super::{
            tests::{frame, session},
            ModelOutput,
        };

        const SPOKEN: &str =
            "保存草稿按钮已圈出：位于屏幕左下方，在会议记录输入框下方、“预览”按钮左侧，蓝色按钮";
        let caption =
            format!("{SPOKEN}，范围约从坐标(73, 451)到(348, 558)，中心点约在(210, 504)。");
        let mut state = session();
        state.flash = true;
        state.teaching = true;
        state.voice_replies = true;
        state
            .transcript(
                "请圈出保存草稿按钮并告诉我他在屏幕上的具体位置。".into(),
                Some(0.98),
                &mut vec![],
            )
            .unwrap();
        state.frame(frame(1));
        state.request().unwrap();
        let reply = serde_json::json!({
            "action": null,
            "text": caption,
            "annotations": [{"kind":"circle","id":"save-draft","text":"保存草稿",
                "points":[{"x":73,"y":451},{"x":348,"y":558}],"ttl_ms":5000}]
        });
        let mut out = vec![];
        state.complete(reply.to_string(), &mut out).unwrap();
        assert!(matches!(out.as_slice(), [
            ModelOutput::Annotation { .. },
            ModelOutput::Text { text, is_final: true },
            ModelOutput::TurnDone { .. },
        ] if text == &caption));
        assert!(context::private(&caption));
        let speech = state
            .narration
            .take()
            .expect("marked location should be spoken");
        assert_eq!(speech, SPOKEN);
        let mut voice = Narration::with_synthesizer(|text, tx| async move {
            assert_eq!(text, SPOKEN);
            stream(&mut [1, 0].as_slice(), 8000, tx).await
        });
        assert!(!voice.append(caption));
        assert!(voice.append(speech));
        voice.seal();
        assert_eq!(voice.next().await.unwrap().samples, [1]);
        assert!(voice.next().await.is_none());
    }

    #[test]
    fn position_formats_stay_off_the_speech_queue() {
        let location = "按钮在标题输入框的右侧";
        for suffix in [
            "，坐标 73，451。",
            "，中心点约在（２１０，５０４）。",
            "（７３，４５１）",
            "（坐标：73，451）",
            "，73, 451",
            "，73 × 451",
            "，X = 73、Y = 451。",
            "，x 73, y 451",
            "，Coordinates: 73, 451.",
            "，横向 73–348、纵向 451–558 像素。",
            "，73–348、451–558 像素。",
            "，73-348，45-55 px。",
        ] {
            let raw = format!("{location}{suffix}");
            assert_eq!(answer(&raw, true).as_deref(), Some(location), "{raw}");
            assert_eq!(answer(&raw, false), None, "{raw}");
        }
        assert_eq!(answer(location, false).as_deref(), Some(location));
        assert_eq!(
            answer("第 2 行左侧（73，451）。", true).as_deref(),
            Some("第 2 行左侧")
        );
        assert_eq!(answer("第 2 行左侧（73，451）。", false), None);
        assert_eq!(answer("坐标 (73, 451)。", true), None);
        assert_eq!(
            answer("有 3 个按钮。", false).as_deref(),
            Some("有 3 个按钮。")
        );
    }

    #[test]
    fn a_landmark_does_not_authorize_unsafe_text_or_hide_an_unsafe_suffix() {
        for raw in [
            "在输入框下方点击保存。",
            "在输入区域下方点击保存。",
            "请在输入框右侧按下删除键。",
            "在输入框的右侧 Click Save。",
            "查看确认效果后再发送。",
            "输入框下方，请输入会议记录。",
            "密码输入框下方，坐标 (73, 451)。",
            // Six digits separated only by a hyphen still trigger the
            // whole-reply privacy check, even in an apparent position.
            "按钮在标题输入框的右侧，73-348，451-558 px。",
            "输入框下方，临时码 1234，坐标 (73, 451)。",
            "输入框下方，坐标 (73, 451)，请点击提交。",
            "输入框下方，坐标 (73, 451)，验证码 123456。",
            "输入框下方，坐标 (73, 451)，API key: example。",
            "输入框下方，坐标 (73, 451)，https://example.org。",
            "输入框下方，WWW.example.org。",
            "输入框下方，坐标 (73, 451)，`run()`。",
            "输入框下方，坐标 (73, 451)，{\"action\":null}。",
        ] {
            for marked in [true, false] {
                assert_eq!(answer(raw, marked), None, "{raw}");
            }
        }
    }

    #[test]
    fn speak_only_the_safe_explanation_of_the_location() {
        let text = "已改为圈出预览按钮，它位于保存草稿右侧，大约在横向 933–1207、纵向 492–599 像素的范围内。";
        assert_eq!(
            answer(text, true).as_deref(),
            Some("已改为圈出预览按钮，它位于保存草稿右侧")
        );
        assert_eq!(answer(text, false), None);
        assert_eq!(
            answer("点击右上角的预览按钮。", true).as_deref(),
            Some("点击右上角的预览按钮。")
        );
        assert_eq!(answer("在右边，验证码 336707，坐标 (3, 5)。", true), None);
        assert_eq!(answer("临时码 1456", false), None);
        assert!(!requested("请只用文字回答。"));
        assert!(!requested("请之用文字回答保存草稿的按钮在哪里"));
        assert!(!requested("麻烦用文 字 回 复我"));
        assert!(!requested("不要用語音朗讀"));
        assert!(requested("不要用文字回答，请用语音回答。"));
        assert!(!requested("Don’t speak, please."));
        assert!(requested("请用语音回答。"));
        assert_eq!(language("OK", "zh-CN"), "en-US");
        assert_eq!(language("今天", "zh-TW"), "zh-TW");
        assert_eq!(language("保存", "auto"), "zh-CN");
    }

    #[tokio::test(start_paused = true)]
    async fn pcm_frames_are_bounded_and_not_sent_far_ahead_of_the_speaker() {
        let mut voice = Narration::with_synthesizer(|text, tx| async move {
            let samples = match text.as_str() {
                "First." => 0..4410i16,
                "Second." => 4410..9050i16,
                _ => panic!("unexpected segment"),
            };
            let data = samples.flat_map(i16::to_le_bytes).collect::<Vec<_>>();
            stream(&mut data.as_slice(), 22050, tx).await
        });
        assert!(voice.append("First.".into()));
        assert!(voice.append("Second.".into()));
        voice.seal();
        let start = Instant::now();
        let mut heard = vec![];
        let mut seq = 0;
        while let Some(chunk) = voice.next().await {
            assert_eq!(chunk.seq, seq);
            assert!(chunk.samples.len() <= 882 && !chunk.samples.is_empty());
            assert!(seq * 40 <= start.elapsed().as_millis() as u32 + 120);
            heard.extend(chunk.samples);
            seq += 1;
            if seq == 4 {
                // Simulate the gateway servicing another select! branch.
                assert!(timeout(Duration::from_millis(10), voice.next())
                    .await
                    .is_err());
            }
        }
        assert_eq!(heard, (0..9050i16).collect::<Vec<_>>());
        assert!(voice.finish_turn);
    }

    #[tokio::test(start_paused = true)]
    async fn gaps_do_not_end_the_turn_or_consume_the_synthesis_budget() {
        let mut voice = Narration::with_synthesizer(|text, tx| async move {
            let data = [text.as_bytes()[0], 0];
            stream(&mut data.as_slice(), 8000, tx).await
        });
        assert!(!voice.finish_turn);
        for sentence in ["Alpha.", "Bravo."] {
            assert!(timeout(Duration::from_secs(101), voice.next())
                .await
                .is_err());
            assert!(voice.append(sentence.into()));
            let chunk = voice.next().await.unwrap();
            assert_eq!(chunk.samples, [i16::from(sentence.as_bytes()[0])]);
        }
        assert!(!voice.append(" Alpha. ".into()));
        assert!(!voice.finish_turn);
        voice.seal();
        assert!(!voice.append("After.".into()));
        assert!(voice.next().await.is_none());
        assert!(voice.finish_turn);
    }

    #[tokio::test]
    async fn rejects_unsafe_duplicate_and_excess_text_before_synthesis() {
        let mut voice = Narration::with_synthesizer(|_, _| async { Ok(()) });
        assert!(!voice.append("按下删除键。".into()));
        assert!(!voice.append("Press Delete!".into()));
        for text in [" ", "验证码", "1234", "https://example.org", "{\"text\":1}"] {
            assert!(!voice.append(text.into()));
        }
        assert!(!voice.append("a.".repeat(MAX_BYTES / 2 + 1)));
        assert!(voice.append(" A. ".into()));
        assert!(!voice.append("A.".into()));
        assert!(!voice.append("b.".repeat(MAX_BYTES / 2)));
        assert!(voice.append("b.".repeat(MAX_BYTES / 2 - 1)));
        assert!(!voice.append("C.".into()));
        voice.seal();
        assert!(voice.next().await.is_none());

        let mut voice = Narration::with_synthesizer(|_, _| async { Ok(()) });
        for n in 0..MAX_SEGMENTS {
            assert!(voice.append(format!("第{n}句。")));
        }
        tokio::task::yield_now().await;
        assert!(!voice.append("Extra.".into()));
        voice.seal();
        assert!(voice.next().await.is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn worker_failure_closes_audio_and_seal_still_finishes() {
        for seal_first in [false, true] {
            let mut voice = Narration::with_synthesizer(|_, _| async { Err(invalid()) });
            assert!(voice.append("First.".into()));
            if seal_first {
                voice.seal();
            }
            assert!(voice.next().await.is_none());
            assert_eq!(voice.finish_turn, seal_first);
            assert!(!voice.append("Late.".into()));
            voice.seal();
            assert!(voice.finish_turn);
            assert!(voice.next().await.is_none());
        }
    }

    #[tokio::test(start_paused = true)]
    async fn stalled_worker_preserves_buffered_audio_but_skips_later_segments() {
        let mut voice = Narration::with_synthesizer(|text, tx| async move {
            let data = [text.as_bytes()[0], 0];
            stream(&mut data.as_slice(), 8000, tx).await?;
            std::future::pending().await
        });
        assert!(voice.append("Alpha.".into()));
        assert!(voice.append("Bravo.".into()));
        voice.seal();
        timeout(Duration::from_secs(101), &mut voice.worker)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(voice.next().await.unwrap().samples, [i16::from(b'A')]);
        assert!(voice.next().await.is_none());
        assert!(voice.finish_turn);
    }

    #[tokio::test(start_paused = true)]
    async fn prefetch_is_serial_bounded_and_cancelled_on_drop() {
        let (started, mut events) = mpsc::channel(3);
        let mut voice = Narration::with_synthesizer(move |text, tx| {
            let started = started.clone();
            async move {
                started.try_send(text).unwrap();
                let data = vec![0; 320 * 2 * (PREFETCH_FRAMES + 1)];
                stream(&mut data.as_slice(), 8000, tx).await
            }
        });
        for text in ["First.", "Second.", "Third."] {
            assert!(voice.append(text.into()));
        }
        voice.seal();
        assert_eq!(events.recv().await.as_deref(), Some("First."));
        assert_eq!(voice.audio.len(), PREFETCH_FRAMES);
        assert!(events.try_recv().is_err());
        voice.next().await.unwrap();
        // One freed slot lets the first helper finish. The second starts
        // before playback drains, but cannot exceed the same PCM bound.
        assert_eq!(events.recv().await.as_deref(), Some("Second."));
        assert_eq!(voice.audio.len(), PREFETCH_FRAMES);
        drop(voice);
        assert!(timeout(Duration::from_secs(1), events.recv())
            .await
            .unwrap()
            .is_none());
    }

    #[tokio::test]
    async fn empty_feed_and_rejected_one_shot_drain_without_a_helper() {
        let mut voice = Narration::open("auto", None);
        assert!(!voice.finish_turn);
        voice.seal();
        assert!(voice.finish_turn);
        assert!(voice.next().await.is_none());

        let mut voice = Narration::start(String::new(), "auto", None);
        assert!(voice.finish_turn);
        voice.finish_turn = false;
        voice.seal();
        assert!(voice.next().await.is_none());
        assert!(!voice.finish_turn);
    }

    #[tokio::test]
    async fn missing_odd_and_invalid_audio_fall_back_to_text() {
        for (rate, pcm) in [
            (16000, vec![]),
            (16000, vec![1, 0, 1]),
            (0, vec![1, 0]),
            (12345, vec![1, 0]),
        ] {
            let (tx, mut rx) = mpsc::channel(1);
            assert!(stream(&mut pcm.as_slice(), rate, tx).await.is_err());
            assert!(rx.try_recv().is_err());
        }
    }
}
