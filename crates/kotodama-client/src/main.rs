use std::collections::VecDeque;
use std::path::PathBuf;

use clap::{Parser, ValueEnum};
use kotodama_client::audio::{read_wav, spawn_file_source};
use kotodama_client::capture::{ScreenSource, SyntheticScreen};
use kotodama_client::input::{DryRunDriver, InputDriver};
use kotodama_client::{run, ClientConfig, ClientIo, DriverFactory, UserInput};
use kotodama_proto::GatewayMsg;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::sync::mpsc;

#[derive(Clone, Copy, Debug, ValueEnum)]
enum Screen {
    /// Moving test pattern (no display needed).
    Synthetic,
    /// The real display (build with `--features native`).
    Native,
}

/// Realtime computer-use client: streams your screen and voice, runs the model's actions.
#[derive(Parser, Debug)]
#[command(version)]
struct Args {
    #[arg(long, default_value = "ws://127.0.0.1:7878")]
    gateway: String,
    #[arg(long, value_enum, default_value = "synthetic")]
    screen: Screen,
    /// Monitor index for `--screen native` (default: primary).
    #[arg(long)]
    monitor: Option<usize>,
    /// Actually move the mouse and press keys. Without it, actions are only logged.
    #[arg(long)]
    live: bool,
    /// Capture the default microphone (build with `--features mic`).
    #[arg(long, conflicts_with = "audio_file")]
    mic: bool,
    /// Stream a 16-bit PCM WAV file as if it were the microphone.
    #[arg(long)]
    audio_file: Option<PathBuf>,
    /// Long edge of stream frames.
    #[arg(long, default_value_t = 1280)]
    max_edge: u32,
    /// Max frames per second while the screen changes.
    #[arg(long, default_value_t = 8.0)]
    fps: f32,
    /// Keyframes per second while the screen is static.
    #[arg(long, default_value_t = 1.0)]
    idle_fps: f32,
    #[arg(long, default_value_t = 70)]
    jpeg_quality: u8,
    /// Refuse queued actions as stale once this fraction of the screen changed
    /// after the frame they were planned on (0 disables).
    #[arg(long, default_value_t = 0.3)]
    stale_threshold: f32,
    /// Long-edge limit for full-resolution crops the model asks for (larger regions are downscaled).
    #[arg(long, default_value_t = 1280)]
    crop_max_edge: u32,
    #[arg(long, default_value_t = 90)]
    crop_jpeg_quality: u8,
    /// Standing instructions for the model.
    #[arg(long)]
    instructions: Option<String>,
    /// Local kill switch: moving the mouse or pressing Esc stops the model at once
    /// (build with `--features kill-switch`; X11, macOS with accessibility permission, Windows).
    #[arg(long)]
    kill_switch: bool,
}

/// Screen source, its origin in the OS input space, and physical pixels per input unit.
type OpenedScreen = (Box<dyn ScreenSource>, (i32, i32), f32);

fn open_screen(args: &Args) -> anyhow::Result<OpenedScreen> {
    match args.screen {
        Screen::Synthetic => Ok((Box::new(SyntheticScreen::new(1920, 1080)), (0, 0), 1.0)),
        #[cfg(feature = "native")]
        Screen::Native => {
            let s = kotodama_client::capture::NativeScreen::open(args.monitor)?;
            let origin = s.origin();
            // macOS input works in logical points; elsewhere input matches capture pixels.
            let input_scale = if cfg!(target_os = "macos") {
                s.scale_factor()
            } else {
                1.0
            };
            Ok((Box::new(s), origin, input_scale))
        }
        #[cfg(not(feature = "native"))]
        Screen::Native => {
            anyhow::bail!("this build has no native capture; rebuild with `--features native`")
        }
    }
}

fn driver_factory(
    live: bool,
    origin: (i32, i32),
    input_scale: f32,
) -> anyhow::Result<DriverFactory> {
    if !live {
        return Ok(Box::new(|| {
            Ok(Box::new(DryRunDriver::new(true)) as Box<dyn InputDriver>)
        }));
    }
    #[cfg(feature = "native")]
    {
        Ok(Box::new(move || {
            Ok(Box::new(kotodama_client::input::NativeDriver::new(
                origin,
                input_scale,
            )?) as Box<dyn InputDriver>)
        }))
    }
    #[cfg(not(feature = "native"))]
    {
        let _ = (origin, input_scale);
        anyhow::bail!("--live needs a build with `--features native`")
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .init();
    let args = Args::parse();

    let (screen, origin, input_scale) = open_screen(&args)?;
    let make_driver = driver_factory(args.live, origin, input_scale)?;
    if !args.live {
        eprintln!(
            "dry run: actions are logged, not performed (pass --live to control the desktop)"
        );
    }

    // Audio.
    #[cfg(feature = "mic")]
    let mut _mic_guard: Option<kotodama_client::audio::MicSource> = None;
    let audio = if let Some(path) = &args.audio_file {
        let (tx, rx) = mpsc::channel(256);
        spawn_file_source(read_wav(path)?, tx);
        Some(rx)
    } else if args.mic {
        #[cfg(feature = "mic")]
        {
            let (tx, rx) = mpsc::channel(256);
            _mic_guard = Some(kotodama_client::audio::MicSource::start(tx)?);
            Some(rx)
        }
        #[cfg(not(feature = "mic"))]
        anyhow::bail!("--mic needs a build with `--features mic`")
    } else {
        None
    };

    let takeover_probe = if args.kill_switch {
        #[cfg(feature = "kill-switch")]
        {
            Some(Box::new(|| {
                Ok(Box::new(kotodama_client::takeover::NativeProbe::open()?)
                    as Box<dyn kotodama_client::takeover::InputProbe>)
            }) as kotodama_client::takeover::ProbeFactory)
        }
        #[cfg(not(feature = "kill-switch"))]
        anyhow::bail!("--kill-switch needs a build with `--features kill-switch`")
    } else {
        None
    };
    let (trip_tx, mut trip_rx) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        while let Some(trip) = trip_rx.recv().await {
            eprintln!("STOPPED: you took over ({trip:?}); the model is paused for a moment");
        }
    });

    let (user_tx, user_rx) = mpsc::channel(64);
    let (ev_tx, mut ev_rx) = mpsc::unbounded_channel::<GatewayMsg>();
    let pending = std::sync::Arc::new(std::sync::Mutex::new(VecDeque::<String>::new()));

    // Gateway events -> terminal.
    let p2 = pending.clone();
    tokio::spawn(async move {
        while let Some(m) = ev_rx.recv().await {
            match m {
                GatewayMsg::Welcome { session_id, .. } => eprintln!(
                    "connected, session {session_id}. Type to talk; /stop cancels, /quit exits."
                ),
                GatewayMsg::AssistantText {
                    text,
                    is_final: true,
                } => eprintln!("model: {text}"),
                GatewayMsg::UserTranscript {
                    text,
                    is_final: true,
                } => eprintln!("you: {text}"),
                GatewayMsg::Action {
                    action_id, action, ..
                } => eprintln!(
                    "action {action_id}: {}",
                    serde_json::to_string(&action).unwrap_or_default()
                ),
                GatewayMsg::ConfirmAction {
                    action_id,
                    action,
                    reason,
                } => {
                    eprintln!(
                        "CONFIRM {action_id}: {} ({reason}) — approve? [y/N]",
                        serde_json::to_string(&action).unwrap_or_default()
                    );
                    p2.lock().unwrap().push_back(action_id);
                }
                GatewayMsg::Cancel { reason, .. } => {
                    eprintln!("cancelled queued actions ({reason})")
                }
                GatewayMsg::Vad { speaking, .. } => {
                    eprintln!("{}", if speaking { "[listening…]" } else { "[…]" })
                }
                GatewayMsg::Escalate { reason, context } => eprintln!(
                    "ESCALATED: {reason}{}",
                    context.map(|c| format!(" {c}")).unwrap_or_default()
                ),
                GatewayMsg::Error { message } => eprintln!("gateway error: {message}"),
                _ => {}
            }
        }
    });

    // Terminal -> user input.
    tokio::spawn(async move {
        let mut lines = BufReader::new(tokio::io::stdin()).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            let line = line.trim().to_string();
            let confirm = pending.lock().unwrap().pop_front();
            let input = match (confirm, line.as_str()) {
                (Some(id), l) => UserInput::Confirm {
                    action_id: id,
                    approved: matches!(l, "y" | "Y" | "yes"),
                },
                (None, "") => continue,
                (None, "/stop") => UserInput::Stop,
                (None, "/quit") => UserInput::Quit,
                (None, _) => UserInput::Text(line),
            };
            let quit = input == UserInput::Quit;
            if user_tx.send(input).await.is_err() || quit {
                break;
            }
        }
        let _ = user_tx.send(UserInput::Quit).await;
    });

    let cfg = ClientConfig {
        gateway_url: args.gateway.clone(),
        max_edge: args.max_edge,
        max_pixels: (args.max_edge as u64) * (args.max_edge as u64) * 10 / 16,
        max_fps: args.fps,
        idle_fps: args.idle_fps,
        jpeg_quality: args.jpeg_quality,
        stale_change_fraction: args.stale_threshold,
        crop_max_edge: args.crop_max_edge,
        crop_jpeg_quality: args.crop_jpeg_quality,
        instructions: args.instructions.clone(),
        ..Default::default()
    };
    run(
        cfg,
        screen,
        make_driver,
        ClientIo {
            audio,
            user: user_rx,
            events: ev_tx,
            takeover_probe,
            takeovers: Some(trip_tx),
        },
    )
    .await
}
