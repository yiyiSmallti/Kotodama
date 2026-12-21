use std::path::PathBuf;

use clap::{Parser, Subcommand};
use kotodama_train::{export, pcm_to_wav, session_stats, CoordSpace, ExportConfig, Session};

/// Kotodama training pipeline: recorded sessions -> datasets.
#[derive(Parser, Debug)]
#[command(version)]
struct Args {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand, Debug)]
enum Cmd {
    /// Print per-session statistics (actions, outcomes, latency) as JSON lines.
    Stats { sessions: PathBuf },
    /// Build dataset.jsonl / rejected.jsonl / manifest.json from recordings.
    Export {
        sessions: PathBuf,
        #[arg(long)]
        out: PathBuf,
        #[arg(long, default_value_t = 4)]
        context_frames: usize,
        #[arg(long, default_value_t = 4000)]
        context_ms: u64,
        #[arg(long, default_value_t = 1500)]
        group_gap_ms: u64,
        #[arg(long, default_value_t = 2000)]
        idle_margin_ms: u64,
        #[arg(long, default_value_t = 1000)]
        idle_every_ms: u64,
        /// Idle samples per act sample.
        #[arg(long, default_value_t = 1.0)]
        idle_ratio: f64,
        /// Write target coordinates as 0..1000 of the frame instead of stream pixels.
        #[arg(long)]
        normalized_coords: bool,
    },
    /// Convert a session's microphone recording to WAV.
    Wav {
        session: PathBuf,
        #[arg(long)]
        out: PathBuf,
    },
}

fn main() -> anyhow::Result<()> {
    match Args::parse().cmd {
        Cmd::Stats { sessions } => {
            for s in Session::load_all(&sessions)? {
                println!("{}", serde_json::to_string(&session_stats(&s))?);
            }
        }
        Cmd::Export {
            sessions,
            out,
            context_frames,
            context_ms,
            group_gap_ms,
            idle_margin_ms,
            idle_every_ms,
            idle_ratio,
            normalized_coords,
        } => {
            let cfg = ExportConfig {
                coords: if normalized_coords {
                    CoordSpace::Norm1000
                } else {
                    CoordSpace::Pixels
                },
                context_frames,
                context_ms,
                group_gap_ms,
                idle_margin_ms,
                idle_every_ms,
                idle_ratio,
            };
            let stats = export(&sessions, &out, &cfg)?;
            println!("{}", serde_json::to_string_pretty(&stats)?);
        }
        Cmd::Wav { session, out } => {
            let frames = pcm_to_wav(&session, &out)?;
            eprintln!("wrote {} ({frames} sample frames)", out.display());
        }
    }
    Ok(())
}
