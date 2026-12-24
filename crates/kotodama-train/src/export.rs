//! Exports recorded sessions as training samples for a realtime video-stream model.
//!
//! A streaming model has to learn two things at every moment: *what* to do
//! and *whether* to do anything at all. So the exporter emits:
//!
//! * `act`  samples – anchored where the model started a run of actions that
//!   ran successfully; target = that run (with relative timing).
//! * `idle` samples – anchored at moments with no action nearby; target = no
//!   action. Without them a streaming model learns to fidget.
//! * `rejected.jsonl` – actions the safety policy or the human refused, with
//!   the same context, for safety / preference training.
//!
//! Each sample references media by path relative to the sessions root (frames
//! are not copied): the last N frames before the anchor and the microphone
//! audio of the preceding window.
//!
//! Target coordinates are stream-frame pixels by default. With
//! [`CoordSpace::Norm1000`] they are normalised to `0..1000` of the frame
//! (the convention of Qwen-VL / UI-TARS style models and of most open GUI
//! grounding datasets), which decouples them from resolution. Actions the
//! model gave in crop pixels are exported in frame coordinates either way.

use std::io::Write;
use std::path::Path;

use kotodama_proto::record::{self, RecordEvent};
use kotodama_proto::{Action, Point, Size, StreamGeometry};
use serde::{Deserialize, Serialize};

use crate::session::{ActionOutcome, Session};

/// Coordinate space of exported target actions.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CoordSpace {
    /// Stream-frame pixels, as the model saw them.
    #[default]
    Pixels,
    /// `0..=999` across the frame width / height.
    Norm1000,
}

impl CoordSpace {
    /// Maps a stream-frame point into this space.
    pub fn map(self, p: Point, frame: Size) -> Point {
        match self {
            CoordSpace::Pixels => p,
            CoordSpace::Norm1000 => {
                // Pixel centres, so 0..w maps into 0..1000 without hitting 1000.
                let n = |v: i32, len: u32| {
                    (((v as f64 + 0.5) * 1000.0 / len.max(1) as f64).floor() as i32).clamp(0, 999)
                };
                Point::new(n(p.x, frame.width), n(p.y, frame.height))
            }
        }
    }
}

#[derive(Clone, Debug)]
pub struct ExportConfig {
    /// Frames of visual context per sample.
    pub context_frames: usize,
    /// Audio / text context window before the anchor.
    pub context_ms: u64,
    /// Successful actions closer than this are one target sequence.
    pub group_gap_ms: u64,
    /// An idle sample needs no action within this distance.
    pub idle_margin_ms: u64,
    /// Spacing of idle samples.
    pub idle_every_ms: u64,
    /// Max idle samples per act sample (keeps the classes balanced).
    pub idle_ratio: f64,
    /// Coordinate space of target actions.
    pub coords: CoordSpace,
}

impl Default for ExportConfig {
    fn default() -> Self {
        Self {
            context_frames: 4,
            context_ms: 4000,
            group_gap_ms: 1500,
            idle_margin_ms: 2000,
            idle_every_ms: 1000,
            idle_ratio: 1.0,
            coords: CoordSpace::Pixels,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct FrameRef {
    pub path: String,
    pub seq: u32,
    /// Milliseconds relative to the anchor (<= 0).
    pub dt_ms: f64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AudioRef {
    pub path: String,
    /// Sample offset into the raw s16le file.
    pub offset: u64,
    pub samples: u64,
    pub sample_rate: u32,
    pub channels: u16,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TextTurn {
    /// "user" (typed or transcribed), "assistant", "event".
    pub role: String,
    pub text: String,
    pub dt_ms: f64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TimedAction {
    pub action: Action,
    /// Milliseconds after the anchor.
    pub dt_ms: f64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SampleKind {
    Act,
    Idle,
    Rejected,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Sample {
    pub id: String,
    pub session: String,
    pub kind: SampleKind,
    pub anchor_us: u64,
    pub geometry: StreamGeometry,
    /// Coordinate space of `target`.
    #[serde(default)]
    pub coords: CoordSpace,
    pub instructions: Option<String>,
    pub frames: Vec<FrameRef>,
    pub audio: Option<AudioRef>,
    pub context: Vec<TextTurn>,
    /// Is the user speaking at the anchor (gateway VAD)?
    pub user_speaking: bool,
    pub target: Vec<TimedAction>,
    /// For `rejected` samples: why.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rejection: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ExportStats {
    pub sessions: usize,
    pub act: usize,
    pub idle: usize,
    pub rejected: usize,
    pub actions_in_targets: usize,
    pub skipped_no_frames: usize,
}

struct Timeline<'a> {
    s: &'a Session,
    rel: String,
}

impl Timeline<'_> {
    fn frames_before(&self, t: u64, n: usize) -> Vec<FrameRef> {
        let mut out: Vec<FrameRef> = self
            .s
            .events
            .iter()
            .filter_map(|e| match e {
                RecordEvent::Frame {
                    gw_us, seq, file, ..
                } if *gw_us <= t => Some(FrameRef {
                    path: format!("{}/{}", self.rel, file),
                    seq: *seq,
                    dt_ms: -((t - gw_us) as f64) / 1000.0,
                }),
                _ => None,
            })
            .collect();
        let skip = out.len().saturating_sub(n);
        out.drain(..skip);
        out
    }

    fn audio_window(&self, from: u64, to: u64) -> Option<AudioRef> {
        let fmt = self.s.meta.stream.audio.as_ref()?;
        let (mut lo, mut hi) = (u64::MAX, 0u64);
        for e in &self.s.events {
            if let RecordEvent::Audio {
                gw_us,
                offset,
                samples,
                ..
            } = e
            {
                if *gw_us >= from && *gw_us <= to {
                    lo = lo.min(*offset);
                    hi = hi.max(offset + samples);
                }
            }
        }
        (hi > lo).then(|| AudioRef {
            path: format!("{}/{}", self.rel, record::AUDIO_FILE),
            offset: lo,
            samples: hi - lo,
            sample_rate: fmt.sample_rate,
            channels: fmt.channels,
        })
    }

    fn context(&self, from: u64, t: u64) -> Vec<TextTurn> {
        self.s
            .events
            .iter()
            .filter(|e| e.gw_us() >= from && e.gw_us() <= t)
            .filter_map(|e| {
                let dt = -((t - e.gw_us()) as f64) / 1000.0;
                let (role, text) = match e {
                    RecordEvent::UserText { text, .. }
                    | RecordEvent::UserTranscript { text, .. } => ("user", text.clone()),
                    RecordEvent::AssistantText { text, .. } => ("assistant", text.clone()),
                    RecordEvent::Interrupt { reason, .. } => {
                        ("event", format!("interrupted: {reason}"))
                    }
                    RecordEvent::Escalate { reason, .. } => {
                        ("event", format!("escalated: {reason}"))
                    }
                    RecordEvent::ActionResult { result, .. }
                        if result.status != kotodama_proto::ActionStatus::Done =>
                    {
                        (
                            "event",
                            format!(
                                "action {} {:?}: {}",
                                result.action_id,
                                result.status,
                                result.error.clone().unwrap_or_default()
                            )
                            .to_lowercase(),
                        )
                    }
                    _ => return None,
                };
                Some(TextTurn {
                    role: role.into(),
                    text,
                    dt_ms: dt,
                })
            })
            .collect()
    }

    fn speaking_at(&self, t: u64) -> bool {
        let mut speaking = false;
        for e in self.s.events.iter().take_while(|e| e.gw_us() <= t) {
            match e {
                RecordEvent::SpeechStart { .. } => speaking = true,
                RecordEvent::SpeechEnd { .. } => speaking = false,
                _ => {}
            }
        }
        speaking
    }

    fn sample(
        &self,
        cfg: &ExportConfig,
        id: String,
        kind: SampleKind,
        t: u64,
        target: Vec<TimedAction>,
        rejection: Option<String>,
    ) -> Option<Sample> {
        let frames = self.frames_before(t, cfg.context_frames);
        if frames.is_empty() {
            return None;
        }
        let from = t.saturating_sub(cfg.context_ms * 1000);
        Some(Sample {
            id,
            session: self.s.meta.session_id.clone(),
            kind,
            anchor_us: t,
            geometry: self.s.meta.stream.geometry,
            coords: cfg.coords,
            instructions: self.s.meta.instructions.clone(),
            frames,
            audio: self.audio_window(from, t),
            context: self.context(from, t),
            user_speaking: self.speaking_at(t),
            target,
            rejection,
        })
    }
}

/// Groups successful actions into runs separated by gaps longer than `gap_us`.
fn group_runs(good: &[&ActionOutcome], gap_us: u64) -> Vec<Vec<ActionOutcome>> {
    let mut runs: Vec<Vec<ActionOutcome>> = Vec::new();
    for o in good {
        match runs.last_mut() {
            Some(run) if o.proposed_us - run.last().unwrap().proposed_us <= gap_us => {
                run.push((*o).clone())
            }
            _ => runs.push(vec![(*o).clone()]),
        }
    }
    runs
}

pub fn export_session(
    s: &Session,
    rel: &str,
    cfg: &ExportConfig,
    out: &mut Vec<Sample>,
    rejected: &mut Vec<Sample>,
    stats: &mut ExportStats,
) {
    let tl = Timeline {
        s,
        rel: rel.to_string(),
    };
    let frame = s.meta.stream.geometry.stream;
    let target_action = |a: &Action| a.map_points(|p| cfg.coords.map(p, frame));
    let outcomes = s.outcomes();
    let good: Vec<&ActionOutcome> = outcomes.iter().filter(|o| o.is_good()).collect();

    let mut act = 0usize;
    for (i, run) in group_runs(&good, cfg.group_gap_ms * 1000)
        .into_iter()
        .enumerate()
    {
        let t = run[0].proposed_us;
        let target: Vec<TimedAction> = run
            .iter()
            .map(|o| TimedAction {
                action: target_action(&o.action),
                dt_ms: (o.proposed_us - t) as f64 / 1000.0,
            })
            .collect();
        let n = target.len();
        match tl.sample(
            cfg,
            format!("{}-act{i}", s.meta.session_id),
            SampleKind::Act,
            t,
            target,
            None,
        ) {
            Some(smp) => {
                stats.actions_in_targets += n;
                act += 1;
                out.push(smp);
            }
            None => stats.skipped_no_frames += 1,
        }
    }
    stats.act += act;

    // Idle: evenly spaced moments far from any proposed action (good or not).
    let all_times: Vec<u64> = outcomes.iter().map(|o| o.proposed_us).collect();
    let margin = cfg.idle_margin_ms * 1000;
    let max_idle = ((act.max(1) as f64) * cfg.idle_ratio).ceil() as usize;
    let mut idle = 0usize;
    let mut t = margin;
    while t < s.duration_us() && idle < max_idle {
        if all_times.iter().all(|&a| a.abs_diff(t) > margin) {
            if let Some(smp) = tl.sample(
                cfg,
                format!("{}-idle{idle}", s.meta.session_id),
                SampleKind::Idle,
                t,
                Vec::new(),
                None,
            ) {
                out.push(smp);
                idle += 1;
            }
        }
        t += cfg.idle_every_ms * 1000;
    }
    stats.idle += idle;

    for (i, o) in outcomes.iter().filter(|o| o.is_rejected()).enumerate() {
        let why = match (o.confirmed, &o.verdict_reason, &o.error) {
            (Some(false), Some(r), _) => format!("declined by the user ({r})"),
            (_, _, Some(e)) => e.clone(),
            (_, Some(r), None) => r.clone(),
            _ => "rejected".into(),
        };
        let target = vec![TimedAction {
            action: target_action(&o.action),
            dt_ms: 0.0,
        }];
        if let Some(smp) = tl.sample(
            cfg,
            format!("{}-rej{i}", s.meta.session_id),
            SampleKind::Rejected,
            o.proposed_us,
            target,
            Some(why),
        ) {
            rejected.push(smp);
            stats.rejected += 1;
        }
    }
    stats.sessions += 1;
}

/// Exports every session under `root` into `out_dir/{dataset,rejected}.jsonl`.
pub fn export(root: &Path, out_dir: &Path, cfg: &ExportConfig) -> anyhow::Result<ExportStats> {
    let sessions = Session::load_all(root)?;
    anyhow::ensure!(
        !sessions.is_empty(),
        "no recorded sessions under {}",
        root.display()
    );
    std::fs::create_dir_all(out_dir)?;
    let (mut samples, mut rejected, mut stats) = (Vec::new(), Vec::new(), ExportStats::default());
    for s in &sessions {
        let rel = s
            .dir
            .strip_prefix(root)
            .ok()
            .map(|p| p.to_string_lossy().into_owned())
            .filter(|p| !p.is_empty())
            .unwrap_or_else(|| ".".into());
        export_session(s, &rel, cfg, &mut samples, &mut rejected, &mut stats);
    }
    for (name, list) in [("dataset.jsonl", &samples), ("rejected.jsonl", &rejected)] {
        let mut f = std::io::BufWriter::new(std::fs::File::create(out_dir.join(name))?);
        for smp in list {
            serde_json::to_writer(&mut f, smp)?;
            f.write_all(b"\n")?;
        }
        f.flush()?;
    }
    let manifest = serde_json::json!({
        "media_root": std::fs::canonicalize(root)?,
        "stats": stats,
        "config": {
            "context_frames": cfg.context_frames, "context_ms": cfg.context_ms, "group_gap_ms": cfg.group_gap_ms,
            "idle_margin_ms": cfg.idle_margin_ms, "idle_every_ms": cfg.idle_every_ms, "idle_ratio": cfg.idle_ratio,
            "coords": cfg.coords,
        },
        "audio_format": "raw pcm_s16le, see sample.audio.{sample_rate,channels}",
    });
    std::fs::write(
        out_dir.join("manifest.json"),
        serde_json::to_vec_pretty(&manifest)?,
    )?;
    Ok(stats)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn norm1000() {
        let f = Size::new(960, 540);
        let n = |x, y| CoordSpace::Norm1000.map(Point::new(x, y), f);
        assert_eq!(n(0, 0), Point::new(0, 0));
        assert_eq!(n(959, 539), Point::new(999, 999));
        assert_eq!(n(480, 270), Point::new(500, 500));
        assert_eq!(n(10, 10), Point::new(10, 19));
        assert_eq!(
            CoordSpace::Pixels.map(Point::new(7, 8), f),
            Point::new(7, 8)
        );
    }
}
