use std::path::PathBuf;

use clap::Parser;
use kotodama_client::audio::{read_wav, spawn_file_source};
use kotodama_client::capture::{ScreenSource, SyntheticScreen};
use kotodama_client::input::{DryRunDriver, InputDriver};
use kotodama_client::{run, ClientIo, ClientSettings, DriverFactory, Screen, UserInput};
use kotodama_proto::GatewayMsg;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::sync::mpsc;

/// Realtime computer-use client: streams your screen and voice, runs the model's actions.
///
/// Settings come from the `[client]` section of `kotodama.toml` (see `--config`);
/// flags given here override the file.
#[derive(Parser, Debug)]
#[command(name = "kotodama", version)]
struct Args {
    /// Config file [default: $KOTODAMA_CONFIG, ./kotodama.toml, next to the binary,
    /// or the user config dir, whichever exists first].
    #[arg(long)]
    config: Option<PathBuf>,
    /// Print the effective `[client]` settings as TOML and exit.
    #[arg(long)]
    print_config: bool,
    /// Gateway URL [default: ws://127.0.0.1:7878].
    #[arg(long)]
    gateway: Option<String>,
    /// Screen source [default: synthetic].
    #[arg(long, value_enum)]
    screen: Option<Screen>,
    /// Monitor index for `--screen native` (default: primary).
    #[arg(long)]
    monitor: Option<usize>,
    /// Actually move the mouse and press keys. Without it, actions are only logged.
    #[arg(long, conflicts_with = "dry_run")]
    live: bool,
    /// Only log actions, even if the config file says `live = true`.
    #[arg(long)]
    dry_run: bool,
    /// Capture the default microphone (build with `--features mic`).
    #[arg(long, conflicts_with = "audio_file")]
    mic: bool,
    /// Stream a 16-bit PCM WAV file as if it were the microphone.
    #[arg(long)]
    audio_file: Option<PathBuf>,
    /// Long edge of stream frames [default: 1280].
    #[arg(long)]
    max_edge: Option<u32>,
    /// Max frames per second while the screen changes [default: 8].
    #[arg(long)]
    fps: Option<f32>,
    /// Keyframes per second while the screen is static [default: 1].
    #[arg(long)]
    idle_fps: Option<f32>,
    /// [default: 70]
    #[arg(long)]
    jpeg_quality: Option<u8>,
    /// Refuse queued actions as stale once this fraction of the screen changed
    /// after the frame they were planned on; 0 disables [default: 0.3].
    #[arg(long)]
    stale_threshold: Option<f32>,
    /// Long-edge limit for full-resolution crops the model asks for [default: 1280].
    #[arg(long)]
    crop_max_edge: Option<u32>,
    /// [default: 90]
    #[arg(long)]
    crop_jpeg_quality: Option<u8>,
    /// Standing instructions for the model.
    #[arg(long)]
    instructions: Option<String>,
    /// Local kill switch: moving the mouse or pressing Esc stops the model at once
    /// (build with `--features kill-switch`; X11, macOS with accessibility permission, Windows).
    #[arg(long)]
    kill_switch: bool,
}

/// File settings with the flags that were given applied on top.
fn settings(args: &Args) -> anyhow::Result<(ClientSettings, Option<PathBuf>)> {
    let (mut s, path) = ClientSettings::load(args.config.as_deref())?;
    macro_rules! set {
        ($($f:ident),*) => {$( if let Some(v) = &args.$f { s.$f = v.clone(); } )*};
    }
    set!(
        gateway,
        screen,
        max_edge,
        fps,
        idle_fps,
        jpeg_quality,
        stale_threshold,
        crop_max_edge,
        crop_jpeg_quality
    );
    if args.monitor.is_some() {
        s.monitor = args.monitor;
    }
    if args.instructions.is_some() {
        s.instructions = args.instructions.clone();
    }
    if args.audio_file.is_some() {
        s.audio_file = args.audio_file.clone();
        s.mic = false;
    }
    if args.mic {
        s.mic = true;
        s.audio_file = None;
    }
    if args.live {
        s.live = true;
    }
    if args.dry_run {
        s.live = false;
    }
    if args.kill_switch {
        s.kill_switch = true;
    }
    Ok((s, path))
}

/// Screen source, its origin in the OS input space, and physical pixels per input unit.
type OpenedScreen = (Box<dyn ScreenSource>, (i32, i32), f32);

fn open_screen(args: &ClientSettings) -> anyhow::Result<OpenedScreen> {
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

/// What a line typed at a question means, if it is an answer. Empty is a no.
fn answer(line: &str) -> Option<bool> {
    match line.to_lowercase().as_str() {
        "y" | "yes" | "是" | "好" => Some(true),
        "" | "n" | "no" | "否" | "不" => Some(false),
        _ => None,
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .init();
    let cli = Args::parse();
    let (args, config_path) = settings(&cli)?;
    if cli.print_config {
        print!("{}", args.to_toml());
        return Ok(());
    }
    match &config_path {
        Some(p) => tracing::info!("config: {}", p.display()),
        None => tracing::debug!("no config file; using defaults and flags"),
    }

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
    let pending = std::sync::Arc::new(std::sync::Mutex::new(None::<String>));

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
                    *p2.lock().unwrap() = Some(action_id);
                }
                GatewayMsg::Cancel { reason, .. } => {
                    *p2.lock().unwrap() = None;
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
            let input = match line.as_str() {
                "/stop" => UserInput::Stop,
                "/quit" => UserInput::Quit,
                l => match (answer(l), pending.lock().unwrap().take()) {
                    (Some(approved), Some(action_id)) => UserInput::Confirm {
                        action_id,
                        approved,
                    },
                    // Anything else is said to the model, which settles the question, too.
                    (_, asked) => {
                        *pending.lock().unwrap() = asked;
                        if l.is_empty() {
                            continue;
                        }
                        UserInput::Text(line)
                    }
                },
            };
            let quit = input == UserInput::Quit;
            if user_tx.send(input).await.is_err() || quit {
                break;
            }
        }
        let _ = user_tx.send(UserInput::Quit).await;
    });

    let cfg = args.client_config();
    run(
        cfg,
        screen,
        make_driver,
        ClientIo {
            audio,
            takeover_probe,
            takeovers: Some(trip_tx),
            ..ClientIo::new(user_rx, ev_tx)
        },
    )
    .await
}
