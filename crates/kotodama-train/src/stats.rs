//! Session statistics and audio conversion.

use std::collections::BTreeMap;
use std::io::Write;
use std::path::Path;

use kotodama_proto::record::{self, RecordEvent};
use serde::Serialize;

use crate::session::Session;

#[derive(Clone, Debug, Default, Serialize)]
pub struct SessionStats {
    pub session: String,
    pub model: String,
    pub duration_s: f64,
    pub frames: usize,
    pub effective_fps: f64,
    pub speech_segments: usize,
    pub user_texts: usize,
    pub actions_proposed: usize,
    pub actions_by_kind: BTreeMap<String, usize>,
    pub outcomes: BTreeMap<String, usize>,
    pub interrupts: usize,
    pub latency: Option<kotodama_proto::record::LatencySummary>,
}

pub fn session_stats(s: &Session) -> SessionStats {
    let mut st = SessionStats {
        session: s.meta.session_id.clone(),
        model: s.meta.model.clone(),
        ..Default::default()
    };
    st.duration_s = s.duration_us() as f64 / 1e6;
    for e in &s.events {
        match e {
            RecordEvent::Frame { .. } => st.frames += 1,
            RecordEvent::SpeechStart { .. } => st.speech_segments += 1,
            RecordEvent::UserText { .. } => st.user_texts += 1,
            RecordEvent::Interrupt { .. } => st.interrupts += 1,
            _ => {}
        }
    }
    st.effective_fps = if st.duration_s > 0.0 {
        st.frames as f64 / st.duration_s
    } else {
        0.0
    };
    for o in s.outcomes() {
        st.actions_proposed += 1;
        *st.actions_by_kind
            .entry(o.action.kind().to_string())
            .or_default() += 1;
        let key = match (o.status, o.is_rejected()) {
            (_, true) => "rejected".to_string(),
            (Some(status), _) => format!("{status:?}").to_lowercase(),
            (None, _) => "no_result".to_string(),
        };
        *st.outcomes.entry(key).or_default() += 1;
    }
    st.latency = s.meta.latency.clone();
    st
}

/// Writes a session's raw microphone audio as a WAV file.
pub fn pcm_to_wav(session_dir: &Path, out: &Path) -> anyhow::Result<u64> {
    let s = Session::load(session_dir)?;
    let fmt = s
        .meta
        .stream
        .audio
        .clone()
        .ok_or_else(|| anyhow::anyhow!("session has no audio"))?;
    let pcm = std::fs::read(session_dir.join(record::AUDIO_FILE))?;
    let mut f = std::io::BufWriter::new(std::fs::File::create(out)?);
    let data_len = pcm.len() as u32;
    let block = fmt.channels * 2;
    f.write_all(b"RIFF")?;
    f.write_all(&(36 + data_len).to_le_bytes())?;
    f.write_all(b"WAVEfmt ")?;
    f.write_all(&16u32.to_le_bytes())?;
    f.write_all(&1u16.to_le_bytes())?;
    f.write_all(&fmt.channels.to_le_bytes())?;
    f.write_all(&fmt.sample_rate.to_le_bytes())?;
    f.write_all(&(fmt.sample_rate * block as u32).to_le_bytes())?;
    f.write_all(&block.to_le_bytes())?;
    f.write_all(&16u16.to_le_bytes())?;
    f.write_all(b"data")?;
    f.write_all(&data_len.to_le_bytes())?;
    f.write_all(&pcm)?;
    f.flush()?;
    Ok(pcm.len() as u64 / block as u64)
}
