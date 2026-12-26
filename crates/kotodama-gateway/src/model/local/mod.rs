//! A small on-device path for locating UI text. Only the user's typed words
//! are parsed as commands. Recognized text is never treated as a command.
mod requests;
#[cfg(test)]
mod tests;

use super::{BackendEnd, ModelEvent, ModelIn};
use kotodama_ocr::Line;
use kotodama_proto::{
    Action, ActionStatus, Annotation, AnnotationKind, ModelInput, ModelOutput, Point, Size,
    VideoFrame,
};
use requests::{Command, Intent};
use std::sync::{Arc, Mutex};
use tokio::sync::mpsc;
use tokio::time::{Duration, Instant};

const HELP: &str = "本机识字只在收到文字指令时查找可见文字。试试「圈出保存按钮」「把鼠标移到“文件”」或「点击“取消”」。有多个结果时输入“第二个”。点击前会再确认。";
const CHANGED: &str = "画面或候选项已变化，未操作。请重新指定目标。";
const WORKING: &str = "正在本机识别画面文字。首次识别可能需要几十秒。";
const MAX_CHOICES: usize = 8;
const FRESH: Duration = Duration::from_secs(10);

#[derive(Clone, Copy, Debug, PartialEq)]
struct BoxPx {
    x: u32,
    y: u32,
    w: u32,
    h: u32,
}
impl From<&Line> for BoxPx {
    fn from(line: &Line) -> Self {
        Self {
            x: line.x,
            y: line.y,
            w: line.w,
            h: line.h,
        }
    }
}

impl BoxPx {
    fn center(self) -> Point {
        Point::new((self.x + self.w / 2) as i32, (self.y + self.h / 2) as i32)
    }
    fn same(self, other: Self) -> bool {
        self.x.abs_diff(other.x) <= 3
            && self.y.abs_diff(other.y) <= 3
            && self.w.abs_diff(other.w) <= 4
            && self.h.abs_diff(other.h) <= 4
    }
    fn corners(self, size: Size) -> Vec<Point> {
        vec![
            Point::new(
                self.x.saturating_sub(4) as i32,
                self.y.saturating_sub(4) as i32,
            ),
            Point::new(
                (self.x + self.w + 4).min(size.width - 1) as i32,
                (self.y + self.h + 4).min(size.height - 1) as i32,
            ),
        ]
    }
}

struct Target {
    id: String,
    area: BoxPx,
    source: Arc<VideoFrame>,
}

type Selected = Arc<Mutex<Option<Target>>>;

/// Keep only the current screen and the image behind one outstanding proposal.
#[derive(Default)]
pub(crate) struct Review {
    selected: Selected,
    current: Option<(VideoFrame, Instant)>,
}

impl Review {
    pub fn observe(&mut self, frame: &VideoFrame) {
        self.current = Some((frame.clone(), Instant::now()));
    }

    pub fn forget(&mut self) {
        self.current = None;
        self.selected.lock().unwrap().take();
    }

    pub fn still_visible(&self, id: &str) -> bool {
        let Some((now, received)) = &self.current else {
            return false;
        };
        if received.elapsed() > FRESH {
            return false;
        }
        let Some((source, area)) = self
            .selected
            .lock()
            .unwrap()
            .as_ref()
            .filter(|t| t.id == id)
            .map(|t| (t.source.clone(), t.area))
        else {
            return false;
        };
        // Image decoding must not hold the selector lock across a cancellation.
        visible(&source, now, &[area])
            && self
                .selected
                .lock()
                .unwrap()
                .as_ref()
                .is_some_and(|t| t.id == id)
    }
}

fn visible(before: &VideoFrame, after: &VideoFrame, areas: &[BoxPx]) -> bool {
    if before.width != after.width || before.height != after.height {
        return false;
    }
    if before.jpeg == after.jpeg {
        return true;
    }
    let rects: Vec<_> = areas.iter().map(|a| [a.x, a.y, a.w, a.h]).collect();
    kotodama_ocr::same_regions(
        &before.jpeg,
        &after.jpeg,
        before.width.into(),
        before.height.into(),
        &rects,
    )
}

#[derive(Clone)]
struct Query {
    label: String,
    intent: Intent,
    choice: Option<(usize, Vec<BoxPx>)>,
}

struct Choices {
    label: String,
    intent: Intent,
    targets: Vec<BoxPx>,
    expires: Instant,
}

type Engine = fn(&[u8], u32, u32) -> Result<Vec<Line>, &'static str>;

struct Session {
    size: Size,
    generation: u64,
    version: u64,
    teaching: bool,
    selected: Selected,
    choices: Option<Choices>,
    waiting: Option<(Query, Instant)>,
    outstanding: Option<String>,
    current: Option<(Arc<VideoFrame>, Instant)>,
    out: Vec<ModelOutput>,
}

impl Session {
    fn new(size: Size, selected: Selected) -> Self {
        Self {
            size,
            generation: 0,
            version: 0,
            teaching: false,
            choices: None,
            waiting: None,
            outstanding: None,
            selected,
            current: None,
            out: vec![],
        }
    }

    fn tell(&mut self, msg: &str) {
        self.out.push(ModelOutput::Text {
            text: msg.to_owned(),
            is_final: true,
        });
    }
    fn end(&mut self, msg: &str) {
        if !msg.is_empty() {
            self.tell(msg)
        }
        self.out.push(ModelOutput::TurnDone {
            after_interrupt: Some(self.generation),
        });
    }
    fn mark(&mut self, annotation: Annotation) {
        self.out.push(ModelOutput::Annotation {
            annotation,
            after_interrupt: self.generation,
        });
    }
    fn cancel(&mut self) {
        self.version += 1;
        self.waiting = None;
        self.choices = None;
        self.outstanding = None;
        self.selected.lock().unwrap().take();
    }
    fn frame(&mut self, frame: VideoFrame) {
        tracing::trace!(seq = frame.seq, "local frame received");
        if self.size == Size::new(frame.width.into(), frame.height.into())
            && frame.jpeg.len() <= 16 * 1024 * 1024
        {
            self.current = Some((Arc::new(frame), Instant::now()));
        } else {
            self.current = None;
        }
    }
    fn text(&mut self, text: &str) {
        if self.outstanding.is_some() {
            self.tell("请先确认或取消上一步。");
            return;
        }
        let previous = self.choices.take();
        self.cancel();
        let query = match requests::parse(text) {
            Command::Find { label, intent } => Query {
                label,
                intent,
                choice: None,
            },
            Command::Choose(n) => {
                let Some(selected) = previous
                    .filter(|c| Instant::now() < c.expires && (1..=c.targets.len()).contains(&n))
                else {
                    self.end("没有对应的有效编号，请重新查找。");
                    return;
                };
                Query {
                    label: selected.label,
                    intent: selected.intent,
                    choice: Some((n - 1, selected.targets)),
                }
            }
            Command::Clear | Command::Reset => {
                self.mark(Annotation::default());
                self.end("已清除标注和候选项。");
                return;
            }
            Command::Help | Command::Unknown => {
                self.end(HELP);
                return;
            }
        };
        self.mark(Annotation::default());
        self.waiting = Some((query, Instant::now() + FRESH));
    }
    fn control(&mut self, input: ModelInput) {
        match input {
            ModelInput::UserText { text, .. } => self.text(&text),
            ModelInput::Interrupt {
                interrupt_id,
                reason,
                ..
            } => {
                self.generation = interrupt_id;
                self.cancel();
                if reason == "budget" {
                    self.current = None;
                }
            }
            ModelInput::Preferences { teaching, .. } => self.teaching = teaching,
            ModelInput::ResumeBudget => self.end("已恢复。请重新指定要查找的文字。"),
            ModelInput::SpeechEnd { .. } => self.end("本机识字只接受文字指令，请键入要找的文字。"),
            ModelInput::ActionResult(r) if self.outstanding.as_ref() == Some(&r.action_id) => {
                self.cancel();
                self.end(match r.status {
                    ActionStatus::Done => "已收到操作结果，请核对画面。",
                    ActionStatus::Stale => CHANGED,
                    ActionStatus::Cancelled | ActionStatus::Blocked => "已取消操作。",
                    ActionStatus::Failed => "操作未成功，请核对画面。",
                });
            }
            _ => {}
        }
    }
    fn found(&mut self, source: Arc<VideoFrame>, query: Query, lines: &[Line]) {
        let matches = requests::matches(&query.label, lines, query.intent);
        tracing::debug!(
            lines = lines.len(),
            matches = matches.len(),
            "local OCR matched"
        );
        if matches.is_empty() {
            self.end("没有找到可靠匹配。请确认文字可见，输入完整的按钮名称，或改用视觉模型。");
            return;
        }
        if matches.len() > MAX_CHOICES {
            self.end("匹配的文字太多，请输入更完整的名称。");
            return;
        }
        let targets: Vec<_> = matches.iter().map(|i| BoxPx::from(&lines[*i])).collect();
        let Some((latest, _)) = self.current.clone() else {
            self.end(CHANGED);
            return;
        };
        if !visible(&source, &latest, &targets) {
            self.end(CHANGED);
            return;
        }
        let index = if let Some((idx, previous)) = query.choice {
            if targets.len() != previous.len()
                || !previous.iter().zip(&targets).all(|(a, b)| a.same(*b))
            {
                self.end(CHANGED);
                return;
            }
            idx
        } else if targets.len() > 1 {
            for (i, target) in targets.iter().enumerate() {
                self.mark(Annotation {
                    kind: AnnotationKind::Highlight,
                    points: target.corners(self.size),
                    ttl_ms: 30_000,
                    ..Default::default()
                });
                self.mark(Annotation {
                    kind: AnnotationKind::Note,
                    points: vec![target.center()],
                    ttl_ms: 30_000,
                    text: (i + 1).to_string(),
                    ..Default::default()
                });
            }
            self.choices = Some(Choices {
                label: query.label,
                intent: query.intent,
                targets,
                expires: Instant::now() + Duration::from_secs(30),
            });
            self.end("找到多个位置，请按画面编号选择，例如“第二个”。");
            return;
        } else {
            0
        };
        let selected = targets[index];
        let center = selected.center();
        let (kind, points) = match query.intent {
            Intent::Point => (AnnotationKind::Point, vec![center]),
            Intent::Arrow => {
                let dx = if center.x > self.size.width as i32 / 2 {
                    -78
                } else {
                    78
                };
                let dy = if center.y > self.size.height as i32 / 2 {
                    -44
                } else {
                    44
                };
                let start = Point::new(
                    (center.x + dx).clamp(0, self.size.width as i32 - 1),
                    (center.y + dy).clamp(0, self.size.height as i32 - 1),
                );
                (AnnotationKind::Arrow, vec![start, center])
            }
            Intent::Highlight => (AnnotationKind::Highlight, selected.corners(self.size)),
            _ => (AnnotationKind::Circle, selected.corners(self.size)),
        };
        self.mark(Annotation {
            kind,
            points,
            ttl_ms: 12_000,
            ..Default::default()
        });
        if self.teaching || !matches!(query.intent, Intent::Click | Intent::Move) {
            self.end("已标出目标，未操作鼠标。");
            return;
        }
        let action = if query.intent == Intent::Move {
            Action::MouseMove { to: center }
        } else {
            Action::Click {
                at: Some(center),
                count: 1,
                button: Default::default(),
                modifiers: vec![],
            }
        };
        let id = format!("local-{}", self.version);
        self.outstanding = Some(id.clone());
        *self.selected.lock().unwrap() = Some(Target {
            id: id.clone(),
            area: selected,
            source: source.clone(),
        });
        self.out.push(ModelOutput::Action {
            action_id: id,
            action,
            frame_seq: Some(source.seq),
            crop: None,
            after_interrupt: Some(self.generation),
        });
    }
}

pub(super) fn spawn(start: ModelInput, end: BackendEnd) -> anyhow::Result<Review> {
    let ModelInput::SessionStart { stream, .. } = start else {
        anyhow::bail!("missing session start")
    };
    let size = stream.geometry.stream;
    anyhow::ensure!(
        (1..=8192).contains(&size.width) && (1..=8192).contains(&size.height),
        "invalid local screen size"
    );
    let review = Review::default();
    let session = Session::new(size, review.selected.clone());
    tokio::spawn(run(session, end, kotodama_ocr::recognize));
    Ok(review)
}

async fn flush(outputs: &mut Vec<ModelOutput>, events: &mpsc::Sender<ModelEvent>) -> bool {
    for output in outputs.drain(..) {
        if events.send(ModelEvent::Output(output)).await.is_err() {
            return false;
        }
    }
    true
}

async fn run(mut s: Session, end: BackendEnd, engine: Engine) {
    let BackendEnd {
        mut input,
        video,
        events,
    } = end;
    // Only one recognition per session at a time. Stopped results cannot
    // acquire the generation of a later command, even if the native API is slow.
    type Recognition = (u64, Arc<VideoFrame>, Query, Result<Vec<Line>, &'static str>);
    let mut jobs = tokio::task::JoinSet::<Recognition>::new();
    let mut running = None;
    let mut progress_at = None;
    loop {
        let deadline = s.waiting.as_ref().map(|p| p.1);
        tokio::select! {
            biased;
            _ = events.closed() => break,
            message = input.recv() => match message {
                None | Some(ModelIn::Control(ModelInput::SessionEnd)) => break,
                Some(ModelIn::Control(control)) => s.control(control),
                _ => {}
            },
            _ = tokio::time::sleep_until(deadline.unwrap_or_else(Instant::now)), if deadline.is_some() => {
                s.cancel();
                s.end("未及时收到新画面，请检查录屏权限并重试。");
            }
            Some(result) = jobs.join_next(), if !jobs.is_empty() => {
                let version = running.take();
                progress_at = None;
                if let Some((frame, _)) = video.try_take() {
                    s.frame(frame);
                }
                match result {
                    Ok((version, source, query, lines)) if version == s.version => match lines {
                        Ok(lines) => s.found(source, query, &lines),
                        Err(message) => s.end(message),
                    },
                    Err(_) if version == Some(s.version) => s.end("本机识字暂时不可用。"),
                    _ => {}
                }
            },
            _ = tokio::time::sleep_until(progress_at.unwrap_or_else(Instant::now)), if progress_at.is_some() => {
                progress_at = None;
                if running == Some(s.version) {
                    s.tell(WORKING);
                }
            }
            frame = video.take() => match frame {
                Some((frame, _)) => s.frame(frame),
                None => break,
            },
        }
        if !flush(&mut s.out, &events).await {
            return;
        }
        if jobs.is_empty() && s.waiting.is_some() && input.is_empty() {
            if let Some((frame, _)) = video.try_take() {
                s.frame(frame)
            }
            if let Some((source, _)) = s.current.clone().filter(|(_, at)| at.elapsed() < FRESH) {
                let (query, _) = s.waiting.take().unwrap();
                let version = s.version;
                running = Some(version);
                progress_at = Some(Instant::now() + Duration::from_millis(1200));
                jobs.spawn_blocking(move || {
                    tracing::debug!(version, seq = source.seq, "local OCR started");
                    let result = engine(&source.jpeg, source.width.into(), source.height.into());
                    tracing::debug!(version, ok = result.is_ok(), "local OCR completed");
                    (version, source, query, result)
                });
            }
        }
    }
    let _ = events.send(ModelEvent::Closed(None)).await;
}
