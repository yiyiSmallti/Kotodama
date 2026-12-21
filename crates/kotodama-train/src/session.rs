//! Loading recorded sessions.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use kotodama_proto::record::{self, RecordEvent, SessionMeta, Verdict};
use kotodama_proto::{Action, ActionStatus};

pub struct Session {
    pub dir: PathBuf,
    pub meta: SessionMeta,
    /// Sorted by `gw_us`.
    pub events: Vec<RecordEvent>,
}

/// Final fate of one model action.
#[derive(Clone, Debug, PartialEq)]
pub struct ActionOutcome {
    pub action_id: String,
    pub action: Action,
    pub proposed_us: u64,
    pub frame_seq: Option<u32>,
    pub verdict: Option<Verdict>,
    /// Why the safety policy flagged it, if it did.
    pub verdict_reason: Option<String>,
    pub confirmed: Option<bool>,
    pub status: Option<ActionStatus>,
    pub error: Option<String>,
    pub finished_us: Option<u64>,
}

impl ActionOutcome {
    /// Ran successfully on the desktop.
    pub fn is_good(&self) -> bool {
        self.status == Some(ActionStatus::Done)
    }

    /// The policy or the human said no.
    pub fn is_rejected(&self) -> bool {
        self.verdict == Some(Verdict::Block)
            || self.confirmed == Some(false)
            || self.status == Some(ActionStatus::Blocked)
    }
}

impl Session {
    pub fn load(dir: &Path) -> anyhow::Result<Self> {
        let meta: SessionMeta =
            serde_json::from_slice(&std::fs::read(dir.join(record::META_FILE))?)?;
        let text = std::fs::read_to_string(dir.join(record::EVENTS_FILE))?;
        let mut events = Vec::new();
        for (i, line) in text.lines().enumerate() {
            if line.trim().is_empty() {
                continue;
            }
            match serde_json::from_str::<RecordEvent>(line) {
                Ok(e) => events.push(e),
                // A crash can leave a torn last line; anything else is worth knowing about.
                Err(e) if i + 1 == text.lines().count() => {
                    eprintln!("{}: ignoring torn last line: {e}", dir.display())
                }
                Err(e) => anyhow::bail!("{}: line {}: {e}", dir.display(), i + 1),
            }
        }
        events.sort_by_key(RecordEvent::gw_us); // stable: keeps write order on ties
        Ok(Self {
            dir: dir.to_path_buf(),
            meta,
            events,
        })
    }

    /// Loads every session directory directly under `root` (or `root` itself if it is one).
    pub fn load_all(root: &Path) -> anyhow::Result<Vec<Session>> {
        if root.join(record::META_FILE).exists() {
            return Ok(vec![Self::load(root)?]);
        }
        let mut dirs: Vec<PathBuf> = std::fs::read_dir(root)?
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| p.join(record::META_FILE).exists())
            .collect();
        dirs.sort();
        dirs.iter().map(|d| Self::load(d)).collect()
    }

    pub fn duration_us(&self) -> u64 {
        self.meta
            .duration_us
            .unwrap_or_else(|| self.events.last().map(RecordEvent::gw_us).unwrap_or(0))
    }

    /// Joins proposals, verdicts, confirmations and results by action id, in proposal order.
    pub fn outcomes(&self) -> Vec<ActionOutcome> {
        let mut order = Vec::new();
        let mut by_id: HashMap<String, ActionOutcome> = HashMap::new();
        for e in &self.events {
            match e {
                RecordEvent::ModelAction {
                    gw_us,
                    action_id,
                    action,
                    frame_seq,
                    stream_action,
                    ..
                } => {
                    // Training targets live in stream pixels, whatever space the model used.
                    let action = stream_action.as_ref().unwrap_or(action);
                    if !by_id.contains_key(action_id) {
                        order.push(action_id.clone());
                        by_id.insert(
                            action_id.clone(),
                            ActionOutcome {
                                action_id: action_id.clone(),
                                action: action.clone(),
                                proposed_us: *gw_us,
                                frame_seq: *frame_seq,
                                verdict: None,
                                verdict_reason: None,
                                confirmed: None,
                                status: None,
                                error: None,
                                finished_us: None,
                            },
                        );
                    }
                }
                RecordEvent::Verdict {
                    action_id,
                    verdict,
                    reason,
                    ..
                } => {
                    if let Some(o) = by_id.get_mut(action_id) {
                        o.verdict = Some(*verdict);
                        o.verdict_reason = reason.clone();
                    }
                }
                RecordEvent::Confirmation {
                    action_id,
                    approved,
                    ..
                } => {
                    if let Some(o) = by_id.get_mut(action_id) {
                        o.confirmed = Some(*approved);
                    }
                }
                RecordEvent::ActionResult { gw_us, result } => {
                    if let Some(o) = by_id.get_mut(&result.action_id) {
                        o.status = Some(result.status);
                        o.error = result.error.clone();
                        o.finished_us = Some(*gw_us);
                    }
                }
                _ => {}
            }
        }
        order
            .into_iter()
            .filter_map(|id| by_id.remove(&id))
            .collect()
    }
}
