use std::path::PathBuf;
use std::time::Duration;

use clap::Parser;
use kotodama_gateway::{serve, BackendConfig, MockConfig, SafetyPolicy, SessionConfig};
use tokio::net::TcpListener;

/// Low-latency vision + voice gateway for realtime computer-use models.
#[derive(Parser, Debug)]
#[command(version)]
struct Args {
    /// Address to accept desktop clients on.
    #[arg(long, default_value = "127.0.0.1:7878")]
    listen: String,
    /// Model backend: `mock`, or the ws:// / wss:// URL of a realtime model server.
    #[arg(long, default_value = "mock")]
    model: String,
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
    /// Silence (ms) that ends a user turn; lower = snappier, higher = fewer cut-offs.
    #[arg(long, default_value_t = 400)]
    vad_end_ms: u32,
    /// Extra VAD threshold (dB) while the model's speech plays, so its echo in
    /// the mic does not interrupt it. 0 disables (e.g. with headphones or OS echo cancellation).
    #[arg(long, default_value_t = 12.0)]
    echo_guard_db: f32,
    /// How long (ms) the echo guard stays on after the model's last audio.
    #[arg(long, default_value_t = 300)]
    echo_tail_ms: u64,
    /// Delay between outputs of the mock model.
    #[arg(long, default_value_t = 30)]
    mock_step_ms: u64,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .init();
    let args = Args::parse();

    let backend = if args.model == "mock" {
        BackendConfig::Mock(MockConfig {
            step_delay: Duration::from_millis(args.mock_step_ms),
        })
    } else if args.model.starts_with("ws://") || args.model.starts_with("wss://") {
        BackendConfig::Ws {
            url: args.model.clone(),
        }
    } else {
        anyhow::bail!("--model must be `mock` or a ws:// URL");
    };

    let mut cfg = SessionConfig::new(backend);
    cfg.policy = match (&args.policy, args.unsafe_allow_all) {
        (Some(p), _) => SafetyPolicy::from_toml_file(p)?,
        (None, true) => SafetyPolicy::permissive(),
        (None, false) => SafetyPolicy::default(),
    };
    cfg.barge_in = !args.no_barge_in;
    cfg.vad.end_ms = args.vad_end_ms;
    cfg.record_dir = args.record;
    cfg.echo_guard_db = args.echo_guard_db;
    cfg.echo_tail_ms = args.echo_tail_ms;

    let listener = TcpListener::bind(&args.listen).await?;
    tokio::select! {
        r = serve(listener, cfg) => r,
        _ = tokio::signal::ctrl_c() => Ok(()),
    }
}
