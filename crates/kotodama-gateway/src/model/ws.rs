//! WebSocket backend: connects to an external realtime video-stream model.
//!
//! The model server must implement the protocol in `docs/realtime-model-protocol.md`:
//! JSON text frames carry [`ModelInput`] / [`ModelOutput`], binary frames carry
//! [`MediaPacket`]s (video + mic audio in, speech audio out).

use futures_util::{SinkExt, StreamExt};
use kotodama_proto::{MediaPacket, ModelInput, ModelOutput};
use tokio_tungstenite::tungstenite::Message;
use tracing::{debug, warn};

use super::{BackendEnd, ModelEvent, ModelIn};

pub async fn spawn(url: &str, start: ModelInput, end: BackendEnd) -> anyhow::Result<()> {
    // For wss://. Fails if there is a provider already, which is as good.
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    // No Nagle, with or without TLS: frames are small and latency matters more than throughput.
    let (ws, _) = tokio_tungstenite::connect_async_with_config(url, None, true).await?;
    let (mut sink, mut stream) = ws.split();
    // Advertise the extension only on this link, never to the desktop.
    let mut start = serde_json::to_value(start)?;
    start["audio_out_epoch"] = true.into();
    sink.send(Message::Text(serde_json::to_string(&start)?.into()))
        .await?;

    let BackendEnd {
        mut input,
        video,
        events,
    } = end;

    // Writer: ordered control/audio first, then the newest video frame.
    let ev_w = events.clone();
    tokio::spawn(async move {
        let res: anyhow::Result<()> = async {
            loop {
                tokio::select! {
                    biased;
                    m = input.recv() => match m {
                        Some(ModelIn::WsBoundary { control, audio_epoch }) => {
                            let mut message = serde_json::to_value(control)?;
                            message["audio_epoch"] = audio_epoch.into();
                            sink.send(Message::Text(serde_json::to_string(&message)?.into())).await?;
                        }
                        Some(ModelIn::Control(c)) => {
                            let end = matches!(c, ModelInput::SessionEnd);
                            sink.send(Message::Text(serde_json::to_string(&c)?.into())).await?;
                            if end { break; }
                        }
                        Some(ModelIn::DirectDiscardLeadIn | ModelIn::ContinueDecision(_) | ModelIn::DirectText { .. } | ModelIn::DirectResumeBudget { .. } | ModelIn::DirectReview(_)) => continue,
                        Some(ModelIn::Audio(a)) => sink.send(Message::Binary(MediaPacket::AudioIn(a).encode().into())).await?,
                        Some(ModelIn::Crop(f)) => sink.send(Message::Binary(MediaPacket::Crop(f).encode().into())).await?,
                        None => break,
                    },
                    v = video.take() => match v {
                        Some((frame, dropped)) => {
                            if dropped > 0 {
                                let msg = ModelInput::FramesDropped { count: dropped };
                                sink.send(Message::Text(serde_json::to_string(&msg)?.into())).await?;
                            }
                            sink.send(Message::Binary(MediaPacket::Video(frame).encode().into())).await?;
                        }
                        None => break,
                    },
                }
            }
            let _ = sink.send(Message::Close(None)).await;
            Ok(())
        }
        .await;
        if let Err(e) = res {
            let _ = ev_w
                .send(ModelEvent::Closed(Some(format!("model write failed: {e}"))))
                .await;
        }
    });

    // Reader.
    tokio::spawn(async move {
        let mut tagged = false;
        let mut reason = None;
        while let Some(msg) = stream.next().await {
            match msg {
                Ok(Message::Text(t)) => match serde_json::from_str::<ModelOutput>(&t) {
                    Ok(out) => {
                        if events.send(ModelEvent::Output(out)).await.is_err() {
                            return;
                        }
                    }
                    Err(e) => warn!(
                        "bad model message at line {} column {}",
                        e.line(),
                        e.column()
                    ),
                },
                Ok(Message::Binary(b)) => match MediaPacket::decode(&b) {
                    Ok(MediaPacket::TaggedAudioOut { audio_epoch, chunk }) => {
                        tagged = true;
                        if events
                            .send(ModelEvent::Audio {
                                audio_epoch: Some(audio_epoch),
                                chunk,
                            })
                            .await
                            .is_err()
                        {
                            return;
                        }
                    }
                    Ok(MediaPacket::AudioOut(chunk)) if !tagged => {
                        if events
                            .send(ModelEvent::Audio {
                                audio_epoch: None,
                                chunk,
                            })
                            .await
                            .is_err()
                        {
                            return;
                        }
                    }
                    Ok(other) => debug!(
                        "ignoring media packet from model: {:?}",
                        std::mem::discriminant(&other)
                    ),
                    Err(e) => warn!("bad media packet from model: {e}"),
                },
                Ok(Message::Close(_)) => break,
                Ok(_) => {}
                Err(e) => {
                    reason = Some(format!("model read failed: {e}"));
                    break;
                }
            }
        }
        let _ = events.send(ModelEvent::Closed(reason)).await;
    });
    Ok(())
}
