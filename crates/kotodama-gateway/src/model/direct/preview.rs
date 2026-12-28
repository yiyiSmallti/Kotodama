//! A transient local hint while dictating and waiting for the direct model. No API call and no input events.
//! Never reuse these positions to execute an action.
mod targeting;
#[cfg(test)]
mod targeting_tests;

use std::{sync::Arc, time::Duration};

use kotodama_ocr::Line;
use kotodama_proto::{Annotation, AnnotationKind, ModelOutput, Point, VideoFrame};
use tokio::{task::JoinSet, time::Instant};

use super::{context, Phase, Session};
use targeting::{caption, Labels};

use kotodama_proto::collaboration::SPEECH_PREVIEW_ID as ID;

const REFRESH: Duration = Duration::from_secs(1);
const OCR_INTERVAL: Duration = Duration::from_millis(350);
// Cold Vision can take well over ten seconds. The native worker owns SLOT
// until it exits anyway; keep its receiver alive without delaying the turn.
// Even a successful result still needs a fresh, identical frame in ready().
const OCR_TIMEOUT: Duration = Duration::from_secs(20);
const MAX_RECHECKS: u8 = 6;

// Previews and numeric readback share the slot so that optional Vision
// requests cannot pile up, even when the caller has stopped waiting.
pub(super) static SLOT: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(1);

// Warm at most once per process, without taking the permit from the first
// real request. No frame or recognition result is shared with this job.
#[cfg(target_os = "macos")]
pub(super) fn warm_up() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let _ = std::thread::Builder::new()
            .name("local-vision-warmup".into())
            .spawn(|| {
                let blank = kotodama_media::RawFrame::solid(320, 160, [255; 3]);
                let jpeg = kotodama_media::encode_jpeg(&blank.to_rgb_scaled(blank.size()), 80);
                let _ = kotodama_ocr::recognize(&jpeg, blank.width, blank.height);
            });
    });
}

type Hint<T = Labels> = (u64, Arc<VideoFrame>, Option<T>);

// Synthetic fixtures outside this module inject lines without using Vision.
#[cfg(test)]
impl From<Vec<Line>> for Labels {
    fn from(lines: Vec<Line>) -> Self {
        Self::new(&lines)
    }
}

#[derive(Default)]
pub(super) struct Preview {
    // Deterministic worker tests supply their own semaphore. A system
    // Native recognition in another test may own the process slot for seconds.
    #[cfg(test)]
    worker_slot: Option<&'static tokio::sync::Semaphore>,
    pub jobs: JoinSet<Option<Hint>>,
    caption: String,
    cache: Option<(Arc<VideoFrame>, Labels)>,
    tracked: Option<(String, usize)>,
    rechecks: u8,
    retry_at: Option<Instant>,
    generation: u64,
    shown: Option<(Annotation, Instant)>,
    last: Option<Instant>,
    requested: bool,
}

fn same_image(session: &Session, frame: &Arc<VideoFrame>) -> bool {
    session.latest.as_ref().is_some_and(|(now, at)| {
        at.elapsed().as_secs() < 3 && (Arc::ptr_eq(frame, now) || frame.jpeg == now.jpeg)
    })
}

// A partial “不要操” may complete as “不要操作”. Only hold the existing
// mark for the same label. An incomplete restriction cannot create a hint.
fn partial_restriction(text: &str) -> Option<String> {
    if text.len() > 512 {
        return None;
    }
    ["不要", "不要操", "不要点", "别点"]
        .iter()
        .find_map(|suffix| {
            text.trim_end()
                .strip_suffix(suffix)
                .and_then(|s| caption(&format!("{s}不要操作")))
        })
}

#[cfg(test)]
fn candidate(text: &str) -> bool {
    caption(text).is_some()
}

/// For other display-only consumers with fresh OCR. Build on their worker,
/// just as prepare() does for the streaming preview.
#[cfg(any(target_os = "macos", test))]
pub(super) fn target(text: &str, lines: &[Line]) -> Option<Annotation> {
    let text = caption(text)?;
    Labels::new(lines).resolve(&text).map(|(_, _, mark)| mark)
}

impl Preview {
    /// Read after refresh(); this borrows only a currently visible mark.
    pub(super) fn anchor(&self) -> Option<&Annotation> {
        let (mark, at) = self.shown.as_ref()?;
        (at.elapsed() < Duration::from_millis(mark.ttl_ms.into())).then_some(mark)
    }

    pub fn clear(&mut self, session: &Session, out: &mut Vec<ModelOutput>) {
        self.generation = self.generation.wrapping_add(1);
        self.requested = false;
        self.retry_at = None;
        self.rechecks = 0;
        self.tracked = None;
        self.caption.clear();
        self.cache = None;
        self.hide(session, out);
    }

    fn hide(&mut self, session: &Session, out: &mut Vec<ModelOutput>) {
        if self.shown.take().is_none() {
            return;
        }
        // Put the replacement on the wire first. Never clear other marks,
        // or leave the clear behind a turn_done, action or error.
        let at = out
            .iter()
            .position(|m| {
                !matches!(
                    m,
                    ModelOutput::Annotation { .. } | ModelOutput::UserTranscript { .. }
                )
            })
            .unwrap_or(out.len());
        out.insert(
            at,
            ModelOutput::Annotation {
                annotation: Annotation {
                    id: ID.into(),
                    kind: AnnotationKind::Clear,
                    ..Default::default()
                },
                after_interrupt: session.interrupt,
            },
        );
    }

    fn watching(&self, session: &Session) -> bool {
        if session.read_scroll.sent() {
            return false;
        }
        matches!(session.phase, Phase::Listening | Phase::Transcribing)
            || !self.caption.is_empty()
                && matches!(session.phase, Phase::NeedFrame(_) | Phase::Thinking(_))
    }

    // The final transcript advances the request revision, but still belongs to
    // this utterance. Revalidate its target before carrying any hint forward.
    pub fn revised(&mut self, session: &Session, out: &mut Vec<ModelOutput>) {
        if matches!(session.phase, Phase::NeedFrame(_)) {
            if let Some(text) = out.iter().find_map(|o| match o {
                ModelOutput::UserTranscript {
                    text,
                    is_final: true,
                } => caption(text),
                _ => None,
            }) {
                self.rechecks = 0;
                if self.caption != text {
                    self.tracked = None;
                }
                self.caption = text;
                if self.cache.is_none() {
                    self.request(session);
                }
                self.display(session, out);
                return;
            }
        }
        self.clear(session, out);
        self.request(session);
    }

    pub fn deadline(&self) -> Option<Instant> {
        self.shown
            .as_ref()
            .map(|(_, time)| *time + REFRESH)
            .or(self.retry_at)
    }

    pub fn refresh(&mut self, session: &Session, out: &mut Vec<ModelOutput>) {
        if !self.watching(session) {
            self.clear(session, out);
            return;
        }
        if let Some((frame, _)) = &mut self.cache {
            if same_image(session, frame) {
                // Compare each new JPEG just once, even on the audio path.
                if let Some((now, _)) = &session.latest {
                    if !Arc::ptr_eq(frame, now) {
                        *frame = now.clone();
                    }
                }
            } else {
                // Invalidate even a still-running read. Keep the final caption
                // and identity across the move, never the old rectangle.
                self.generation = self.generation.wrapping_add(1);
                self.cache = None;
                self.hide(session, out);
                if !self.caption.is_empty() {
                    self.request(session);
                }
            }
        }
        if self.requested {
            self.prepare(session);
        }
        if let Some((annotation, at)) = &mut self.shown {
            if at.elapsed() >= REFRESH {
                if self.caption.is_empty() {
                    self.hide(session, out);
                    return;
                }
                *at = Instant::now();
                out.push(ModelOutput::Annotation {
                    annotation: annotation.clone(),
                    after_interrupt: session.interrupt,
                });
            }
        }
    }

    fn display(&mut self, session: &Session, out: &mut Vec<ModelOutput>) {
        let Some((frame, labels)) = &self.cache else {
            return;
        };
        let Some((name, count, annotation)) =
            labels.resolve(&self.caption).filter(|(name, count, _)| {
                same_image(session, frame)
                    && self
                        .tracked
                        .as_ref()
                        .is_none_or(|(old, n)| old == name && n == count)
            })
        else {
            self.hide(session, out);
            return;
        };
        self.tracked = Some((name.to_owned(), count));
        if self.anchor() == Some(&annotation) {
            return;
        }
        self.shown = Some((annotation.clone(), Instant::now()));
        out.push(ModelOutput::Annotation {
            annotation,
            after_interrupt: session.interrupt,
        });
    }

    pub fn partial(&mut self, session: &Session, text: &str, out: &mut Vec<ModelOutput>) {
        if !matches!(session.phase, Phase::Listening | Phase::Transcribing) {
            return;
        }
        let Some(text) = caption(text) else {
            let keep = self.anchor().is_some()
                && self.cache.as_ref().is_some_and(|(frame, labels)| {
                    same_image(session, frame)
                        && partial_restriction(text)
                            .and_then(|prefix| labels.resolve(&prefix))
                            .is_some_and(|(_, _, mark)| Some(&mark) == self.anchor())
                });
            self.caption.clear();
            if !keep {
                self.tracked = None;
                self.hide(session, out);
            }
            return;
        };
        if self.caption != text {
            self.tracked = None;
        }
        self.caption = text;
        if self.cache.is_some() {
            self.display(session, out);
        } else {
            self.request(session);
        }
    }

    // Begin loading Vision at speech onset, not when the last syllable
    // of a target arrives. Display only if the latest caption has one match.
    pub fn request(&mut self, session: &Session) {
        self.requested = cfg!(target_os = "macos")
            && match session.phase {
                Phase::Listening | Phase::Transcribing => session.speech.has_stream(),
                // Local dictation has already closed its stream by this point.
                Phase::NeedFrame(_) | Phase::Thinking(_) => {
                    !self.caption.is_empty() && self.rechecks < MAX_RECHECKS
                }
                _ => false,
            };
        if !self.requested {
            self.retry_at = None;
        }
    }

    // A speech start can precede video, or overlap warmup / a previous
    // utterance. Remember one request, not a queue of old screenshots.
    // The loop retries it on audio, video and worker completion.
    fn prepare(&mut self, session: &Session) {
        if self.retry_at.is_some_and(|at| at > Instant::now()) {
            return;
        }
        self.retry_at = None;
        if !self.jobs.is_empty() {
            return;
        }
        let Some((frame, at)) = &session.latest else {
            return;
        };
        if at.elapsed().as_secs() >= 3 {
            return;
        }
        if let Some(at) = self
            .last
            .map(|t| t + OCR_INTERVAL)
            .filter(|t| *t > Instant::now())
        {
            // A final changed frame can be the last event before the model
            // replies. Wake once after throttling even if no more video arrives.
            self.retry_at = Some(at);
            return;
        }
        // Vision can spend seconds loading system resources. Don't queue
        // work, block cancellation, or hold up Tokio shutdown on a cold start.
        #[cfg(not(test))]
        let worker = &SLOT;
        #[cfg(test)]
        let worker = self.worker_slot.unwrap_or(&SLOT);
        let Ok(slot) = worker.try_acquire() else {
            self.retry_at = Some(Instant::now() + OCR_INTERVAL);
            return;
        };
        self.requested = false;
        if matches!(session.phase, Phase::NeedFrame(_) | Phase::Thinking(_)) {
            self.rechecks += 1;
        }
        // Track the observed image immediately. This also covers failed reads,
        // timeouts and changes while the native worker is still running.
        self.cache = Some((frame.clone(), Labels::default()));
        self.last = Some(Instant::now());
        let generation = self.generation;
        let frame = frame.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        if std::thread::Builder::new()
            .name("speech-hint".into())
            .spawn(move || {
                #[cfg(target_os = "macos")]
                let lines =
                    kotodama_ocr::recognize(&frame.jpeg, frame.width.into(), frame.height.into())
                        .ok();
                #[cfg(not(target_os = "macos"))]
                let lines: Option<Vec<Line>> = None;
                let labels = lines.as_deref().map(Labels::new);
                drop(slot);
                let _ = tx.send((generation, frame, labels));
            })
            .is_err()
        {
            return;
        }
        self.jobs
            .spawn(async move { tokio::time::timeout(OCR_TIMEOUT, rx).await.ok()?.ok() });
    }

    pub fn ready(
        &mut self,
        session: &Session,
        result: Hint<impl Into<Labels>>,
        out: &mut Vec<ModelOutput>,
    ) {
        let (generation, frame, Some(lines)) = result else {
            return;
        };
        if self.generation != generation || !self.watching(session) || !same_image(session, &frame)
        {
            return;
        }
        self.requested = false;
        self.retry_at = None;
        self.cache = Some((frame, lines.into()));
        self.display(session, out);
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::{frame, session};
    use super::*;

    // Each fixture tests the same one-permit limit without racing other
    // consumers (readback, paging, and the system speech warm-up).

    #[tokio::test]
    async fn late_frame_or_busy_worker_defers_one_hint_and_end_cancels_it() {
        let mut state = session();
        state.phase = Phase::Listening;
        let mut p = Preview {
            requested: true,
            ..Preview::default()
        };
        let mut out = vec![];
        p.refresh(&state, &mut out);
        assert!(p.requested && p.jobs.is_empty());
        p.jobs.spawn(std::future::pending());
        state.frame(frame(1));
        p.refresh(&state, &mut out);
        assert!(p.requested && p.jobs.len() == 1);
        let stale = (
            p.generation,
            state.latest.as_ref().unwrap().0.clone(),
            Some(vec![]),
        );
        state.phase = Phase::Idle;
        p.refresh(&state, &mut out);
        assert!(!p.requested);
        state.phase = Phase::Listening;
        p.ready(&state, stale, &mut out);
        assert!(out.is_empty() && p.cache.is_none());
    }

    #[tokio::test]
    async fn deferred_preview_uses_the_current_frame_once_and_drops_it_on_change() {
        static WORKER: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(1);
        let mut state = session();
        state.phase = Phase::Listening;
        let mut p = Preview {
            worker_slot: Some(&WORKER),
            requested: true,
            ..Preview::default()
        };
        let mut out = vec![];
        p.refresh(&state, &mut out);
        state.frame(frame(2));
        p.refresh(&state, &mut out);
        assert!(!p.requested && p.jobs.len() == 1);
        // Synthetic fixture bytes don't decode. No real OCR is required.
        let (_, observed, _) = p.jobs.join_next().await.unwrap().unwrap().unwrap();
        assert_eq!(observed.seq, 2);
        p.caption = "保存草稿的按钮在哪里".into();
        let lines = vec![Line {
            text: "保存草稿".into(),
            x: 1,
            y: 1,
            w: 30,
            h: 12,
            confidence: 0.99,
        }];
        p.ready(
            &state,
            (p.generation, observed.clone(), Some(lines.clone())),
            &mut out,
        );
        assert!(
            matches!(&out[..], [ModelOutput::Annotation { annotation, .. }] if annotation.kind == AnnotationKind::Highlight)
        );
        state.frame(frame(3));
        p.refresh(&state, &mut out);
        assert!(
            matches!(out.last(), Some(ModelOutput::Annotation { annotation, .. }) if annotation.kind == AnnotationKind::Clear)
        );
        p.ready(&state, (p.generation, observed, Some(lines)), &mut out);
        assert_eq!(out.len(), 2);
        assert!(p.cache.is_none() && p.jobs.is_empty() && !p.requested);
    }

    fn listening() -> (Session, Preview) {
        let mut state = session();
        state.phase = Phase::Listening;
        state.frame(frame(1));
        let mut p = Preview::default();
        let mut out = vec![];
        p.partial(&state, "请圈出保存草稿按钮", &mut out);
        p.ready(
            &state,
            (
                0,
                state.latest.as_ref().unwrap().0.clone(),
                Some(vec![Line {
                    text: "保存草稿".into(),
                    x: 44,
                    y: 30,
                    w: 47,
                    h: 17,
                    confidence: 0.91,
                }]),
            ),
            &mut out,
        );
        assert!(p.shown.is_some());
        (state, p)
    }

    fn thinking() -> (Session, Preview) {
        let (mut state, mut p) = listening();
        state.phase = Phase::Transcribing;
        let mut out = vec![];
        state
            .transcript("请圈出保存草稿按钮".into(), Some(0.95), &mut out)
            .unwrap();
        p.revised(&state, &mut out);
        assert!(state.request().is_some() && matches!(state.phase, Phase::Thinking(_)));
        assert_eq!(p.anchor().unwrap().points[0], Point::new(44, 30));
        // Exercise the cooldown deterministically without calling Vision.
        p.last = Some(Instant::now());
        (state, p)
    }

    fn draft(x: u32) -> Line {
        Line {
            text: "保存草稿".into(),
            x,
            y: 40,
            w: 60,
            h: 18,
            confidence: 0.97,
        }
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn thinking_worker_coalesces_changes_and_stops_at_its_budget() {
        static WORKER: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(1);
        let (mut state, mut p) = thinking();
        p.worker_slot = Some(&WORKER);
        let mut out = vec![];
        p.rechecks = MAX_RECHECKS - 2;
        p.last = None;
        state.frame(frame(2));
        p.refresh(&state, &mut out);
        assert_eq!(p.jobs.len(), 1);
        for seq in 3..=6 {
            state.frame(frame(seq));
            p.refresh(&state, &mut out);
        }
        assert!(p.requested && p.jobs.len() == 1 && p.anchor().is_none());
        // Malformed fixture JPEGs fail validation before native recognition.
        let (generation, old, _) = p.jobs.join_next().await.unwrap().unwrap().unwrap();
        assert_eq!(old.seq, 2);
        p.ready(&state, (generation, old, Some(vec![draft(100)])), &mut out);
        assert!(p.anchor().is_none());
        p.refresh(&state, &mut out);
        if let Some(deadline) = p.deadline() {
            tokio::time::sleep_until(deadline).await;
            p.refresh(&state, &mut out);
        }
        assert_eq!(p.jobs.len(), 1);
        let (generation, latest, _) = p.jobs.join_next().await.unwrap().unwrap().unwrap();
        assert_eq!(latest.seq, 6);
        p.ready(
            &state,
            (generation, latest, Some(vec![draft(330)])),
            &mut out,
        );
        assert_eq!(p.anchor().unwrap().points[0], Point::new(330, 40));
        assert_eq!(p.rechecks, MAX_RECHECKS);
        state.frame(frame(7));
        p.refresh(&state, &mut out);
        assert!(
            p.anchor().is_none() && !p.requested && p.jobs.is_empty() && p.deadline().is_none()
        );
    }

    #[tokio::test(start_paused = true)]
    async fn thinking_reacquires_only_the_latest_frame_and_clears_before_moving() {
        let (mut state, mut p) = thinking();
        let mut out = vec![];
        let stale_generation = p.generation;
        state.frame(frame(2));
        p.refresh(&state, &mut out);
        assert!(p.anchor().is_none() && p.jobs.is_empty());
        assert!(
            matches!(&out[..], [ModelOutput::Annotation { annotation, .. }]
            if annotation.id == ID && annotation.kind == AnnotationKind::Clear)
        );
        if cfg!(target_os = "macos") {
            assert!(p.requested);
            assert_eq!(p.deadline(), Some(Instant::now() + OCR_INTERVAL));
        }

        // The worker may be late, or another frame may arrive during cooldown.
        let superseded = state.latest.as_ref().unwrap().0.clone();
        state.frame(frame(3));
        p.refresh(&state, &mut out);
        let latest = state.latest.as_ref().unwrap().0.clone();
        p.ready(
            &state,
            (p.generation, superseded, Some(vec![draft(100)])),
            &mut out,
        );
        p.ready(
            &state,
            (stale_generation, latest.clone(), Some(vec![draft(140)])),
            &mut out,
        );
        assert!(p.anchor().is_none() && out.len() == 1);
        p.ready(
            &state,
            (p.generation, latest, Some(vec![draft(310)])),
            &mut out,
        );
        assert_eq!(p.anchor().unwrap().points[0], Point::new(310, 40));
        assert!(
            matches!(&out[1..], [ModelOutput::Annotation {annotation,..}]
            if annotation.kind == AnnotationKind::Highlight && Some(annotation) == p.anchor())
        );
        assert!(!p.requested && p.retry_at.is_none());
        let mut same = frame(3);
        same.seq = 4;
        state.frame(same);
        p.refresh(&state, &mut out);
        assert_eq!(out.len(), 2);
        assert!(!p.requested && p.jobs.is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn thinking_rejects_ambiguous_or_changed_labels_and_limits_rechecks() {
        let (mut state, mut p) = thinking();
        let mut out = vec![];
        for (seq, lines) in [
            (2, vec![draft(20), draft(200)]),
            (
                3,
                vec![Line {
                    text: "保存".into(),
                    ..draft(100)
                }],
            ),
            (4, vec![]),
        ] {
            state.frame(frame(seq));
            p.refresh(&state, &mut out);
            p.ready(
                &state,
                (
                    p.generation,
                    state.latest.as_ref().unwrap().0.clone(),
                    Some(lines),
                ),
                &mut out,
            );
            assert!(p.anchor().is_none());
        }
        assert_eq!(out.len(), 1);
        p.rechecks = MAX_RECHECKS;
        state.frame(frame(5));
        p.refresh(&state, &mut out);
        assert!(!p.requested && p.deadline().is_none() && p.jobs.is_empty());
        let late = (
            p.generation,
            state.latest.as_ref().unwrap().0.clone(),
            Some(vec![draft(500)]),
        );
        state.interrupt("barge_in", 2);
        p.revised(&state, &mut out);
        p.ready(&state, late, &mut out);
        assert!(p.anchor().is_none() && p.caption.is_empty() && out.len() == 1);
    }

    #[tokio::test(start_paused = true)]
    async fn anchor_follows_partial_corrections_and_expires_without_a_refresh() {
        let (state, mut p) = listening();
        let mut out = vec![];
        p.ready(
            &state,
            (
                p.generation,
                state.latest.as_ref().unwrap().0.clone(),
                Some(vec![draft(40), draft(300)]),
            ),
            &mut out,
        );
        assert!(p.anchor().is_none());
        for (text, x) in [("圈出右边的保存草稿", 300), ("圈出第一个保存草稿", 40)]
        {
            p.partial(&state, text, &mut out);
            assert_eq!(p.anchor().unwrap().points[0], Point::new(x, 40));
        }
        p.partial(&state, "别圈出第一个保存草稿", &mut out);
        assert!(p.anchor().is_none());
        p.partial(&state, "圈出第二个保存草稿", &mut out);
        assert!(p.anchor().is_some());
        tokio::time::advance(Duration::from_secs(3)).await;
        assert!(p.anchor().is_none());
        p.refresh(&state, &mut out);
        assert!(p.anchor().is_none() && p.deadline().is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn a_partial_no_click_suffix_does_not_flash_the_hint() {
        let (mut state, mut p) = listening();
        state.phase = Phase::Transcribing;
        let mut out = vec![];
        for suffix in ["不要", "不要操", "不要操作", "不要点", "不要点击"] {
            p.partial(
                &state,
                &format!("请圈出保存草稿按钮，只要标注{suffix}"),
                &mut out,
            );
            assert!(out.is_empty() && p.shown.is_some(), "{suffix}");
        }
        p.partial(&state, "请圈出保存草稿按钮，不要标", &mut out);
        assert!(p.shown.is_none());
        assert!(
            matches!(out.last(), Some(ModelOutput::Annotation {annotation,..})
            if annotation.kind == AnnotationKind::Clear)
        );
        p.partial(&state, "请圈出保存草稿按钮，不要操", &mut out);
        assert!(p.shown.is_none());
        assert!(!candidate("请圈出保存草稿按钮，不要"));
    }

    #[tokio::test(start_paused = true)]
    async fn a_long_model_wait_keeps_one_hint_until_the_final_mark_is_visible() {
        let (mut state, mut p) = listening();
        let mut out = vec![];
        state.phase = Phase::Transcribing;
        p.refresh(&state, &mut out);
        assert!(out.is_empty() && p.shown.is_some());
        let final_text = "请圈出保存草稿按钮，只要标注，不要操作。";
        state
            .transcript(final_text.into(), Some(0.94), &mut out)
            .unwrap();
        p.revised(&state, &mut out);
        p.refresh(&state, &mut out);
        assert!(matches!(
            &out[..],
            [ModelOutput::UserTranscript { is_final: true, .. }]
        ));
        assert!(state.request().is_some());
        for seq in 2..=16 {
            out.clear();
            tokio::time::advance(REFRESH).await;
            let mut same = frame(1);
            same.seq = seq;
            state.frame(same);
            p.refresh(&state, &mut out);
            assert!(
                matches!(&out[..],[ModelOutput::Annotation { annotation, .. }] if
                annotation.kind == AnnotationKind::Highlight && annotation.id == ID && annotation.ttl_ms > 1000)
            );
        }
        out.clear();
        state.complete(r#"{"text":"在左边","annotations":[{"kind":"circle","points":[{"x":40,"y":30},{"x":92,"y":50}]}]}"#.into(), &mut out).unwrap();
        p.refresh(&state, &mut out);
        assert!(matches!(&out[..], [
            ModelOutput::Annotation{annotation:final_mark,..},
            ModelOutput::Annotation{annotation:clear,..},
            ModelOutput::Text{..},ModelOutput::TurnDone{..}
        ] if final_mark.kind==AnnotationKind::Circle && clear.kind==AnnotationKind::Clear && clear.id==ID));
        assert!(p.deadline().is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn a_stale_frame_withdrawal_or_failure_ends_the_hint() {
        for reason in [
            "stopped",
            "changed",
            "withdrawn",
            "other",
            "expired",
            "failed",
            "typed",
        ] {
            let (mut state, mut p) = listening();
            state.phase = Phase::Transcribing;
            let mut out = vec![];
            let said = match reason {
                "withdrawn" => "请圈出保存草稿按钮，不对，不要标注了。",
                "other" => "改成圈出预览按钮",
                _ => "圈出保存草稿按钮",
            };
            state.transcript(said.into(), Some(0.9), &mut out).unwrap();
            p.revised(&state, &mut out);
            match reason {
                "stopped" => {
                    state.interrupt("barge_in", 2);
                    p.revised(&state, &mut out);
                }
                "changed" => {
                    // A pending worker must not delay clearing the old mark.
                    p.jobs.spawn(std::future::pending());
                    state.frame(frame(2));
                }
                "expired" => tokio::time::advance(Duration::from_millis(3100)).await,
                "failed" => state.fail("offline", &mut out),
                "typed" => {
                    out.clear();
                    state.typed("新请求", None, &mut out).unwrap();
                    p.revised(&state, &mut out);
                }
                _ => (),
            }
            p.refresh(&state, &mut out);
            assert!(p.deadline().is_none(), "{reason}");
            assert!(
                out.iter()
                    .any(|m| matches!(m, ModelOutput::Annotation {annotation,..}
                if annotation.id == ID && annotation.kind == AnnotationKind::Clear)),
                "{reason}"
            );
        }
    }

    #[test]
    fn only_one_visible_and_unambiguous_label_is_highlighted() {
        let item = Line {
            text: "保存草稿".into(),
            x: 3,
            y: 2,
            w: 14,
            h: 6,
            confidence: 0.99,
        };
        let text = "保存草稿的按钮在哪里";
        assert!(candidate(text));
        let mark = target(text, std::slice::from_ref(&item)).unwrap();
        assert_eq!(mark.kind, AnnotationKind::Highlight);
        assert_eq!(mark.points[1], Point::new(16, 7));
        assert!(mark.text.is_empty() && mark.ttl_ms > 0);
        assert!(target(text, &[item.clone(), item.clone()]).is_none());
        assert!(target("找不到保存按钮", &[item]).is_none());
        assert!(!candidate("点击之后输入密码"));
        assert!(!candidate("打开这个不要点击"));
        let line = Line {
            text: "Save".into(),
            x: 1,
            y: 1,
            w: 80,
            h: 20,
            confidence: 1.0,
        };
        assert!(target("Click Save", std::slice::from_ref(&line)).is_some());
        assert!(target("Click Saved", std::slice::from_ref(&line)).is_none());
    }
}
