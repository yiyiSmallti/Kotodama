//! Optional, explicitly enabled speech recognition at the same API base.
//! Hold just a short lead-in before VAD and one bounded utterance in memory.

use std::collections::VecDeque;

use kotodama_proto::AudioChunk;

use super::provider::valid_model;

#[derive(Default)]
pub(super) struct Speech {
    model: Option<String>,
    format: Option<(u32, u16)>,
    samples: VecDeque<i16>,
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
    pub fn new(model: Option<String>) -> Self {
        Self {
            model: model.filter(|s| valid_model(s)),
            ..Default::default()
        }
    }

    pub fn push(&mut self, chunk: AudioChunk) {
        if self.model.is_none() || self.invalid {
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
        if self.samples.len() + chunk.samples.len() > per_second * 60 {
            self.invalid = true;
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

    pub fn start(&mut self) {
        self.speaking = true;
    }

    pub fn speaking(&self) -> bool {
        self.speaking
    }

    pub fn clear(&mut self) {
        *self = Self::new(self.model.take());
    }

    pub fn end(&mut self) -> Result<Recording, &'static str> {
        let speech = std::mem::replace(self, Self::new(self.model.clone()));
        let model = speech.model.ok_or("直连语音转写未开启，请输入文字。Type a request or set KOTODAMA_TRANSCRIPTION_MODEL for this API.")?;
        if !speech.speaking || speech.invalid || speech.samples.is_empty() {
            return Err("Invalid or overly long audio. Please repeat or type your request.");
        }
        let (rate, channels) = speech.format.ok_or("Missing audio format")?;
        Ok(Recording {
            model,
            rate,
            channels,
            samples: speech.samples,
        })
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
