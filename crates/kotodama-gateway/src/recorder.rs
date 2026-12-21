//! Session recorder: writes everything the gateway sees to disk for the
//! training pipeline. All I/O happens on a dedicated thread so the session
//! loop never waits on the disk.

use std::fs::{self, File};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::thread::JoinHandle;

use kotodama_proto::record::{self, LatencySummary, RecordEvent, SessionMeta};
use kotodama_proto::{AudioChunk, CropInfo, VideoFrame};
use tracing::warn;

enum Job {
    Frame {
        gw_us: u64,
        frame: VideoFrame,
    },
    Audio {
        gw_us: u64,
        chunk: AudioChunk,
    },
    Crop {
        gw_us: u64,
        info: CropInfo,
        jpeg: Vec<u8>,
    },
    Event(RecordEvent),
    Finish {
        duration_us: u64,
        latency: LatencySummary,
    },
}

pub struct Recorder {
    tx: Option<mpsc::Sender<Job>>,
    handle: Option<JoinHandle<()>>,
    dir: PathBuf,
}

impl Recorder {
    /// Creates `<root>/<session_id>/` and starts the writer thread.
    pub fn create(root: &Path, meta: SessionMeta) -> anyhow::Result<Self> {
        let dir = root.join(&meta.session_id);
        fs::create_dir_all(dir.join(record::FRAMES_DIR))?;
        fs::write(
            dir.join(record::META_FILE),
            serde_json::to_vec_pretty(&meta)?,
        )?;
        let events = BufWriter::new(File::create(dir.join(record::EVENTS_FILE))?);
        let audio = BufWriter::new(File::create(dir.join(record::AUDIO_FILE))?);
        let (tx, rx) = mpsc::channel();
        let d = dir.clone();
        let handle = std::thread::Builder::new()
            .name(format!("rec-{}", meta.session_id))
            .spawn(move || writer(d, meta, rx, events, audio))?;
        Ok(Self {
            tx: Some(tx),
            handle: Some(handle),
            dir,
        })
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    fn send(&self, j: Job) {
        if let Some(tx) = &self.tx {
            let _ = tx.send(j);
        }
    }

    pub fn frame(&self, gw_us: u64, frame: &VideoFrame) {
        self.send(Job::Frame {
            gw_us,
            frame: frame.clone(),
        });
    }

    pub fn audio(&self, gw_us: u64, chunk: &AudioChunk) {
        self.send(Job::Audio {
            gw_us,
            chunk: chunk.clone(),
        });
    }

    pub fn crop(&self, gw_us: u64, info: &CropInfo, jpeg: &[u8]) {
        self.send(Job::Crop {
            gw_us,
            info: info.clone(),
            jpeg: jpeg.to_vec(),
        });
    }

    pub fn event(&self, e: RecordEvent) {
        self.send(Job::Event(e));
    }

    /// Writes the final metadata and waits for the writer to flush.
    pub fn finish(mut self, duration_us: u64, latency: LatencySummary) {
        self.send(Job::Finish {
            duration_us,
            latency,
        });
        self.tx.take();
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

impl Drop for Recorder {
    fn drop(&mut self) {
        self.tx.take();
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn writer(
    dir: PathBuf,
    mut meta: SessionMeta,
    rx: mpsc::Receiver<Job>,
    mut events: BufWriter<File>,
    mut audio: BufWriter<File>,
) {
    let mut audio_offset: u64 = 0;
    let line = |events: &mut BufWriter<File>, e: &RecordEvent| -> std::io::Result<()> {
        serde_json::to_writer(&mut *events, e)?;
        events.write_all(b"\n")
    };
    for job in rx {
        let res: std::io::Result<()> = (|| {
            match job {
                Job::Frame { gw_us, frame } => {
                    let file = record::frame_file(frame.seq);
                    fs::write(dir.join(&file), &frame.jpeg)?;
                    line(
                        &mut events,
                        &RecordEvent::Frame {
                            gw_us,
                            client_us: frame.ts_us,
                            seq: frame.seq,
                            width: frame.width,
                            height: frame.height,
                            file,
                        },
                    )?;
                }
                Job::Audio { gw_us, chunk } => {
                    let mut buf = Vec::with_capacity(chunk.samples.len() * 2);
                    for s in &chunk.samples {
                        buf.extend_from_slice(&s.to_le_bytes());
                    }
                    audio.write_all(&buf)?;
                    let n = chunk.samples.len() as u64;
                    line(
                        &mut events,
                        &RecordEvent::Audio {
                            gw_us,
                            client_us: chunk.ts_us,
                            offset: audio_offset,
                            samples: n,
                        },
                    )?;
                    audio_offset += n;
                }
                Job::Crop { gw_us, info, jpeg } => {
                    let file = record::crop_file(info.crop_seq);
                    fs::create_dir_all(dir.join(record::CROPS_DIR))?;
                    fs::write(dir.join(&file), &jpeg)?;
                    line(&mut events, &RecordEvent::Crop { gw_us, info, file })?;
                }
                Job::Event(e) => line(&mut events, &e)?,
                Job::Finish {
                    duration_us,
                    latency,
                } => {
                    meta.duration_us = Some(duration_us);
                    meta.latency = Some(latency);
                    fs::write(
                        dir.join(record::META_FILE),
                        serde_json::to_vec_pretty(&meta)?,
                    )?;
                }
            }
            Ok(())
        })();
        if let Err(e) = res {
            warn!("recorder write failed in {}: {e}", dir.display());
        }
    }
    let _ = events.flush();
    let _ = audio.flush();
}
