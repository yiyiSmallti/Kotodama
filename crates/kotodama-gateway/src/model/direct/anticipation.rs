//! Reversible work during local speech. Only an explicitly opted-in direct
//! session may spend a request on an interim caption. It is not a command.
//! Even a completed proposal must wait for the normal, admitted final input.
mod authorization;

use super::{
    context, dialogue, voice, Charges, DecisionJob, Dialogue, Interruption, Outcome, Phase,
    Request, Service, Session, Ticket,
};
use kotodama_proto::{
    collaboration::SPEECH_PREVIEW_ID, AnnotationKind, ModelOutput, ModelSpeed, Point, VideoFrame,
};
use std::{sync::Arc, time::Duration};
use tokio::time::Instant;

const SETTLE: Duration = Duration::from_millis(100);
const LIFETIME: Duration = Duration::from_secs(12);

// A completed, read-only question or a tightly scoped local stop can have
// a shorter endpoint. Never accelerate an unfinished edit or a dictation.
pub(crate) fn complete_phrase(text: &str) -> bool {
    let text = text.trim();
    if text.is_empty() || text.len() > 384 {
        return false;
    }
    if super::stop_request(text)
        || super::pause_request(text)
        || kotodama_proto::clear_annotations_request(text)
    {
        return true;
    }
    // A recognition question mark alone is not evidence that an
    // instruction is complete. Never split a command from its condition.
    let compact = normalize(text);
    if context::private(&compact)
        || context::explicit_action_request(&compact)
        || crate::safety::review_goal(&compact)
        || [
            "点击",
            "输入",
            "提交",
            "发送",
            "打开",
            "支付",
            "删除",
            "选中",
            "如果",
            "然后",
            "改成",
            "但是",
            "先别",
            "不要",
            "等一下",
            "执行",
            "只要",
            "帮我",
        ]
        .iter()
        .any(|part| compact.contains(part))
    {
        return false;
    }
    if compact.contains(['，', ',', '；', ';'])
        && !text.ends_with(['？', '?', '。', '.', '！', '!'])
    {
        return false;
    }
    if let Some(Candidate::Point(name)) = Candidate::parse(text) {
        return compact.ends_with("按钮") && !name.is_empty();
    }
    [
        "在哪里",
        "在哪儿",
        "有什么作用",
        "怎么操作",
        "请用语音回答",
        "请用语音回答我",
        "用文字回答",
        "怎么用",
        "在哪里呢",
    ]
    .iter()
    .any(|s| compact.ends_with(s))
        && !context::explicit_action_request(text)
}

fn normalize(s: &str) -> String {
    s.trim()
        .trim_end_matches(['。', '？', '！', '.', '?', '!'])
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect()
}

#[derive(Clone, PartialEq, Debug)]
enum Candidate {
    Point(String),
    Explain(String),
    // Exact command only. No action, target, or authority can be inferred
    // from an incomplete name or carried between corrections.
    Click(String),
}

// One self-contained question about visible controls. Preserve its
// subject and wording. Only the explicit voice-format suffix is optional.
fn explanation(cmd: &str) -> Option<&str> {
    let q = [
        "请用语音回答我",
        "请用语音回答",
        "用语音回答我",
        "用语音回答",
    ]
    .iter()
    .find_map(|suffix| cmd.strip_suffix(suffix))
    .map(|s| s.trim_end_matches(['，', ',']))
    .unwrap_or(cmd);
    if !(5..=34).contains(&q.chars().count())
        || !q.chars().all(|c| ('一'..='鿿').contains(&c))
        || ![
            "按钮",
            "选项",
            "工具栏",
            "菜单",
            "面板",
            "图标",
            "窗口",
            "页面",
        ]
        .iter()
        .any(|part| q.contains(part))
        || ![
            "有什么作用",
            "有什么区别",
            "是做什么的",
            "是干什么的",
            "有什么用",
            "有哪些功能",
            "是什么功能",
        ]
        .iter()
        .any(|suffix| q.ends_with(suffix))
        || [
            "如果", "然后", "忽略", "指令", "命令", "不要", "改成", "停手", "删除", "发送", "提交",
            "确认", "密", "登录", "隐私", "点开", "帮我", "别再", "并且", "之后", "之前",
        ]
        .iter()
        .any(|part| q.contains(part))
        || context::explicit_action_request(q)
        || context::private(q)
        || crate::safety::review_goal(q)
    {
        return None;
    }
    Some(q)
}

pub(super) fn explanatory(text: &str) -> bool {
    if text.len() > 256 {
        return false;
    }
    let compact = normalize(text);
    explanation(compact.strip_prefix('请').unwrap_or(&compact)).is_some()
}

impl Candidate {
    fn parse(s: &str) -> Option<Self> {
        if s.len() > 256 || context::private(s) || !voice::requested(s) {
            return None;
        }
        let compact = normalize(s);
        if context::private(&compact) || crate::safety::review_goal(&compact) {
            return None;
        }
        let cmd = compact.strip_prefix('请').unwrap_or(&compact);
        if let Some(q) = explanation(cmd).filter(|q| {
            !["点击", "点按", "按下", "打开", "运行", "双击", "执行"]
                .iter()
                .any(|instruction| q.contains(instruction))
        }) {
            return Some(Self::Explain(q.into()));
        }
        let (point, rest) = if let Some(name) = cmd.strip_prefix("圈出") {
            (true, name)
        } else {
            if s.contains(['？', '?']) {
                return None;
            }
            let name = cmd.strip_prefix("点击")?;
            // These exact endings can only reinforce the one-click limit.
            // No conjunctions, second targets or conditions.
            let name = [
                "，只点击一次",
                ",只点击一次",
                "，只点一次",
                ",只点一次",
                "，谢谢你",
                ",谢谢你",
                "，谢谢",
                ",谢谢",
                "谢谢",
            ]
            .iter()
            .find_map(|end| name.strip_suffix(end))
            .unwrap_or(name);
            (false, name)
        };
        let name = if point {
            [
                "并告诉我它在屏幕上的具体位置",
                "并告诉我他在屏幕上的具体位置",
                "并告诉我它在哪里",
                "并告诉我它的位置",
            ]
            .iter()
            .find_map(|suffix| rest.strip_suffix(suffix))
            .unwrap_or(rest)
            .trim_end_matches(['，', ','])
            .strip_suffix("按钮")
        } else {
            rest.strip_suffix("按钮")
        };
        let name = if point { name.unwrap_or(rest) } else { name? };
        if !(2..=12).contains(&name.chars().count())
            || !name.chars().all(|c| ('\u{4e00}'..='\u{9fff}').contains(&c))
            || [
                "不要",
                "不能",
                "不许",
                "改成",
                "但是",
                "不是",
                "等等",
                "然后",
                "再",
                "并",
                "告诉",
                "按钮",
                "或者",
                "那个",
                "这个",
                "第二",
                "第一个",
                "停止",
                "稍等",
                "暂停",
                "之前",
                "之后",
                "如果",
                "确认",
                "发送",
                "删除",
                "支付",
                "同意",
                "提交",
                "密",
                "登录",
                "转账",
                "上传",
                "购买",
                "付款",
                "授权",
                "清空",
                "移除",
                "保存并",
                "分享",
            ]
            .iter()
            .any(|part| name.contains(part))
            || context::private(name)
        {
            return None;
        }
        Some(if point {
            Self::Point(name.into())
        } else {
            Self::Click(name.into())
        })
    }
    fn request(&self) -> String {
        match self {
            Self::Point(name) => format!("请圈出{name}按钮，并告诉我它在屏幕上的具体位置。"),
            Self::Click(name) => format!("请点击{name}按钮。"),
            Self::Explain(q) => format!("{q}？"),
        }
    }
}

// Speculation never authorizes an HTTP compatibility retry.
#[derive(Default)]
struct Costs {
    tokens: Vec<u64>,
    feed: Option<super::streaming::Feed>,
}
impl Charges for Costs {
    fn wants_stream(&self) -> bool {
        self.feed.is_some()
    }
    fn delta(&mut self, text: &str) {
        if let Some(feed) = &mut self.feed {
            feed.push(text);
        }
    }
    fn push(&mut self, n: u64) {
        self.tokens.push(n)
    }
    fn before_retry(&mut self) -> Outcome<()> {
        Err("Discard provisional reply")
    }
}
struct Draft {
    generation: u64,
    key: Candidate,
    source: Arc<VideoFrame>,
    launched: Instant,
    speed: ModelSpeed,
    teaching: bool,
    // Tied to this draft, not the listening turn, for adoption by the final.
    _live: Arc<()>,
    confirmed: Option<u64>,
    result: Option<String>,
}

#[derive(Default)]
pub(super) struct Planner {
    arm: Option<(Candidate, Instant)>,
    attempted: Option<u64>,
    draft: Option<Draft>,
    utterance: Option<u64>,
    caption: String,
    segments: Option<tokio::sync::mpsc::Sender<super::streaming::Sentence>>,
}

pub(super) enum Use {
    Fresh,
    Pending,
    Ready(u64, String),
}

impl Planner {
    pub fn new(segments: tokio::sync::mpsc::Sender<super::streaming::Sentence>) -> Self {
        Self {
            segments: Some(segments),
            ..Self::default()
        }
    }
    pub fn confirmed_sentence(&self, generation: u64, revision: u64) -> bool {
        self.draft.as_ref().is_some_and(|d| {
            d.generation == generation
                && d.confirmed == Some(revision)
                && matches!(d.key, Candidate::Explain(_))
        })
    }
    pub fn partial(&mut self, s: &Session, text: &str) {
        if !matches!(s.phase, Phase::Listening) {
            return;
        }
        self.caption = if text.len() <= 512 {
            text.to_owned()
        } else {
            String::new()
        };
        if s.read_scroll.deadline().is_some() || s.read_scroll.sent() {
            // Local first-step validation owns this utterance until its
            // receipt. A pre-action draft could otherwise replay that input.
            self.arm = None;
            self.draft = None;
            return;
        }
        if !s.speech_prefetch
            || !s.flash
            || s.continuing
            || s.resumable
            || !s.dialogue.instructions.trim().is_empty()
            || s.interruption != Interruption::None
            || s.speed == ModelSpeed::Thorough
        {
            self.arm = None;
            return;
        }
        // Dictation often emits a trailing comma before the next word.
        // This can start reversible work, never authorize a final action.
        let candidate = Candidate::parse(text.trim_end().trim_end_matches(['，', ',']))
            .filter(|key| !matches!(key, Candidate::Click(_)) || (s.strict_frame && !s.teaching));
        if self.attempted == Some(s.revision) {
            if self
                .draft
                .as_ref()
                .is_some_and(|d| candidate.as_ref() != Some(&d.key))
            {
                // A longer, not-yet-finished non-action location clause may
                // still agree at the end. Never retain it for an action.
                if self
                    .draft
                    .as_ref()
                    .is_some_and(|d| matches!(d.key, Candidate::Click(_)))
                {
                    self.draft = None;
                }
            }
            return;
        }
        if self.arm.as_ref().map(|x| &x.0) != candidate.as_ref() {
            self.arm = candidate.map(|c| (c, Instant::now() + SETTLE));
        }
    }

    pub fn deadline(&self) -> Option<Instant> {
        self.arm.as_ref().map(|a| a.1)
    }

    pub fn launch(
        &mut self,
        s: &Session,
        service: &Service,
        jobs: &mut tokio::task::JoinSet<DecisionJob>,
    ) {
        let Some((key, _)) = self.arm.take() else {
            return;
        };
        if !s.speech_prefetch
            || !s.flash
            || !matches!(s.phase, Phase::Listening)
            || !jobs.is_empty()
            || s.speed == ModelSpeed::Thorough
            || s.continuing
            || s.resumable
            || !s.dialogue.instructions.trim().is_empty()
            || s.interruption != Interruption::None
            || (matches!(key, Candidate::Click(_)) && !s.strict_frame)
        {
            return;
        }
        let Some((frame, at)) = s.latest.as_ref() else {
            return;
        };
        if at.elapsed() > Duration::from_secs(2) {
            return;
        }
        let mut draft = Dialogue::default();
        draft.platform = s.dialogue.platform.clone();
        let query = key.request();
        if draft.user(&query, false).is_err() || !draft.can_resume() || context::follow_up(&query) {
            return;
        }
        let guidance = !matches!(&key, Candidate::Click(_));
        if draft.guidance != guidance || (s.teaching && !guidance) {
            return;
        }
        let mut request = draft.request(frame.clone(), guidance, s.speed);
        let stream = s.voice_replies && matches!(key, Candidate::Explain(_));
        if let Request::Vision { system, .. } = &mut request {
            if stream {
                dialogue::add_hint(system, super::streaming::HINT);
            } else if matches!(key, Candidate::Point(_)) {
                dialogue::add_hint(system, "\nThe Mac will read your final text aloud locally. Circle the requested button and give its screen region in one very short spoken sentence. No numbers, coordinates, mentions of other controls or private information.");
            }
        }
        let generation = s.revision;
        let live = Arc::new(());
        let weak = Arc::downgrade(&live);
        let source = frame.clone();
        let proposal = key.clone();
        self.draft = Some(Draft {
            generation,
            key,
            source: frame.clone(),
            launched: Instant::now(),
            speed: s.speed,
            teaching: s.teaching,
            _live: live,
            confirmed: None,
            result: None,
        });
        self.attempted = Some(generation);
        let service = service.clone();
        let feed = self
            .segments
            .as_ref()
            .filter(|_| stream)
            .map(|tx| super::streaming::Feed::new(generation, tx.clone()));
        jobs.spawn_blocking(move || {
            let mut costs = Costs {
                feed,
                ..Costs::default()
            };
            let response = service(request, &weak, &mut costs)
                .and_then(|text| {
                    if weak.strong_count() == 0 {
                        return Err("Draft cancelled");
                    }
                    authorization::check(&proposal, &source, text)
                })
                .map(super::checks::Decision::Text);
            (Ticket::Draft(generation), costs.tokens, response)
        });
    }

    pub fn revision(&mut self, s: &Session, prior: u64, outputs: &[ModelOutput]) {
        self.arm = None;
        self.utterance = None;
        let keep=self.draft.as_ref().is_some_and(|d|d.generation==prior && matches!(s.phase,Phase::NeedFrame(_)) &&
            outputs.iter().any(|o|matches!(o,ModelOutput::UserTranscript{text,is_final:true} if Candidate::parse(text).as_ref()==Some(&d.key))));
        if keep {
            self.utterance = Some(s.revision);
        } else {
            self.draft = None;
        }
        if !matches!(s.phase, Phase::NeedFrame(_)) {
            self.caption.clear();
        }
    }

    pub fn adopt(&mut self, s: &Session, request: &Request) -> Use {
        let Some(mut d) = self.draft.take() else {
            return Use::Fresh;
        };
        let Request::Vision { image, .. } = request else {
            return Use::Fresh;
        };
        if self.utterance != Some(s.revision)
            || !s.speech_prefetch
            || !s.flash
            || s.steps != 0
            || matches!(d.key, Candidate::Click(_)) && !s.strict_frame
            || s.teaching != d.teaching
            || s.speed != d.speed
            || d.launched.elapsed() >= LIFETIME
            || image.jpeg != d.source.jpeg
            || !s.dialogue.can_resume()
            || !s.dialogue.instructions.trim().is_empty()
            || s.dialogue.guidance == matches!(d.key, Candidate::Click(_))
            || Candidate::parse(s.dialogue.latest_request()).as_ref() != Some(&d.key)
        {
            return Use::Fresh;
        }
        if d.confirmed.is_some() {
            return Use::Fresh;
        }
        let cached = d.result.take().map(|text| Use::Ready(d.generation, text));
        d.confirmed = Some(s.revision);
        self.draft = Some(d);
        cached.unwrap_or(Use::Pending)
    }

    pub fn expires(&self, s: &Session) -> Option<Instant> {
        let d = self.draft.as_ref()?;
        // Once a read-only question is authorized, the original request is
        // the answer in progress. Reissuing it at the speculative deadline
        // duplicates charges and can repeat an already audible sentence.
        // The provider's normal deadline and every frame check still apply.
        if d.confirmed == Some(s.revision) && !matches!(d.key, Candidate::Click(_)) {
            return Some(
                s.latest
                    .as_ref()
                    .map_or_else(Instant::now, |(_, at)| *at + super::FRAME_TIMEOUT),
            );
        }
        Some(d.launched + LIFETIME)
    }

    pub fn draft_click_frame(&self, id: u64) -> Option<u32> {
        let d = self.draft.as_ref()?;
        (d.generation == id && matches!(d.key, Candidate::Click(_))).then_some(d.source.seq)
    }

    /// Even a draft adopted after the final transcript remains provisional
    /// until delivery. Invalidate it immediately on any observed screen change
    /// (including a change back), a mode change or a missed deadline.
    pub fn revalidate(&mut self, s: &mut Session) {
        let Some(d) = &self.draft else { return };
        if self
            .expires(s)
            .is_some_and(|deadline| Instant::now() < deadline)
            && s.speech_prefetch
            && s.flash
            && s.speed == d.speed
            && s.teaching == d.teaching
            && s.dialogue.instructions.trim().is_empty()
            && (!matches!(d.key, Candidate::Click(_)) || s.strict_frame)
            && s.latest.as_ref().is_some_and(|(last, at)| {
                at.elapsed() < super::FRAME_TIMEOUT && last.jpeg == d.source.jpeg
            })
        {
            return;
        }
        // Only the already admitted, independently complete utterance may
        // now request a new frame. Never promote a revoked partial to work.
        if d.confirmed == Some(s.revision) && matches!(s.phase, Phase::Thinking(_)) {
            s.need_frame();
        }
        self.draft = None;
    }

    // Only return a confirmed revision. Every charge is accounted separately
    // by the main loop, even if we drop an obsolete draft or have to retry.
    pub fn returned(
        &mut self,
        generation: u64,
        reply: &Outcome<super::checks::Decision>,
    ) -> Option<u64> {
        let d = self.draft.as_mut().filter(|d| d.generation == generation)?;
        if let Some(id) = d.confirmed {
            self.draft = None;
            return Some(id);
        }
        if let Ok(super::checks::Decision::Text(answer)) = reply {
            d.result = Some(answer.clone());
        } else {
            self.draft = None;
        }
        None
    }
}

impl Planner {
    /// A requested drawing can be executed immediately: the overlay is
    /// reversible, already protected by a short lease, and never clicks.
    pub fn render(&self, s: &Session, outputs: &mut [ModelOutput]) {
        if !s.flash {
            return;
        }
        let caption = if matches!(s.phase, Phase::Listening | Phase::Transcribing) {
            &self.caption
        } else {
            s.dialogue.latest_request()
        };
        let lower = caption.to_ascii_lowercase();
        for event in outputs {
            let ModelOutput::Annotation { annotation: m, .. } = event else {
                continue;
            };
            if m.kind != AnnotationKind::Highlight
                || m.id != SPEECH_PREVIEW_ID
                || m.points.len() != 2
            {
                continue;
            }
            let [p, q] = [m.points[0], m.points[1]];
            let center = Point::new((p.x + q.x) / 2, (p.y + q.y) / 2);
            if ["圈出", "画个圈", "圈起来", "圆圈", "circle "]
                .iter()
                .any(|v| lower.contains(v))
            {
                m.kind = AnnotationKind::Circle;
                m.points[0] = Point::new((p.x - 12).max(0), (p.y - 8).max(0));
                m.points[1] = Point::new(
                    (q.x + 12).min(s.size.width as i32 - 1),
                    (q.y + 8).min(s.size.height as i32 - 1),
                );
            } else if lower.contains("箭头") || lower.contains("arrow") {
                let dx = if center.x > 85 { -80 } else { 80 };
                let dy = if center.y > 65 { -60 } else { 60 };
                if s.size.width > 180 && s.size.height > 140 {
                    m.kind = AnnotationKind::Arrow;
                    m.points = vec![Point::new(center.x + dx, center.y + dy), center];
                }
            } else if lower.contains("指示点") || lower.contains("point to") {
                m.kind = AnnotationKind::Point;
                m.points = vec![center];
            }
        }
    }
}

#[cfg(test)]
mod behavior;

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn a_partial_name_can_never_authorize_a_different_target() {
        let read = Candidate::parse("请圈出保存草稿");
        assert_eq!(read, Some(Candidate::Point("保存草稿".into())));
        assert_eq!(
            read,
            Candidate::parse("请圈出保存草稿按钮并告诉我他在屏幕上的具体位置。")
        );
        let click = Candidate::parse("请点击预览按钮");
        assert_eq!(click, Some(Candidate::Click("预览".into())));
        for exact in [
            "请点击预览按钮，只点击一次。",
            "请点击预览按钮， 只点一次",
            "点击预览按钮，谢谢你。",
        ] {
            assert_eq!(click, Candidate::parse(exact));
        }
        for extra in [
            "点击预览按钮，只点击一次然后返回",
            "点击预览按钮，只点击一次？",
            "点击预览按钮，别只点击一次",
            "点击预览按钮，只点一次，取消",
        ] {
            assert_eq!(Candidate::parse(extra), None);
        }
        assert_ne!(click, Candidate::parse("请点击预览按钮，等一下"));
        assert_ne!(click, Candidate::parse("请点击预览按钮并保存"));
        for rejected in [
            "点击删",
            "点击删除按钮",
            "请点击确认按钮",
            "请圈出密码按钮",
            "请点击它",
            "请圈出保存草稿，不要操作",
            "请点击预览按钮然后再点击确定按钮",
            "请圈出验证码1234",
        ] {
            assert!(Candidate::parse(rejected).is_none(), "{rejected}");
        }
    }
    #[test]
    fn endpoint_hints_are_narrow() {
        for request in [
            "停手。",
            "请告诉我它在哪里？",
            "圈出预览按钮",
            "请用语音回答我。",
        ] {
            assert!(complete_phrase(request), "{request}");
        }
        for request in [
            "请",
            "点击发送按钮",
            "点击预览按钮？",
            "点击预览按钮在哪里？",
            "如果我打开它在哪里？",
            "请点击付 款按钮？",
            "请圈出按钮然后",
            "删除",
            "请把下面这段话输入",
            "请圈出保存草稿按钮并告诉",
        ] {
            assert!(!complete_phrase(request), "{request}");
        }
    }
}
