use std::io::BufRead;
use std::path::PathBuf;

use clap::Parser;
use kotodama_gateway::{server::serve_with_token, GatewaySettings};
use kotodama_proto::app::{Event, Events};
use tokio::net::TcpListener;
use tokio::sync::oneshot;

/// Low-latency vision + voice gateway for realtime computer-use models.
///
/// Settings come from the `[gateway]` section of `kotodama.toml` (see `--config`);
/// flags given here override the file.
#[derive(Parser, Debug)]
#[command(version)]
struct Args {
    /// Config file [default: $KOTODAMA_CONFIG, ./kotodama.toml, next to the binary,
    /// or the user config dir, whichever exists first].
    #[arg(long)]
    config: Option<PathBuf>,
    /// Print the effective `[gateway]` settings as TOML and exit.
    #[arg(long)]
    print_config: bool,
    /// Address to accept desktop clients on [default: 127.0.0.1:7878].
    #[arg(long)]
    listen: Option<String>,
    /// Model backend: `mock`, `local` (on-device OCR), `direct` or a ws:// / wss:// URL.
    #[arg(long)]
    model: Option<String>,
    /// Chat completions base for direct mode. Use HTTPS or loopback HTTP.
    #[arg(long)]
    api_base: Option<String>,
    /// Vision model served by the direct chat completions endpoint.
    #[arg(long)]
    api_model: Option<String>,
    /// Direct dictation: auto, local Chinese/English on Mac, or disabled.
    #[arg(long, value_parser = ["auto", "zh-CN", "zh-TW", "en-US", "off"])]
    speech_language: Option<String>,
    /// With direct GLM-5.3-Flash and local Mac dictation, allow one request per
    /// utterance while you speak. The configured API receives a screenshot and
    /// a short, non-sensitive partial transcript without audio. The service may
    /// forward this upstream and use extra tokens. A draft cannot trigger input.
    #[arg(long)]
    speech_prefetch: bool,
    /// Allow one small, explicit reading scroll during local speech on Mac.
    /// Only on direct GLM-5.3-Flash. A later correction cannot undo the scroll.
    #[arg(long)]
    early_scroll: bool,
    /// With direct GLM-5.3-Flash and local Mac dictation, allow low-risk
    /// navigation, opening common apps or safe clicks before speech ends.
    /// A later correction cannot undo an action.
    #[arg(long)]
    early_navigation: bool,
    /// On Mac, allow direct GLM-5.3-Flash to receive an earlier frame from
    /// this session only when explicitly asked about a past screen.
    #[arg(long)]
    visual_recall: bool,
    /// Only allow visual guidance, no desktop actions or workspace tools.
    #[arg(long)]
    teaching: bool,
    /// Local session allowance in minutes, excluding pauses. 0 = unlimited.
    #[arg(long)]
    budget_minutes: Option<u32>,
    /// Pause after this many provider-reported tokens. 0 = unlimited.
    #[arg(long)]
    budget_tokens: Option<u64>,
    /// Remind at ten-percent intervals and pause at half of each allowance.
    #[arg(long)]
    budget_checkpoints: bool,
    /// Preferred model effort, independent of the client's action speed.
    #[arg(long,value_parser=["fast","balanced","thorough"])]
    model_speed: Option<String>,
    /// Safety policy TOML (defaults are used for missing fields).
    #[arg(long)]
    policy: Option<PathBuf>,
    /// Allow every action (no confirmations, no blocks). For sandboxes only.
    #[arg(long, conflicts_with = "policy")]
    unsafe_allow_all: bool,
    /// Record sessions under this directory for the training pipeline.
    #[arg(long)]
    record: Option<PathBuf>,
    /// Disable barge-in (user speech interrupting the model).
    #[arg(long)]
    no_barge_in: bool,
    /// Silence (ms) that ends a user turn; lower = snappier, higher = fewer cut-offs [default: 400].
    #[arg(long)]
    vad_end_ms: Option<u32>,
    /// Extra VAD threshold (dB) while the model's speech plays, so its echo in
    /// the mic does not interrupt it. 0 disables (e.g. with headphones or OS echo
    /// cancellation) [default: 12].
    #[arg(long)]
    echo_guard_db: Option<f32>,
    /// How long (ms) the echo guard stays on after the model's last audio [default: 300].
    #[arg(long)]
    echo_tail_ms: Option<u64>,
    /// Delay between outputs of the mock model [default: 30].
    #[arg(long)]
    mock_step_ms: Option<u64>,
    /// Write events as one JSON object per line.
    #[arg(long)]
    json: bool,
    /// Quit when standard input closes. For a program that starts this one: if it holds the other
    /// end of the pipe, its end is ours, too, even if it crashes.
    #[arg(long)]
    quit_on_eof: bool,
}

/// Waits for the end of standard input.
async fn eof(events: Events) {
    let (tell, ended) = oneshot::channel();
    // Not with tokio: a read that cannot be interrupted would keep the runtime from shutting down.
    std::thread::spawn(move || {
        let mut input = std::io::stdin().lock();
        if events.enabled() {
            // There are no gateway commands yet. Ignore any future ones.
            for line in input.split(b'\n') {
                let Ok(line) = line else { break };
                if !matches!(serde_json::from_slice::<serde_json::Value>(&line),
                    Ok(v) if v.get("type").is_some_and(|t| t.is_string()))
                {
                    events.send(Event::Error {
                        message: "expected a JSON object with a type".into(),
                    });
                }
            }
        } else {
            let _ = std::io::copy(&mut input, &mut std::io::sink());
        }
        let _ = tell.send(());
    });
    let _ = ended.await;
}

fn settings(args: &Args) -> anyhow::Result<(GatewaySettings, Option<PathBuf>)> {
    let (mut s, path) = GatewaySettings::load(args.config.as_deref())?;
    macro_rules! set {
        ($($f:ident),*) => {$( if let Some(v) = &args.$f { s.$f = v.clone(); } )*};
    }
    set!(
        listen,
        model,
        api_base,
        api_model,
        speech_language,
        budget_minutes,
        budget_tokens,
        vad_end_ms,
        echo_guard_db,
        echo_tail_ms,
        mock_step_ms
    );
    if args.record.is_some() {
        s.record = args.record.clone();
    }
    if let Some(p) = &args.policy {
        // A policy on the command line replaces whatever the file chose.
        s.policy_file = Some(p.clone());
        s.policy = None;
        s.unsafe_allow_all = false;
    }
    if args.unsafe_allow_all {
        s.unsafe_allow_all = true;
        s.policy_file = None;
        s.policy = None;
    }
    if args.no_barge_in {
        s.barge_in = false;
    }
    if args.speech_prefetch {
        s.speech_prefetch = true;
    }
    if args.early_scroll {
        s.early_scroll = true;
    }
    if args.early_navigation {
        s.early_navigation = true;
    }
    if args.visual_recall {
        s.visual_recall = true;
    }
    if args.teaching {
        s.teaching = true;
    }
    if args.budget_checkpoints {
        s.budget_checkpoints = true;
    }
    if let Some(speed) = &args.model_speed {
        s.model_speed = serde_json::from_value(serde_json::Value::String(speed.clone()))?;
    }
    Ok((s, path))
}

fn main() -> anyhow::Result<()> {
    // Before Tokio starts its workers.
    let token = unsafe { kotodama_proto::app::take_token() };
    let args = match Args::try_parse() {
        Ok(args) => args,
        // Even help and version text must stay off the event pipe.
        Err(e) if !e.use_stderr() && std::env::args_os().any(|a| a == "--json") => {
            eprint!("{e}");
            return Ok(());
        }
        Err(e) => e.exit(),
    };
    let log = tracing_subscriber::fmt().with_env_filter(
        tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
    );
    let events = if args.json {
        log.with_writer(std::io::stderr).init();
        Events::stdout(env!("CARGO_PKG_VERSION"))
    } else {
        log.init();
        Events::default()
    };
    let result = token.map_err(anyhow::Error::msg).and_then(|token| {
        let runtime = tokio::runtime::Runtime::new()?;
        let result = runtime.block_on(start(args, &events, token));
        // The listener has finished its session grace period. A discarded
        // blocking HTTP request must not hold the desktop helper alive for
        // the provider timeout after the user ends a session. This is the
        // process boundary only, never a deadline on an active task.
        runtime.shutdown_timeout(std::time::Duration::from_millis(250));
        result
    });
    events.end(result.as_ref().err().map(|e| format!("{e:#}")));
    result
}

async fn start(args: Args, events: &Events, token: Option<String>) -> anyhow::Result<()> {
    let (s, path) = settings(&args)?;
    if args.print_config {
        if args.json {
            eprint!("{}", s.to_toml());
        } else {
            print!("{}", s.to_toml());
        }
        return Ok(());
    }
    if let Some(p) = &path {
        tracing::info!("config: {}", p.display());
    }
    let mut cfg = s.session_config()?;
    cfg.events = events.clone();

    let listener = TcpListener::bind(&s.listen).await?;
    if args.json {
        events.send(Event::Listening {
            addr: listener.local_addr()?.to_string(),
        });
    }
    let stop = async {
        if args.quit_on_eof || args.json {
            eof(events.clone()).await;
        }
        if !args.quit_on_eof {
            std::future::pending::<()>().await;
        }
        tracing::info!("standard input closed: stopping");
    };
    tokio::select! {
        r = serve_with_token(listener, cfg, stop, token) => r,
        _ = tokio::signal::ctrl_c() => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn load_settings(path: &std::path::Path, flags: &[&str]) -> GatewaySettings {
        let args = Args::try_parse_from(
            ["gateway", "--config", path.to_str().unwrap()]
                .into_iter()
                .chain(flags.iter().copied()),
        )
        .unwrap();
        settings(&args).unwrap().0
    }

    #[test]
    fn navigation_and_recall_flags_enable_only_the_requested_option() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("gateway.toml");
        let load = |flags: &[&str]| {
            let s = load_settings(&path, flags);
            assert!(!s.early_scroll && !s.speech_prefetch);
            (s.early_navigation, s.visual_recall)
        };
        std::fs::write(
            &path,
            "[gateway]\nearly_navigation=false\nvisual_recall=false\n",
        )
        .unwrap();
        assert_eq!(load(&[]), (false, false));
        assert_eq!(load(&["--early-navigation"]), (true, false));
        assert_eq!(load(&["--visual-recall"]), (false, true));
        assert_eq!(
            load(&["--early-navigation", "--visual-recall"]),
            (true, true)
        );
        std::fs::write(&path, "[gateway]\nearly_navigation=true\n").unwrap();
        assert_eq!(load(&["--visual-recall"]), (true, true));
        std::fs::write(&path, "[gateway]\nvisual_recall=true\n").unwrap();
        assert_eq!(load(&["--early-navigation"]), (true, true));
    }

    #[test]
    fn speech_prefetch_never_grants_early_input() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("gateway.toml");
        let load = |extra: &[&str]| {
            let cfg = load_settings(&path, extra);
            assert!(!cfg.early_navigation && !cfg.visual_recall);
            (cfg.early_scroll, cfg.speech_prefetch)
        };
        std::fs::write(&path, "[gateway]\n").unwrap();
        assert_eq!(load(&[]), (false, false));
        assert_eq!(load(&["--speech-prefetch"]), (false, true));
        assert_eq!(load(&["--early-scroll"]), (true, false));
        std::fs::write(&path, "[gateway]\nearly_scroll=true\n").unwrap();
        assert_eq!(load(&["--speech-prefetch"]), (true, true));
    }

    #[test]
    fn speech_prefetch_flag_opts_in_without_overriding_a_file_when_absent() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("kotodama.toml");
        let load = |flags: &[&str]| load_settings(&path, flags).speech_prefetch;
        std::fs::write(&path, "[gateway]\nspeech_prefetch = false\n").unwrap();
        assert!(!load(&[]));
        assert!(load(&["--speech-prefetch"]));
        std::fs::write(&path, "[gateway]\nspeech_prefetch = true\n").unwrap();
        assert!(load(&[]));
    }
}
