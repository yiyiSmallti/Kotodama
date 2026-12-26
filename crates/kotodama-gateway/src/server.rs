//! WebSocket accept loop.

use std::future::Future;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use tokio::net::TcpListener;
use tokio::task::JoinSet;
use tracing::{info, warn};

use crate::session::{run_session, SessionConfig};

/// How long sessions may go on after the gateway was told to stop. A client that stops together
/// with us needs a moment to say goodbye, and only then is its recording complete.
const GRACE: Duration = Duration::from_secs(5);

/// Serves clients on `listener` until the task is dropped.
pub async fn serve(listener: TcpListener, cfg: SessionConfig) -> anyhow::Result<()> {
    serve_until(listener, cfg, std::future::pending()).await
}

/// Serves clients on `listener` until `stop`. Then nobody new gets in, and the sessions have a
/// few seconds to end by themselves.
pub async fn serve_until(
    listener: TcpListener,
    cfg: SessionConfig,
    stop: impl Future<Output = ()>,
) -> anyhow::Result<()> {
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
    let mut sessions = JoinSet::new();
    tokio::pin!(stop);
    loop {
        let (tcp, peer) = tokio::select! {
            c = listener.accept() => c?,
            Some(_) = sessions.join_next() => continue,
            () = &mut stop => break,
        };
        let _ = tcp.set_nodelay(true);
        let cfg = cfg.clone();
        let n = counter.fetch_add(1, Ordering::Relaxed) + 1;
        let session_id = format!("s{boot}-{n}");
        sessions.spawn(async move {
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
    drop(listener);
    let all = async { while sessions.join_next().await.is_some() {} };
    if tokio::time::timeout(GRACE, all).await.is_err() {
        warn!("stopping with {} sessions open", sessions.len());
    }
    Ok(())
}
