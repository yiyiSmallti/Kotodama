//! Binary media packets.
//!
//! Video and audio travel as binary WebSocket messages so that nothing is
//! base64-encoded on the hot path. Every packet starts with a fixed 20-byte
//! little-endian header:
//!
//! ```text
//! offset size field
//! 0      2    magic  = b"KT"
//! 2      1    version = 1
//! 3      1    kind   (1 = video/jpeg, 2 = audio in pcm_s16le, 3 = audio out pcm_s16le,
//!                     4 = crop/jpeg, 5 = tagged model audio: u64 audio_epoch before PCM)
//! 4      4    seq    (per-kind sequence number)
//! 8      8    ts_us  (sender's monotonic clock, microseconds since session start)
//! 16     2    a      (video/crop: width,  audio: sample rate / 10)
//! 18     2    b      (video/crop: height, audio: channels)
//! 20     ..   payload (JPEG bytes or interleaved i16 samples)
//! ```

use thiserror::Error;

pub const MAGIC: [u8; 2] = *b"KT";
pub const VERSION: u8 = 1;
pub const HEADER_LEN: usize = 20;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum MediaKind {
    /// One JPEG-encoded screen frame.
    Video = 1,
    /// Microphone audio from the user.
    AudioIn = 2,
    /// Speech audio produced by the model.
    AudioOut = 3,
    /// A full-resolution region of the screen (answer to `request_crop`).
    /// `seq` is the crop's `crop_seq`; its metadata arrives as a `crop` JSON message just before.
    Crop = 4,
    /// Model to gateway only. The gateway unwraps it for v1 desktop clients.
    TaggedAudioOut = 5,
}

impl MediaKind {
    fn from_u8(v: u8) -> Option<Self> {
        match v {
            1 => Some(Self::Video),
            2 => Some(Self::AudioIn),
            3 => Some(Self::AudioOut),
            4 => Some(Self::Crop),
            5 => Some(Self::TaggedAudioOut),
            _ => None,
        }
    }
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum MediaError {
    #[error("packet shorter than header ({0} bytes)")]
    Short(usize),
    #[error("bad magic")]
    Magic,
    #[error("unsupported version {0}")]
    Version(u8),
    #[error("unknown media kind {0}")]
    Kind(u8),
    #[error("audio payload has odd length {0}")]
    OddAudio(usize),
    #[error("invalid tagged audio format or incomplete frame")]
    AudioFormat,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VideoFrame {
    pub seq: u32,
    pub ts_us: u64,
    pub width: u16,
    pub height: u16,
    pub jpeg: Vec<u8>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AudioChunk {
    pub seq: u32,
    pub ts_us: u64,
    pub sample_rate: u32,
    pub channels: u16,
    pub samples: Vec<i16>,
}

impl AudioChunk {
    pub fn duration_us(&self) -> u64 {
        let frames = self.samples.len() as u64 / self.channels.max(1) as u64;
        frames * 1_000_000 / self.sample_rate.max(1) as u64
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MediaPacket {
    Video(VideoFrame),
    AudioIn(AudioChunk),
    AudioOut(AudioChunk),
    TaggedAudioOut { audio_epoch: u64, chunk: AudioChunk },
    Crop(VideoFrame),
}

impl MediaPacket {
    pub fn ts_us(&self) -> u64 {
        match self {
            MediaPacket::Video(v) | MediaPacket::Crop(v) => v.ts_us,
            MediaPacket::AudioIn(a)
            | MediaPacket::AudioOut(a)
            | MediaPacket::TaggedAudioOut { chunk: a, .. } => a.ts_us,
        }
    }

    pub fn encode(&self) -> Vec<u8> {
        let (kind, seq, ts, a, b, payload_len) = match self {
            MediaPacket::Video(v) | MediaPacket::Crop(v) => (
                if matches!(self, MediaPacket::Crop(_)) {
                    MediaKind::Crop
                } else {
                    MediaKind::Video
                },
                v.seq,
                v.ts_us,
                v.width,
                v.height,
                v.jpeg.len(),
            ),
            MediaPacket::AudioIn(c) => (
                MediaKind::AudioIn,
                c.seq,
                c.ts_us,
                (c.sample_rate / 10) as u16,
                c.channels,
                c.samples.len() * 2,
            ),
            MediaPacket::AudioOut(c) | MediaPacket::TaggedAudioOut { chunk: c, .. } => (
                if matches!(self, MediaPacket::TaggedAudioOut { .. }) {
                    MediaKind::TaggedAudioOut
                } else {
                    MediaKind::AudioOut
                },
                c.seq,
                c.ts_us,
                (c.sample_rate / 10) as u16,
                c.channels,
                c.samples.len() * 2,
            ),
        };
        let tag = if let Self::TaggedAudioOut { audio_epoch, .. } = self {
            Some(audio_epoch.to_le_bytes())
        } else {
            None
        };
        let mut out =
            Vec::with_capacity(HEADER_LEN + payload_len + if tag.is_some() { 8 } else { 0 });
        out.extend_from_slice(&MAGIC);
        out.push(VERSION);
        out.push(kind as u8);
        out.extend_from_slice(&seq.to_le_bytes());
        out.extend_from_slice(&ts.to_le_bytes());
        out.extend_from_slice(&a.to_le_bytes());
        out.extend_from_slice(&b.to_le_bytes());
        if let Some(bytes) = tag {
            out.extend_from_slice(&bytes);
        }
        match self {
            MediaPacket::Video(v) | MediaPacket::Crop(v) => out.extend_from_slice(&v.jpeg),
            MediaPacket::AudioIn(c)
            | MediaPacket::AudioOut(c)
            | MediaPacket::TaggedAudioOut { chunk: c, .. } => {
                for s in &c.samples {
                    out.extend_from_slice(&s.to_le_bytes());
                }
            }
        }
        out
    }

    pub fn decode(buf: &[u8]) -> Result<Self, MediaError> {
        if buf.len() < HEADER_LEN {
            return Err(MediaError::Short(buf.len()));
        }
        if buf[0..2] != MAGIC {
            return Err(MediaError::Magic);
        }
        if buf[2] != VERSION {
            return Err(MediaError::Version(buf[2]));
        }
        let kind = MediaKind::from_u8(buf[3]).ok_or(MediaError::Kind(buf[3]))?;
        let seq = u32::from_le_bytes(buf[4..8].try_into().unwrap());
        let ts_us = u64::from_le_bytes(buf[8..16].try_into().unwrap());
        let a = u16::from_le_bytes(buf[16..18].try_into().unwrap());
        let b = u16::from_le_bytes(buf[18..20].try_into().unwrap());
        let payload = &buf[HEADER_LEN..];
        Ok(match kind {
            MediaKind::Video | MediaKind::Crop => {
                let f = VideoFrame {
                    seq,
                    ts_us,
                    width: a,
                    height: b,
                    jpeg: payload.to_vec(),
                };
                if kind == MediaKind::Crop {
                    MediaPacket::Crop(f)
                } else {
                    MediaPacket::Video(f)
                }
            }
            MediaKind::AudioIn | MediaKind::AudioOut | MediaKind::TaggedAudioOut => {
                let (epoch, payload) = if kind == MediaKind::TaggedAudioOut {
                    let (tag, samples) = payload
                        .split_at_checked(8)
                        .ok_or(MediaError::Short(buf.len()))?;
                    if !(800..=19200).contains(&a)
                        || !(1..=2).contains(&b)
                        || samples.is_empty()
                        || !samples.len().is_multiple_of(2 * b as usize)
                    {
                        return Err(MediaError::AudioFormat);
                    }
                    (Some(u64::from_le_bytes(tag.try_into().unwrap())), samples)
                } else {
                    (None, payload)
                };
                if !payload.len().is_multiple_of(2) {
                    return Err(MediaError::OddAudio(payload.len()));
                }
                let samples = payload
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|c| i16::from_le_bytes(*c))
                    .collect();
                let chunk = AudioChunk {
                    seq,
                    ts_us,
                    sample_rate: a as u32 * 10,
                    channels: b,
                    samples,
                };
                if let Some(audio_epoch) = epoch {
                    MediaPacket::TaggedAudioOut { audio_epoch, chunk }
                } else if kind == MediaKind::AudioIn {
                    MediaPacket::AudioIn(chunk)
                } else {
                    MediaPacket::AudioOut(chunk)
                }
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn model_speech_tag_is_little_endian_and_not_pcm() {
        let chunk = AudioChunk {
            seq: 15,
            ts_us: 230,
            sample_rate: 24000,
            channels: 2,
            samples: vec![1, -2],
        };
        let packet = MediaPacket::TaggedAudioOut {
            audio_epoch: 0x0807060504030201,
            chunk,
        };
        let bytes = packet.encode();
        assert_eq!(&bytes[..4], b"KT\x01\x05");
        assert_eq!(&bytes[20..], &[1, 2, 3, 4, 5, 6, 7, 8, 1, 0, 254, 255]);
        assert_eq!(MediaPacket::decode(&bytes).unwrap(), packet);
        for n in 0..bytes.len() {
            assert!(MediaPacket::decode(&bytes[..n]).is_err());
        }
        for i in [16, 18] {
            let mut bad = bytes.clone();
            bad[i..i + 2].fill(0);
            assert!(MediaPacket::decode(&bad).is_err());
        }
    }

    #[test]
    fn video_roundtrip() {
        let f = VideoFrame {
            seq: 7,
            ts_us: 123_456_789,
            width: 1280,
            height: 720,
            jpeg: vec![0xff, 0xd8, 1, 2, 3],
        };
        for p in [MediaPacket::Video(f.clone()), MediaPacket::Crop(f)] {
            let enc = p.encode();
            assert_eq!(enc.len(), HEADER_LEN + 5);
            assert_eq!(MediaPacket::decode(&enc).unwrap(), p);
        }
        assert_eq!(
            MediaPacket::Crop(VideoFrame {
                seq: 0,
                ts_us: 0,
                width: 1,
                height: 1,
                jpeg: vec![]
            })
            .encode()[3],
            4
        );
    }

    #[test]
    fn audio_roundtrip() {
        let c = AudioChunk {
            seq: 1,
            ts_us: 20_000,
            sample_rate: 16_000,
            channels: 1,
            samples: vec![0, -1, i16::MAX, i16::MIN],
        };
        for p in [MediaPacket::AudioIn(c.clone()), MediaPacket::AudioOut(c)] {
            assert_eq!(MediaPacket::decode(&p.encode()).unwrap(), p);
        }
    }

    #[test]
    fn duration() {
        let c = AudioChunk {
            seq: 0,
            ts_us: 0,
            sample_rate: 16_000,
            channels: 1,
            samples: vec![0; 320],
        };
        assert_eq!(c.duration_us(), 20_000);
    }

    #[test]
    fn rejects_garbage() {
        assert_eq!(MediaPacket::decode(b"short"), Err(MediaError::Short(5)));
        let mut bad = MediaPacket::Video(VideoFrame {
            seq: 0,
            ts_us: 0,
            width: 1,
            height: 1,
            jpeg: vec![],
        })
        .encode();
        bad[0] = b'X';
        assert_eq!(MediaPacket::decode(&bad), Err(MediaError::Magic));
    }
}
