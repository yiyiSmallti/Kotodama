//! On-device Mac dictation, or opt-in transcription at the configured API.
//! Hold just a short lead-in before VAD and one bounded utterance in memory.

use std::collections::VecDeque;

use kotodama_proto::AudioChunk;

use super::{
    dictation::{Dictation, Update},
    provider::valid_model,
    Outcome,
};

#[derive(Default)]
pub(super) struct Speech {
    model: Option<String>,
    language: Option<String>,
    stream: Option<Dictation>,
    format: Option<(u32, u16)>,
    samples: VecDeque<i16>,
    streamed: usize,
    speaking: bool,
    invalid: bool,
}

pub(super) struct Recording {
    model: String,
    rate: u32,
    channels: u16,
    samples: VecDeque<i16>,
}

impl Speech {
    pub fn configured(language: &str, remote: Option<String>) -> Self {
        match language {
            "off" => Self::default(),
            "auto" if remote.as_ref().is_some_and(|s| !s.is_empty()) => Self::new(remote),
            "auto" if !cfg!(target_os = "macos") => Self::default(),
            _ => Self {
                language: Some(language.into()),
                ..Default::default()
            },
        }
    }

    pub fn new(model: Option<String>) -> Self {
        Self {
            model: model.filter(|s| valid_model(s)),
            ..Default::default()
        }
    }

    pub fn push(&mut self, chunk: AudioChunk) {
        if (self.model.is_none() && self.language.is_none()) || self.invalid {
            return;
        }
        let format = (chunk.sample_rate, chunk.channels);
        if !(8000..=48000).contains(&format.0)
            || !(1..=2).contains(&format.1)
            || !chunk.samples.len().is_multiple_of(format.1 as usize)
            || self.format.is_some_and(|old| format != old)
        {
            self.invalid = true;
            return;
        }
        self.format = Some(format);
        let per_second = format.0 as usize * format.1 as usize;
        if self.streamed + self.samples.len() + chunk.samples.len() > per_second * 60 {
            self.invalid = true;
            return;
        }
        if let Some(stream) = self.stream.as_ref().filter(|_| self.speaking) {
            self.streamed += chunk.samples.len();
            if !stream.feed(chunk.samples.iter().flat_map(|s| s.to_le_bytes()).collect()) {
                self.invalid = true;
            }
            return;
        }
        self.samples.extend(chunk.samples);
        // SpeechStart follows the packets that triggered the gateway's VAD.
        if !self.speaking {
            let lead = (format.0 as usize / 3) * format.1 as usize;
            self.samples
                .drain(..self.samples.len().saturating_sub(lead));
        }
    }

    #[cfg(any(target_os = "macos", test))]
    pub fn has_local_lead_in(&self) -> bool {
        self.language.is_some()
            && !self.invalid
            && self.format == Some((16000, 1))
            && !self.speaking
            && !self.samples.is_empty()
    }

    pub fn start(&mut self) {
        self.speaking = true;
        if let Some(language) = &self.language {
            let stream = Dictation::start(language.clone());
            if !self.samples.is_empty() {
                self.streamed = self.samples.len();
                self.invalid |= !stream.feed(
                    self.samples
                        .drain(..)
                        .flat_map(|s| s.to_le_bytes())
                        .collect(),
                );
            }
            self.stream = Some(stream);
        }
    }

    pub fn speaking(&self) -> bool {
        self.speaking
    }

    pub fn clear(&mut self) {
        *self = Self {
            model: self.model.take(),
            language: self.language.take(),
            ..Self::default()
        };
    }

    pub fn has_stream(&self) -> bool {
        self.stream.is_some()
    }

    pub async fn next(&mut self) -> Outcome<Update> {
        self.stream.as_mut().expect("active dictation").next().await
    }

    // A local utterance finishes asynchronously when the helper flushes.
    // No local audio is serialized into a provider request.
    pub fn end(&mut self) -> Outcome<Option<Recording>> {
        let mut speech = std::mem::replace(
            self,
            Self {
                model: self.model.clone(),
                language: self.language.clone(),
                ..Default::default()
            },
        );
        if speech.model.is_none() && speech.language.is_none() {
            return Err("直连语音转写未开启，请输入文字。Type a request or set KOTODAMA_TRANSCRIPTION_MODEL for this API.");
        }
        if !speech.speaking || speech.invalid || (speech.samples.is_empty() && speech.streamed == 0)
        {
            return Err("Invalid or overly long audio. Please repeat or type your request.");
        }
        let (rate, channels) = speech.format.ok_or("Missing audio format")?;
        if let Some(mut stream) = speech.stream.take() {
            if (rate, channels) != (16_000, 1) {
                return Err("本机听写需要 16 kHz 单声道音频。");
            }
            stream.finish();
            self.stream = Some(stream);
            return Ok(None);
        }
        Ok(Some(Recording {
            model: speech.model.ok_or("本机听写未启动，请重试。")?,
            rate,
            channels,
            samples: speech.samples,
        }))
    }
}

impl Recording {
    pub fn multipart(&self) -> Result<(&'static str, Vec<u8>), &'static str> {
        let size = self.samples.len() as u32 * 2;
        let align = self.channels * 2;
        let mut wav = Vec::with_capacity(44 + size as usize);
        wav.extend(b"RIFF");
        wav.extend((size + 36).to_le_bytes());
        wav.extend(b"WAVEfmt \x10\0\0\0\x01\0");
        wav.extend(self.channels.to_le_bytes());
        wav.extend(self.rate.to_le_bytes());
        wav.extend((self.rate * u32::from(align)).to_le_bytes());
        wav.extend(align.to_le_bytes());
        wav.extend(b"\x10\0data");
        wav.extend(size.to_le_bytes());
        wav.extend(self.samples.iter().flat_map(|v| v.to_le_bytes()));

        const BOUNDARY: &str = "kotodama-audio-part-7e01";
        if self.model.contains(BOUNDARY)
            || wav
                .windows(BOUNDARY.len())
                .any(|w| w == BOUNDARY.as_bytes())
        {
            return Err("Cannot encode audio");
        }
        let mut body = format!(
            "--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"model\"\r\n\r\n{}\r\n\
             --{BOUNDARY}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"speech.wav\"\r\n\
             Content-Type: audio/wav\r\n\r\n", self.model
        ).into_bytes();
        body.extend(wav);
        body.extend(format!("\r\n--{BOUNDARY}--\r\n").bytes());
        Ok((
            "multipart/form-data; boundary=kotodama-audio-part-7e01",
            body,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn local_language_streams_without_retaining_utterances_or_uploading_audio() {
        let chunk = |n| AudioChunk {
            sample_rate: 16000,
            seq: 1,
            ts_us: 0,
            channels: 1,
            samples: vec![4; n],
        };
        let mut speech = Speech::configured("zh-CN", Some("api-transcription".into()));
        assert!(speech.model.is_none());
        assert!(!speech.has_local_lead_in());
        speech.push(chunk(8000));
        assert!(speech.has_local_lead_in());
        assert_eq!(speech.samples.len(), 16000 / 3);
        speech.start();
        assert!(!speech.has_local_lead_in());
        speech.push(chunk(320));
        assert!(speech.samples.is_empty());
        assert_eq!(speech.streamed, 16000 / 3 + 320);
        assert!(speech.end().unwrap().is_none());
        assert!(speech.has_stream());
        speech.clear();
        assert!(!speech.has_stream());
        assert!(!speech.has_local_lead_in());
        assert_eq!(speech.streamed, 0);
        speech.start();
        speech.push(chunk(16000 * 60 + 1));
        assert!(speech.end().is_err());
        assert!(!speech.has_stream());
        for language in ["off", "auto"] {
            let mut remote = Speech::configured(language, Some("api-transcription".into()));
            remote.push(chunk(320));
            assert!(!remote.has_local_lead_in());
        }
    }

    #[test]
    fn off_never_uploads_and_auto_respects_an_explicit_transcription_model() {
        let model = Some("api-transcription".into());
        let mut off = Speech::configured("off", model.clone());
        off.start();
        assert!(!off.has_stream());
        assert!(off.end().is_err());
        let auto = Speech::configured("auto", model.clone());
        assert_eq!(auto.model, model);
        assert!(auto.language.is_none());
        let local = Speech::configured("auto", None);
        assert_eq!(local.language.is_some(), cfg!(target_os = "macos"));
        assert!(local.model.is_none());
    }
}
