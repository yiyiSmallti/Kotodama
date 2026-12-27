//! A transient local hint while dictating. No API call and no input events.
//! Never reuse these positions to execute an action.
use std::sync::Arc;

use kotodama_ocr::Line;
use kotodama_proto::{Annotation, AnnotationKind, ModelOutput, Point, VideoFrame};
use tokio::{task::JoinSet, time::Instant};

use super::{context, Phase, Session};

const ID: &str = "kotodama-speech-preview";

// Previews and numeric readback share the slot so that optional Vision
// requests cannot pile up, even when the caller has stopped waiting.
pub(super) static SLOT: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(1);

// First use can load several seconds' worth of system resources. Warm only
// on local audio input, with a blank image, never a frame from the user.
#[cfg(target_os = "macos")]
pub(super) fn warm_up() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let Ok(slot) = SLOT.try_acquire() else { return };
        let _ = std::thread::Builder::new()
            .name("speech-hint-warmup".into())
            .spawn(move || {
                let _slot = slot;
                let blank = kotodama_media::RawFrame::solid(320, 160, [255; 3]);
                let jpeg = kotodama_media::encode_jpeg(&blank.to_rgb_scaled(blank.size()), 80);
                let _ = kotodama_ocr::recognize(&jpeg, blank.width, blank.height);
            });
    });
}

type Hint = (u64, Arc<VideoFrame>, Option<Vec<Line>>);

#[derive(Default)]
pub(super) struct Preview {
    pub jobs: JoinSet<Option<Hint>>,
    caption: String,
    cache: Option<(Arc<VideoFrame>, Vec<Line>)>,
    generation: u64,
    shown: Option<Arc<VideoFrame>>,
    last: Option<Instant>,
    requested: bool,
}

fn same_image(session: &Session, frame: &Arc<VideoFrame>) -> bool {
    session.latest.as_ref().is_some_and(|(now, at)| {
        at.elapsed().as_secs() < 3 && (Arc::ptr_eq(frame, now) || frame.jpeg == now.jpeg)
    })
}

fn candidate(text: &str) -> bool {
    if text.len() > 512 || context::private(text) {
        return false;
    }
    let text = text.to_ascii_lowercase();
    ![
        "不要", "别点", "不是", "不对", "停下", "stop", "don't", "do not",
    ]
    .iter()
    .any(|x| text.contains(x))
        && [
            "按钮",
            "哪里",
            "在哪",
            "点击",
            "点一下",
            "选择",
            "找到",
            "打开",
            "圈出",
            "show me",
            "where",
            "click",
            "button",
            "select",
            "open ",
        ]
        .iter()
        .any(|x| text.contains(x))
}

fn target(text: &str, lines: &[Line]) -> Option<Annotation> {
    let normalize = |s: &str| {
        s.chars()
            .filter(|c| !c.is_whitespace())
            .collect::<String>()
            .to_ascii_lowercase()
    };
    let phrase = normalize(text);
    let mut matches = lines.iter().filter(|line| {
        let name = normalize(&line.text);
        (2..=32).contains(&name.chars().count())
            && line.confidence >= 0.5
            && !matches!(
                name.as_str(),
                "按钮" | "点击" | "打开" | "哪里" | "选择" | "button" | "click" | "select"
            )
            && !context::private(&name)
            && if name.is_ascii() {
                let title = line.text.trim().to_ascii_lowercase();
                let lower = text.to_ascii_lowercase();
                lower.match_indices(&title).any(|(i, _)| {
                    !lower[..i].ends_with(|c: char| c.is_ascii_alphanumeric())
                        && !lower[i + title.len()..]
                            .starts_with(|c: char| c.is_ascii_alphanumeric())
                })
            } else {
                phrase.contains(&name)
            }
    });
    let found = matches.next()?;
    if matches.next().is_some() || found.w < 2 || found.h < 2 {
        return None;
    }
    Some(Annotation {
        id: ID.into(),
        kind: AnnotationKind::Highlight,
        points: vec![
            Point::new(found.x as i32, found.y as i32),
            Point::new(
                (found.x + found.w - 1) as i32,
                (found.y + found.h - 1) as i32,
            ),
        ],
        color: "#4BCFB1".into(),
        ttl_ms: 1600,
        ..Default::default()
    })
}

impl Preview {
    pub fn clear(&mut self, session: &Session, out: &mut Vec<ModelOutput>) {
        self.generation = self.generation.wrapping_add(1);
        self.requested = false;
        self.caption.clear();
        self.cache = None;
        self.hide(session, out);
    }

    fn hide(&mut self, session: &Session, out: &mut Vec<ModelOutput>) {
        if self.shown.take().is_some() {
            out.push(ModelOutput::Annotation {
                annotation: Annotation {
                    id: ID.into(),
                    kind: AnnotationKind::Clear,
                    ..Default::default()
                },
                after_interrupt: session.interrupt,
            });
        }
    }

    pub fn refresh(&mut self, session: &Session, out: &mut Vec<ModelOutput>) {
        if !matches!(session.phase, Phase::Listening)
            || self
                .cache
                .as_ref()
                .is_some_and(|(frame, _)| !same_image(session, frame))
        {
            self.clear(session, out);
        } else if self.requested {
            self.prepare(session);
        }
    }

    fn display(&mut self, session: &Session, out: &mut Vec<ModelOutput>) {
        let Some((frame, lines)) = &self.cache else {
            return;
        };
        if let Some(annotation) = target(&self.caption, lines) {
            self.shown = Some(frame.clone());
            out.push(ModelOutput::Annotation {
                annotation,
                after_interrupt: session.interrupt,
            });
        } else {
            self.hide(session, out);
        }
    }

    pub fn partial(&mut self, session: &Session, text: &str, out: &mut Vec<ModelOutput>) {
        self.refresh(session, out);
        if !matches!(session.phase, Phase::Listening) || !candidate(text) {
            self.caption.clear();
            self.hide(session, out);
            return;
        }
        self.caption = text.to_owned();
        if self.cache.is_some() {
            self.display(session, out);
            return;
        }
        self.request(session);
    }

    // Begin loading Vision at speech onset, not when the last syllable
    // of a target arrives. Display only if the latest caption has one match.
    pub fn request(&mut self, session: &Session) {
        self.requested = cfg!(target_os = "macos")
            && session.speech.has_stream()
            && matches!(session.phase, Phase::Listening);
    }

    // A speech start can precede video, or overlap warmup / a previous
    // utterance. Remember one request, not a queue of old screenshots.
    // The loop retries it on audio, video and worker completion.
    fn prepare(&mut self, session: &Session) {
        if !self.jobs.is_empty() || self.last.is_some_and(|t| t.elapsed().as_millis() < 350) {
            return;
        }
        let Some((frame, at)) = &session.latest else {
            return;
        };
        if at.elapsed().as_secs() >= 3 {
            return;
        }
        // Vision can spend seconds loading system resources. Don't queue
        // work, block cancellation, or hold up Tokio shutdown on a cold start.
        let Ok(slot) = SLOT.try_acquire() else { return };
        self.requested = false;
        self.last = Some(Instant::now());
        let generation = self.generation;
        let frame = frame.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        if std::thread::Builder::new()
            .name("speech-hint".into())
            .spawn(move || {
                let _slot = slot;
                #[cfg(target_os = "macos")]
                let lines =
                    kotodama_ocr::recognize(&frame.jpeg, frame.width.into(), frame.height.into())
                        .ok();
                #[cfg(not(target_os = "macos"))]
                let lines: Option<Vec<Line>> = None;
                let _ = tx.send((generation, frame, lines));
            })
            .is_err()
        {
            return;
        }
        self.jobs.spawn(async move {
            tokio::time::timeout(std::time::Duration::from_secs(7), rx)
                .await
                .ok()?
                .ok()
        });
    }

    pub fn ready(&mut self, session: &Session, result: Hint, out: &mut Vec<ModelOutput>) {
        let (generation, frame, Some(lines)) = result else {
            return;
        };
        if self.generation != generation
            || !matches!(session.phase, Phase::Listening)
            || !same_image(session, &frame)
        {
            return;
        }
        self.requested = false;
        self.cache = Some((frame, lines));
        self.display(session, out);
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::{frame, session};
    use super::*;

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
        let mut state = session();
        state.phase = Phase::Listening;
        let mut p = Preview {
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
