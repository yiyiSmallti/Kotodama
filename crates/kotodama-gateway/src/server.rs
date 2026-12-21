//! WebSocket accept loop.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use tokio::net::TcpListener;
use tracing::{info, warn};

use crate::session::{run_session, SessionConfig};

/// Serves clients on `listener` until the task is dropped.
pub async fn serve(listener: TcpListener, cfg: SessionConfig) -> anyhow::Result<()> {
    let cfg = Arc::new(cfg);
    let counter = Arc::new(AtomicU64::new(0));
    let boot = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    info!(
        "gateway listening on {} (model: {})",
        listener.local_addr()?,
        cfg.backend.describe()
    );
    loop {
        let (tcp, peer) = listener.accept().await?;
        let _ = tcp.set_nodelay(true);
        let cfg = cfg.clone();
        let n = counter.fetch_add(1, Ordering::Relaxed) + 1;
        let session_id = format!("s{boot}-{n}");
        tokio::spawn(async move {
            let ws = match tokio_tungstenite::accept_async(tcp).await {
                Ok(ws) => ws,
                Err(e) => return warn!(%peer, "websocket handshake failed: {e}"),
            };
            info!(%peer, session = %session_id, "client connected");
            if let Err(e) = run_session(ws, (*cfg).clone(), session_id.clone()).await {
                warn!(session = %session_id, "session ended with error: {e}");
            }
        });
    }
}
