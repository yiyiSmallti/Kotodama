//! Private pipe to the signed, adjacent Mac helper. Each utterance owns its
//! process and result channel. Dropping it also discards queued partials.
use std::{path::PathBuf, process::Stdio, time::Duration};

use serde::Deserialize;
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    process::Command,
    sync::mpsc,
    task::JoinHandle,
    time::{timeout_at, Instant},
};

use super::Outcome;

const FAILED: &str = "本机听写没有完成，请重说一次或改用键入。";
const MISSING: &str = "找不到本机听写组件，请使用完整 Mac 安装包，或改用键入。";
const UNSUPPORTED: &str = "本机听写需要 macOS 26 或更高版本，仍可键入指令。";

pub(super) enum Update {
    Partial(String),
    Final {
        text: String,
        confidence: Option<f64>,
    },
}

pub(super) struct Dictation {
    audio: Option<mpsc::Sender<Vec<u8>>>,
    updates: mpsc::Receiver<Outcome<Update>>,
    worker: JoinHandle<()>,
    deadline: Instant,
}

impl Dictation {
    pub(super) fn start(language: String) -> Self {
        let (audio, rx) = mpsc::channel(512);
        let (tx, updates) = mpsc::channel(16);
        let worker = tokio::spawn(async move {
            let result = recognize(&language, rx, &tx).await;
            let _ = tx.send(result).await;
        });
        Self {
            audio: Some(audio),
            updates,
            worker,
            deadline: Instant::now() + Duration::from_secs(70),
        }
    }

    pub(super) fn feed(&self, bytes: Vec<u8>) -> bool {
        let Some(tx) = self.audio.as_ref() else {
            return false;
        };
        // A closed pipe can mean a more specific error is already on its way.
        !matches!(tx.try_send(bytes), Err(mpsc::error::TrySendError::Full(_)))
    }

    pub(super) fn finish(&mut self) {
        self.audio = None;
        self.deadline = Instant::now() + Duration::from_secs(10);
    }

    pub(super) async fn next(&mut self) -> Outcome<Update> {
        timeout_at(self.deadline, self.updates.recv())
            .await
            .map_err(|_| "本机听写超时，请重说或改用键入。")?
            .ok_or(FAILED)?
    }
}

impl Drop for Dictation {
    fn drop(&mut self) {
        self.worker.abort();
    }
}

pub(super) fn helper() -> Outcome<PathBuf> {
    if !cfg!(target_os = "macos") {
        return Err(UNSUPPORTED);
    }
    let mut path = std::env::current_exe().map_err(|_| MISSING)?;
    path.set_file_name("kotodama-speech");
    if path.is_symlink() || !path.is_file() {
        return Err(MISSING);
    }
    Ok(path)
}

#[derive(Deserialize)]
struct Message {
    event: String,
    text: String,
    // Older helpers and some locales provide no word scores.
    confidence: Option<f64>,
}

async fn recognize(
    language: &str,
    mut audio: mpsc::Receiver<Vec<u8>>,
    updates: &mpsc::Sender<Outcome<Update>>,
) -> Outcome<Update> {
    let mut child = Command::new(helper()?)
        .arg(language)
        .env_clear()
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .map_err(|_| MISSING)?;
    let mut stdin = child.stdin.take().ok_or(FAILED)?;
    let mut lines = BufReader::new(child.stdout.take().ok_or(FAILED)?).lines();
    let write = async move {
        while let Some(chunk) = audio.recv().await {
            if stdin.write_all(&chunk).await.is_err() {
                break;
            }
        }
        drop(stdin);
    };
    let read = async {
        let mut result = None;
        while let Some(line) = lines.next_line().await.map_err(|_| FAILED)? {
            let Message {
                event,
                text,
                confidence,
            } = serde_json::from_str(&line).map_err(|_| FAILED)?;
            if text.len() > 8192 || result.is_some() {
                return Err(FAILED);
            }
            match event.as_str() {
                "partial" => {
                    let _ = updates.try_send(Ok(Update::Partial(text)));
                }
                "final" if !text.trim().is_empty() => {
                    result = Some(Update::Final { text, confidence });
                }
                "error" => return Err(match text.as_str() {
                    "language" => {
                        "本机没有对应的语音资源，请在系统设置的键盘听写中添加该语言，或改用键入。"
                    }
                    "unsupported" => UNSUPPORTED,
                    "empty" => "没听清，请再说一次。",
                    _ => FAILED,
                }),
                _ => return Err(FAILED),
            }
        }
        result.ok_or(FAILED)
    };
    // Keep reading while writing: a stalled helper must never block the
    // gateway control lane. Let explicit helper errors end the turn early.
    let (_, transcript) = tokio::try_join!(
        async {
            write.await;
            Ok(())
        },
        read
    )?;
    if !child.wait().await.map_err(|_| FAILED)?.success() {
        return Err(FAILED);
    }
    Ok(transcript)
}
