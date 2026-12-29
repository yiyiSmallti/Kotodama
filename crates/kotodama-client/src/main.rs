mod app;

use std::io::BufRead;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use clap::Parser;
use kotodama_client::audio::{read_wav, spawn_file_source};
use kotodama_client::capture::{ScreenSource, SyntheticScreen};
use kotodama_client::input::{DryRunDriver, InputDriver};
use kotodama_client::playback::Player;
use kotodama_client::takeover::{ProbeFactory, Trip};
use kotodama_client::ui::{Monitor, Pending, Stage};
use kotodama_client::watch::{Unwatched, Watch};
use kotodama_client::{
    run, ClientIo, ClientSettings, DriverFactory, Mouse, Overlay, Screen, UserInput,
};
use kotodama_proto::app::{Event, Events};
use kotodama_proto::{GatewayMsg, Point};
use tokio::sync::mpsc;

/// Realtime computer-use client: streams your screen and voice, runs the model's actions.
///
/// Settings come from the `[client]` section of `kotodama.toml` (see `--config`);
/// flags given here override the file.
#[derive(Parser, Debug)]
#[command(name = "kotodama", version)]
struct Args {
    /// Offer tools on a trusted directory. JSON dry runs only rehearse approvals.
    #[arg(long)]
    workspace: Option<PathBuf>,
    /// Offer write and edit, requiring local approval on stdin for each request.
    #[arg(long, requires = "workspace")]
    workspace_write: bool,
    /// Offer unsandboxed bash and PowerShell with per-command local approval.
    #[arg(long, requires = "workspace")]
    workspace_shell: bool,
    /// Config file [default: $KOTODAMA_CONFIG, ./kotodama.toml, next to the binary,
    /// or the user config dir, whichever exists first].
    #[arg(long)]
    config: Option<PathBuf>,
    /// Print the effective `[client]` settings as TOML and exit.
    #[arg(long)]
    print_config: bool,
    /// Gateway URL, ws:// or wss:// [default: ws://127.0.0.1:7878].
    #[arg(long)]
    gateway: Option<String>,
    /// Screen source [default: synthetic].
    #[arg(long, value_enum)]
    screen: Option<Screen>,
    /// Monitor index for `--screen native` (default: primary).
    #[arg(long)]
    monitor: Option<usize>,
    /// Actually click and press keys. Without it, actions are only logged.
    #[arg(long, conflicts_with = "dry_run")]
    live: bool,
    /// Refuse input to this process's windows. May be given more than once.
    #[arg(long, value_name = "PID", value_parser = clap::value_parser!(u32).range(1..))]
    keep_off_pid: Vec<u32>,
    /// Whose pointer the model uses [default: virtual].
    #[arg(long, value_enum)]
    mouse: Option<Mouse>,
    /// Show on the screen what goes on (build with `--features overlay`) [default: auto].
    #[arg(long, value_enum)]
    overlay: Option<Overlay>,
    /// Only log actions, even if the config file says `live = true`.
    #[arg(long)]
    dry_run: bool,
    /// Capture the default microphone (build with `--features mic`).
    #[arg(long, conflicts_with = "audio_file")]
    mic: bool,
    /// Do not play the model's voice.
    #[arg(long)]
    no_speaker: bool,
    /// Stream a 16-bit PCM WAV file as if it were the microphone.
    #[arg(long)]
    audio_file: Option<PathBuf>,
    /// Long edge of stream frames [default: 1280].
    #[arg(long)]
    max_edge: Option<u32>,
    /// Max frames per second while the screen changes [default: 24].
    #[arg(long)]
    fps: Option<f32>,
    /// Keyframes per second while the screen is static [default: 2].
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
    /// Local mouse and keyboard pacing, independent of model inference.
    #[arg(long,value_parser=["deliberate","balanced","fast"])]
    action_speed: Option<String>,
    /// Do not let Esc stop the model at once, nor moving the mouse if the model uses yours.
    #[arg(long)]
    no_kill_switch: bool,
    /// The opposite, which is the default.
    #[arg(long, conflicts_with = "no_kill_switch")]
    kill_switch: bool,
    /// Read commands and write events as one JSON object per line.
    #[arg(long)]
    json: bool,
    /// Quit when standard input closes, also with the overlay open. For a program that starts this
    /// one: if it holds the other end of the pipe, its end is ours, too, even if it crashes.
    #[arg(long)]
    quit_on_eof: bool,
}

/// How long the session may take to end in order after the program that started us is gone. More
/// than [`run`] allows itself for giving back the user's keys.
const LAST_WORDS: Duration = Duration::from_secs(6);

/// File settings with the flags that were given applied on top.
fn settings(args: &Args) -> anyhow::Result<(ClientSettings, Option<PathBuf>)> {
    let (mut s, path) = ClientSettings::load(args.config.as_deref())?;
    macro_rules! set {
        ($($f:ident),*) => {$( if let Some(v) = &args.$f { s.$f = v.clone(); } )*};
    }
    set!(
        gateway,
        screen,
        mouse,
        overlay,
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
    if let Some(speed) = &args.action_speed {
        s.action_speed = serde_json::from_value(serde_json::Value::String(speed.clone()))?;
    }
    if args.audio_file.is_some() {
        s.audio_file = args.audio_file.clone();
        s.mic = false;
    }
    if args.mic {
        s.mic = true;
        s.audio_file = None;
    }
    if args.no_speaker {
        s.speaker = false;
    }
    if args.live {
        s.live = true;
    }
    if args.dry_run {
        s.live = false;
    }
    if args.kill_switch || args.no_kill_switch {
        s.kill_switch = args.kill_switch;
    }
    Ok((s, path))
}

/// The screen to stream, and where it lies on the desktop.
#[cfg_attr(not(feature = "native"), allow(dead_code))]
struct Captured {
    source: Box<dyn ScreenSource>,
    /// Its top left corner in the units of the system's input.
    origin: (i32, i32),
    /// Pixels per such unit.
    scale: f32,
}

fn open_screen(args: &ClientSettings) -> anyhow::Result<Captured> {
    match args.screen {
        Screen::Synthetic => Ok(Captured {
            source: Box::new(SyntheticScreen::new(1920, 1080)),
            origin: (0, 0),
            scale: 1.0,
        }),
        #[cfg(feature = "native")]
        Screen::Native => {
            let s = kotodama_client::capture::NativeScreen::open(args.monitor)?;
            Ok(Captured {
                origin: s.origin(),
                // macOS input works in logical points; elsewhere input matches capture pixels.
                scale: if cfg!(target_os = "macos") {
                    s.scale_factor()
                } else {
                    1.0
                },
                source: Box::new(s),
            })
        }
        #[cfg(not(feature = "native"))]
        Screen::Native => {
            anyhow::bail!("this build has no native capture; rebuild with `--features native`")
        }
    }
}

/// Opens the overlay if it is wanted. From then on pictures of the screen are taken without it.
fn open_overlay(args: &ClientSettings, screen: &mut Captured) -> anyhow::Result<Option<Stage>> {
    let native = args.screen == Screen::Native;
    let force = match args.overlay {
        Overlay::Off => return Ok(None),
        Overlay::Auto if !native || !cfg!(feature = "overlay") => return Ok(None),
        Overlay::Auto => false,
        Overlay::On => true,
    };
    anyhow::ensure!(
        native,
        "the overlay needs the real display (--screen native)"
    );
    let monitor = Monitor {
        origin: screen.origin,
        size: screen.source.size(),
    };
    match Stage::open(monitor, &args.look, force) {
        Ok((stage, eye)) => {
            if let Some(eye) = eye {
                screen.source = eye;
            }
            Ok(Some(stage))
        }
        Err(e) if force => Err(e.context("opening the overlay")),
        Err(e) => {
            tracing::warn!("nothing is shown on the screen: {e:#}");
            Ok(None)
        }
    }
}

/// Chooses who carries out the actions, and tells whether they have a pointer of their own.
fn driver(
    args: &ClientSettings,
    screen: &Captured,
    start: Point,
) -> anyhow::Result<(DriverFactory, bool)> {
    if !args.live {
        let dry = move || {
            let mut d = DryRunDriver::new(true);
            d.pos = Some(start);
            Ok(Box::new(d) as Box<dyn InputDriver>)
        };
        return Ok((Box::new(dry), true));
    }
    #[cfg(feature = "native")]
    {
        use kotodama_client::hand::{self, Realm};
        let (origin, scale) = (screen.origin, screen.scale);
        if args.mouse == Mouse::Virtual {
            let realm = Realm {
                origin,
                scale,
                start,
            };
            match hand::open(realm) {
                Ok(d) => return Ok((Box::new(move || Ok(d as Box<dyn InputDriver>)), true)),
                Err(e) => {
                    tracing::warn!("the model has no pointer of its own and moves yours: {e:#}")
                }
            }
        }
        let real = move || {
            let d = kotodama_client::input::NativeDriver::new(origin, scale)?;
            Ok(Box::new(d) as Box<dyn InputDriver>)
        };
        Ok((Box::new(real), false))
    }
    #[cfg(not(feature = "native"))]
    {
        let _ = (screen, Mouse::Real);
        anyhow::bail!("--live needs a build with `--features native`")
    }
}

/// What keeps a device going, and what comes from it or goes there.
type Device<T> = (Option<Box<dyn std::any::Any>>, Option<T>);

/// The microphone, if there is one. Without it, there is still the keyboard to talk to the model.
#[cfg(feature = "mic")]
fn microphone() -> anyhow::Result<Device<kotodama_client::capture::MicReceiver>> {
    let (tx, rx) = kotodama_client::capture::microphone_channel(32);
    Ok(match kotodama_client::audio::MicSource::start_live(tx) {
        Ok(guard) => (Some(Box::new(guard)), Some(rx)),
        Err(e) => {
            tracing::warn!("the model will not hear you: {e:#}");
            (None, None)
        }
    })
}

#[cfg(not(feature = "mic"))]
fn microphone() -> anyhow::Result<Device<kotodama_client::capture::MicReceiver>> {
    anyhow::bail!("--mic needs a build with `--features mic`")
}

/// The loudspeaker, if there is one. The guard keeps it playing.
fn speaker(watch: Arc<dyn Watch>) -> Device<Player> {
    #[cfg(feature = "speaker")]
    match kotodama_client::playback::Speaker::start(watch) {
        Ok((guard, player)) => return (Some(Box::new(guard)), Some(player)),
        Err(e) => tracing::warn!("the model's voice will not be heard: {e:#}"),
    }
    #[cfg(not(feature = "speaker"))]
    let _ = watch;
    (None, None)
}

/// Sees what the user does with mouse and keyboard, where that matters.
#[cfg(feature = "native")]
fn probe(args: &ClientSettings, own_pointer: bool) -> Option<ProbeFactory> {
    use kotodama_client::takeover::InputProbe;
    let live = args.live;
    if args.screen == Screen::Synthetic || !(args.kill_switch || live && own_pointer) {
        return None;
    }
    Some(Box::new(move || match kotodama_client::hand::probe() {
        Err(e) if !live => {
            tracing::warn!("Esc will not stop the model: {e:#}");
            Ok(Box::new(Blind) as Box<dyn InputProbe>)
        }
        p => p,
    }))
}

#[cfg(feature = "native")]
struct Blind;

#[cfg(feature = "native")]
impl kotodama_client::takeover::InputProbe for Blind {
    fn sample(&mut self) -> Option<kotodama_client::takeover::InputSample> {
        None
    }
}

#[cfg(not(feature = "native"))]
fn probe(_: &ClientSettings, _: bool) -> Option<ProbeFactory> {
    None
}

/// What a line typed at a question means, if it is an answer. Empty is a no.
fn answer(line: &str) -> Option<bool> {
    match line.to_lowercase().as_str() {
        "y" | "yes" | "是" | "好" => Some(true),
        "" | "n" | "no" | "否" | "不" => Some(false),
        _ => None,
    }
}

/// Prints what the gateway says.
async fn report(mut events: mpsc::UnboundedReceiver<GatewayMsg>) {
    while let Some(m) = events.recv().await {
        match m {
            GatewayMsg::BudgetNotice { tokens, percent } => {
                let item = if tokens { "tokens" } else { "session time" };
                eprintln!("Budget reminder: at least {percent}% of {item} used.");
            }
            GatewayMsg::TokenUsage {
                tokens,
                budget_tokens,
            } => {
                if tokens == 0 {
                    eprintln!(
                        "session token budget {budget_tokens} (requires model usage reports)"
                    );
                } else if budget_tokens == 0 {
                    eprintln!("session {tokens} reported tokens");
                } else {
                    eprintln!("session {tokens}/{budget_tokens} reported tokens");
                }
            }
            GatewayMsg::Usage {
                elapsed_s,
                budget_s,
                actions,
                paused,
            } => {
                eprintln!(
                    "session {elapsed_s}s, budget {budget_s}s (0 = unlimited), {actions} actions"
                );
                if paused {
                    eprintln!("Paused. Use /continue-budget to resume (and extend any exhausted allowance) or /quit to end this session.");
                }
            }
            GatewayMsg::Annotation { annotation } => eprintln!("annotation: {annotation:?}"),
            GatewayMsg::Welcome { session_id, .. } => eprintln!(
                "connected, session {session_id}. Type to talk. /mic on|off, /speaker on|off, /stop cancels, /quit exits."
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
                    "CONFIRM {action_id}: {} — approve? [y/N]",
                    kotodama_client::ui::review_question(&action, &reason).0
                );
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
            GatewayMsg::Error { message, .. } => match kotodama_proto::direct_pause_summary(&message) {
                Some(summary) => eprintln!("{summary}"),
                None => eprintln!("gateway error: {message}"),
            },
            _ => {}
        }
    }
}

/// What the end of the input means.
#[derive(Clone, Copy, PartialEq)]
enum Eof {
    /// Nothing; there are other ways to quit.
    Ignore,
    Quit,
    /// Nobody is left to notice if we hang.
    QuitForSure,
}

fn terminal(line: &str, pending: &Pending) -> Option<UserInput> {
    Some(match line.trim() {
        "/stop" => UserInput::Stop,
        "/mic on" => UserInput::Listen(true),
        "/mic off" => UserInput::Listen(false),
        "/speaker on" => UserInput::Speaker(true),
        "/speaker off" => UserInput::Speaker(false),
        "/continue-budget" => UserInput::ContinueBudget,
        "/quit" => UserInput::Quit,
        l if l.starts_with("/allow-tool ") || l.starts_with("/deny-tool ") => {
            UserInput::WorkspaceReply {
                number: l.split_once(' ')?.1.parse().ok()?,
                approved: l.starts_with("/allow-tool "),
            }
        }
        l => match answer(l).and_then(|a| Some((pending.current()?, a))) {
            Some((action_id, approved)) => UserInput::Confirm {
                action_id,
                approved,
            },
            None if l.is_empty() => return None,
            None => UserInput::Text(l.into()),
        },
    })
}

#[test]
fn terminal_audio_controls_do_not_answer_a_pending_question() {
    let pending = Pending::default();
    pending.set(Some("review".into()));
    for (line, expected) in [
        ("/mic off", UserInput::Listen(false)),
        ("/mic on", UserInput::Listen(true)),
        ("/speaker off", UserInput::Speaker(false)),
        ("/speaker on", UserInput::Speaker(true)),
    ] {
        assert_eq!(terminal(line, &pending), Some(expected));
    }
    assert_eq!(pending.current().as_deref(), Some("review"));
}

/// Hears what the user types.
fn listen(user: mpsc::Sender<UserInput>, pending: Arc<Pending>, eof: Eof, events: Events) {
    for line in std::io::stdin().lock().split(b'\n') {
        let Ok(line) = line else { break };
        let input = if events.enabled() {
            match app::input(&line) {
                Ok(input) => input,
                Err(e) => {
                    events.send(Event::Error {
                        message: e.to_string(),
                    });
                    continue;
                }
            }
        } else {
            let Ok(line) = std::str::from_utf8(&line) else {
                break;
            };
            terminal(line, &pending)
        };
        let Some(input) = input else { continue };
        let last = input == UserInput::Quit;
        if user.blocking_send(input).is_err() || last {
            return;
        }
    }
    if eof == Eof::QuitForSure {
        std::thread::spawn(move || {
            std::thread::sleep(LAST_WORDS);
            tracing::warn!("the session does not end; leaving anyway");
            events.end(Some("session timed out after EOF".into()));
            std::process::exit(1);
        });
    }
    if eof != Eof::Ignore {
        let _ = user.blocking_send(UserInput::Quit);
    }
}

/// Ends the session in order when somebody presses Ctrl+C, closes the terminal or logs out: the
/// model may have borrowed something of the user's just then. Whoever insists need not wait.
fn quit_when_told(user: &mpsc::Sender<UserInput>, events: &Events) {
    macro_rules! on {
        ($signal:expr) => {
            if let Ok(mut signal) = $signal {
                let user = user.clone();
                let events = events.clone();
                tokio::spawn(async move {
                    signal.recv().await;
                    let _ = user.send(UserInput::Quit).await;
                    signal.recv().await;
                    events.end(Some("interrupted".into()));
                    std::process::exit(130);
                });
            }
        };
    }
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        on!(signal(SignalKind::interrupt()));
        on!(signal(SignalKind::terminate()));
        on!(signal(SignalKind::hangup()));
    }
    #[cfg(windows)]
    {
        use tokio::signal::windows as signal;
        on!(signal::ctrl_c());
        on!(signal::ctrl_break());
        on!(signal::ctrl_close());
        on!(signal::ctrl_logoff());
        on!(signal::ctrl_shutdown());
    }
}

fn main() -> anyhow::Result<()> {
    // Still single-threaded, even before the native libraries start.
    let token = unsafe { kotodama_proto::app::take_token() };
    #[cfg(feature = "native")]
    kotodama_client::hand::prepare();
    let cli = match Args::try_parse() {
        Ok(args) => args,
        // Even help and version text must stay off the event pipe.
        Err(e) if !e.use_stderr() && std::env::args_os().any(|a| a == "--json") => {
            eprint!("{e}");
            return Ok(());
        }
        Err(e) => e.exit(),
    };
    let mut filter =
        tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into());
    if matches!(token, Ok(Some(_))) {
        // Tungstenite traces the entire request, even sensitive headers.
        filter = filter.add_directive("tungstenite::handshake::client=off".parse().unwrap());
    }
    let log = tracing_subscriber::fmt().with_env_filter(filter);
    let events = if cli.json {
        log.with_writer(std::io::stderr).init();
        Events::stdout(env!("CARGO_PKG_VERSION"))
    } else {
        log.init();
        Events::default()
    };
    let result = token
        .map_err(anyhow::Error::msg)
        .and_then(|token| start(cli, &events, token));
    events.end(result.as_ref().err().map(|e| format!("{e:#}")));
    result
}

/// A synthetic frame has neither a reliable input origin nor a takeover
/// monitor. Reject mismatches after applying CLI overrides, before opening IO.
fn check_input_source(args: &ClientSettings) -> anyhow::Result<()> {
    anyhow::ensure!(
        !args.live || args.screen == Screen::Native,
        "real input requires a real screen (--screen native); use --dry-run with synthetic frames"
    );
    Ok(())
}

#[test]
fn live_input_requires_native_capture_but_rehearsals_do_not() {
    let mut config = ClientSettings::default();
    for screen in [Screen::Native, Screen::Synthetic] {
        config.screen = screen;
        for live in [false, true] {
            config.live = live;
            assert_eq!(
                check_input_source(&config).is_ok(),
                !live || screen == Screen::Native
            );
        }
    }
}

fn start(cli: Args, events: &Events, token: Option<String>) -> anyhow::Result<()> {
    let (args, config_path) = settings(&cli)?;
    if cli.print_config {
        if cli.json {
            eprint!("{}", args.to_toml());
        } else {
            print!("{}", args.to_toml());
        }
        return Ok(());
    }
    check_input_source(&args)?;
    match &config_path {
        Some(p) => tracing::info!("config: {}", p.display()),
        None => tracing::debug!("no config file; using defaults and flags"),
    }
    // Windows may be opened on the main thread only, so everything else runs on others.
    let rt = tokio::runtime::Runtime::new().context("starting the runtime")?;
    let _here = rt.enter();

    #[cfg(target_os = "macos")]
    if cli.json {
        app::permissions(events);
    }
    let mut screen = open_screen(&args)?;
    let stage = open_overlay(&args, &mut screen)?;
    let mut cfg = args.client_config();
    cfg.keep_off_pid = cli.keep_off_pid;
    if let Some(root) = &cli.workspace {
        // The app can rehearse approvals too. Only live sessions may run tools.
        anyhow::ensure!(args.live || cli.json, "workspace access requires live mode");
        let mut workspace = kotodama_client::workspace::Workspace::new(
            root,
            cli.workspace_write,
            cli.workspace_shell,
        )?;
        workspace.dry_run = !args.live;
        workspace.events = events.clone();
        cfg.workspace = Some(workspace);
    }
    let geometry = cfg.geometry(screen.source.size());
    let start = match &stage {
        Some(s) => s.start(),
        None => Point::new(geometry.screen.width as i32 / 2, 40),
    };
    let (make_driver, own_pointer) = driver(&args, &screen, start)?;
    if !args.live {
        eprintln!(
            "dry run: actions are logged, not performed (pass --live to control the desktop)"
        );
    }
    cfg.own_pointer = own_pointer;
    cfg.glide = args.look.glide && stage.is_some();

    // Audio.
    let audio = if let Some(path) = &args.audio_file {
        let (tx, rx) = mpsc::channel(256);
        spawn_file_source(read_wav(path)?, tx);
        Some(rx)
    } else {
        None
    };
    let (_microphone, mut live_mic) = if audio.is_none() && args.mic {
        microphone()?
    } else {
        (None, None)
    };
    let has_input = audio.is_some() || live_mic.is_some();
    let watch = match &stage {
        Some(s) => s.watch(geometry, own_pointer, has_input, args.live),
        None => Arc::new(Unwatched),
    };
    let watch: Arc<dyn Watch> = if cli.json {
        let app = app::App {
            island: watch,
            events: events.clone(),
        };
        if let Some(input) = &mut live_mic {
            app.bind_mic(input);
        }
        Arc::new(app)
    } else {
        watch
    };
    let (_speaker, player) = if args.speaker {
        speaker(watch.clone())
    } else {
        (None, None)
    };

    let takeover_probe = probe(&args, own_pointer);
    let (trip_tx, mut trip_rx) = mpsc::unbounded_channel();
    rt.spawn(async move {
        while let Some(trip) = trip_rx.recv().await {
            let what = match trip {
                Trip::Once => {
                    eprintln!("Esc once more stops the model");
                    continue;
                }
                Trip::Escape => "you pressed Esc",
                Trip::MouseMoved { .. } => "you took the mouse",
            };
            eprintln!("STOPPED: {what}; the model is paused for a moment");
        }
    });

    let (user, user_rx) = mpsc::channel(64);
    let (ev_tx, ev_rx) = mpsc::unbounded_channel();
    let io = ClientIo::new(user_rx, ev_tx);
    if cli.json {
        drop(ev_rx);
    } else {
        rt.spawn(report(ev_rx));
    }
    {
        // Reading cannot be interrupted, so nobody waits for this thread.
        let (user, pending) = (user.clone(), io.pending.clone());
        let eof = match (cli.quit_on_eof, &stage) {
            (true, _) => Eof::QuitForSure,
            (false, None) => Eof::Quit,
            (false, Some(_)) => Eof::Ignore,
        };
        let events = events.clone();
        std::thread::spawn(move || listen(user, pending, eof, events));
    }
    quit_when_told(&user, events);

    let io = ClientIo {
        token,
        audio,
        live_mic,
        player,
        takeover_probe,
        takeovers: Some(trip_tx),
        watch: watch.clone(),
        ..io
    };
    let client = rt.spawn(async move {
        let r = run(cfg, screen.source, make_driver, io).await;
        watch.ended();
        r
    });
    if let Some(stage) = stage {
        let act = |input: UserInput| {
            let _ = user.blocking_send(app::island_input(input));
        };
        let reposition = |position: &'static str| {
            events.send(Event::Dock {
                position: position.into(),
            })
        };
        let resize = |points| events.send(Event::IslandHeight { points });
        if let Err(e) = stage.run_with_layout(act, reposition, resize) {
            tracing::warn!("{e:#}; the session goes on in the terminal");
        }
    }
    rt.block_on(client)?
}
