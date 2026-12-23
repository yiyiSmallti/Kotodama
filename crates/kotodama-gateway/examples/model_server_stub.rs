//! A minimal realtime model server speaking the Kotodama model protocol.
//!
//! Start here when you plug in a real video-stream model: replace
//! `ModelState::on_frame` / `on_audio` / `on_text` with calls into your model
//! and send back `ModelOutput`s as soon as they are decoded.
//!
//! ```sh
//! cargo run -p kotodama-gateway --example model_server_stub -- 127.0.0.1:9000
//! cargo run -p kotodama-gateway -- --model ws://127.0.0.1:9000
//! cargo run -p kotodama-client --bin kotodama
//! ```

use futures_util::{SinkExt, StreamExt};
use kotodama_proto::{Action, MediaPacket, ModelInput, ModelOutput, Point};
use tokio::net::TcpListener;
use tokio_tungstenite::tungstenite::Message;

#[derive(Default)]
struct ModelState {
    frames: u64,
    audio_ms: u64,
    last_frame: Option<u32>,
    next_id: u64,
    last_interrupt: u64,
}

impl ModelState {
    fn on_frame(&mut self, seq: u32, _jpeg: &[u8]) -> Vec<ModelOutput> {
        // A real model would encode the frame into its streaming context here.
        self.frames += 1;
        self.last_frame = Some(seq);
        Vec::new()
    }

    fn on_audio(&mut self, samples: &[i16], sample_rate: u32) -> Vec<ModelOutput> {
        self.audio_ms += samples.len() as u64 * 1000 / sample_rate.max(1) as u64;
        Vec::new()
    }

    fn on_text(&mut self, text: &str) -> Vec<ModelOutput> {
        let mut out = vec![ModelOutput::Text {
            text: format!(
                "stub saw {} frames, {} ms audio; you said {text:?}",
                self.frames, self.audio_ms
            ),
            is_final: true,
        }];
        // Toy behaviour: "click X Y" clicks there.
        let parts: Vec<&str> = text.split_whitespace().collect();
        if let ["click", x, y] = parts.as_slice() {
            if let (Ok(x), Ok(y)) = (x.parse(), y.parse()) {
                self.next_id += 1;
                out.push(ModelOutput::Action {
                    action_id: format!("stub-{}", self.next_id),
                    action: Action::Click {
                        at: Some(Point::new(x, y)),
                        button: Default::default(),
                        count: 1,
                        modifiers: vec![],
                    },
                    frame_seq: self.last_frame,
                    crop: None,
                    after_interrupt: Some(self.last_interrupt),
                });
            }
        }
        out.push(ModelOutput::TurnDone {
            after_interrupt: Some(self.last_interrupt),
        });
        out
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let addr = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "127.0.0.1:9000".into());
    let listener = TcpListener::bind(&addr).await?;
    eprintln!("stub model listening on ws://{addr}");
    loop {
        let (tcp, _) = listener.accept().await?;
        tokio::spawn(async move {
            let Ok(ws) = tokio_tungstenite::accept_async(tcp).await else {
                return;
            };
            let (mut tx, mut rx) = ws.split();
            let mut st = ModelState::default();
            while let Some(Ok(msg)) = rx.next().await {
                let outs = match msg {
                    Message::Binary(b) => match MediaPacket::decode(&b) {
                        Ok(MediaPacket::Video(f)) => st.on_frame(f.seq, &f.jpeg),
                        Ok(MediaPacket::AudioIn(a)) => st.on_audio(&a.samples, a.sample_rate),
                        _ => Vec::new(),
                    },
                    Message::Text(t) => match serde_json::from_str::<ModelInput>(&t) {
                        Ok(ModelInput::SessionStart {
                            session_id, stream, ..
                        }) => {
                            eprintln!(
                                "session {session_id}: stream {}x{}",
                                stream.geometry.stream.width, stream.geometry.stream.height
                            );
                            Vec::new()
                        }
                        Ok(ModelInput::UserText { text, .. }) => st.on_text(&text),
                        Ok(ModelInput::Interrupt {
                            reason,
                            interrupt_id,
                            ..
                        }) => {
                            st.last_interrupt = interrupt_id;
                            eprintln!("interrupted: {reason}");
                            Vec::new()
                        }
                        Ok(ModelInput::SessionEnd) => break,
                        Ok(_) => Vec::new(),
                        Err(e) => {
                            eprintln!("bad input: {e}");
                            Vec::new()
                        }
                    },
                    Message::Close(_) => break,
                    _ => Vec::new(),
                };
                for o in outs {
                    if tx
                        .send(Message::Text(serde_json::to_string(&o).unwrap().into()))
                        .await
                        .is_err()
                    {
                        return;
                    }
                }
            }
        });
    }
}
