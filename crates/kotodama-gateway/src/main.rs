use std::path::PathBuf;

use clap::Parser;
use kotodama_gateway::{serve_until, GatewaySettings};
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
    /// Model backend: `mock`, or the ws:// / wss:// URL of a realtime model server [default: mock].
    #[arg(long)]
    model: Option<String>,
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
    /// Quit when standard input closes. For a program that starts this one: if it holds the other
    /// end of the pipe, its end is ours, too, even if it crashes.
    #[arg(long)]
    quit_on_eof: bool,
}

/// Waits for the end of standard input.
async fn eof() {
    let (tell, ended) = oneshot::channel();
    // Not with tokio: a read that cannot be interrupted would keep the runtime from shutting down.
    std::thread::spawn(move || {
        let _ = std::io::copy(&mut std::io::stdin().lock(), &mut std::io::sink());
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
    Ok((s, path))
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .init();
    let args = Args::parse();
    let (s, path) = settings(&args)?;
    if args.print_config {
        print!("{}", s.to_toml());
        return Ok(());
    }
    if let Some(p) = &path {
        tracing::info!("config: {}", p.display());
    }
    let cfg = s.session_config()?;

    let listener = TcpListener::bind(&s.listen).await?;
    let stop = async {
        if !args.quit_on_eof {
            std::future::pending::<()>().await;
        }
        eof().await;
        tracing::info!("standard input closed: stopping");
    };
    tokio::select! {
        r = serve_until(listener, cfg, stop) => r,
        _ = tokio::signal::ctrl_c() => Ok(()),
    }
}
