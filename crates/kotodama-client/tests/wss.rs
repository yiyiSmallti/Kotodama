//! Both connections over TLS: client -> gateway -> model, each through a proxy that speaks nothing
//! but TLS, as in front of a real gateway or model server.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use futures_util::StreamExt;
use kotodama_client::capture::SyntheticScreen;
use kotodama_client::input::DryRunDriver;
use kotodama_client::{run, ClientConfig, ClientIo, UserInput};
use kotodama_gateway::{serve, BackendConfig, MockConfig, SessionConfig};
use kotodama_proto::{GatewayMsg, MediaPacket, ModelInput};
use rcgen::{BasicConstraints, CertificateParams, DnType, IsCa, Issuer, KeyPair};
use rustls::pki_types::PrivateKeyDer;
use rustls::ServerConfig;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tokio::time::timeout;
use tokio_rustls::TlsAcceptor;
use tokio_tungstenite::tungstenite::Message;

const HOST: &str = "127.0.0.1";

fn acceptor(cert: &rcgen::Certificate, key: &KeyPair) -> TlsAcceptor {
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let config = ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(
            vec![cert.der().clone()],
            PrivateKeyDer::Pkcs8(key.serialize_der().into()),
        )
        .unwrap();
    TlsAcceptor::from(Arc::new(config))
}

/// A server with a certificate of a new certificate authority, and that authority as PEM.
fn with_authority() -> (TlsAcceptor, String) {
    let mut params = CertificateParams::default();
    params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    params
        .distinguished_name
        .push(DnType::CommonName, "Kotodama test CA");
    let key = KeyPair::generate().unwrap();
    let pem = params.self_signed(&key).unwrap().pem();
    let ca = Issuer::new(params, key);
    let key = KeyPair::generate().unwrap();
    let cert = CertificateParams::new([HOST.into()])
        .unwrap()
        .signed_by(&key, &ca)
        .unwrap();
    (acceptor(&cert, &key), pem)
}

/// A server that signed its certificate itself, and that certificate as PEM.
fn self_signed() -> (TlsAcceptor, String) {
    let key = KeyPair::generate().unwrap();
    let cert = CertificateParams::new([HOST.into()])
        .unwrap()
        .self_signed(&key)
        .unwrap();
    (acceptor(&cert, &key), cert.pem())
}

/// Takes TLS off and passes the rest on to `to`. Gives its wss:// URL.
async fn tls_proxy(tls: TlsAcceptor, to: SocketAddr) -> String {
    let l = TcpListener::bind((HOST, 0)).await.unwrap();
    let url = format!("wss://{}", l.local_addr().unwrap());
    tokio::spawn(async move {
        while let Ok((tcp, _)) = l.accept().await {
            let tls = tls.clone();
            tokio::spawn(async move {
                let Ok(mut outside) = tls.accept(tcp).await else {
                    return; // the other side does not trust us
                };
                let mut inside = TcpStream::connect(to).await.unwrap();
                let _ = tokio::io::copy_bidirectional(&mut outside, &mut inside).await;
            });
        }
    });
    url
}

/// Reports the start of a session and the first picture.
async fn fake_model() -> (SocketAddr, mpsc::UnboundedReceiver<&'static str>) {
    let l = TcpListener::bind((HOST, 0)).await.unwrap();
    let addr = l.local_addr().unwrap();
    let (tx, rx) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        let (tcp, _) = l.accept().await.unwrap();
        let mut ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
        while let Some(Ok(m)) = ws.next().await {
            let seen = match m {
                Message::Text(t) => match serde_json::from_str(&t).unwrap() {
                    ModelInput::SessionStart { .. } => "start",
                    _ => continue,
                },
                Message::Binary(b) => match MediaPacket::decode(&b).unwrap() {
                    MediaPacket::Video(_) => "video",
                    _ => continue,
                },
                _ => continue,
            };
            let _ = tx.send(seen);
        }
    });
    (addr, rx)
}

async fn gateway(backend: BackendConfig) -> SocketAddr {
    let l = TcpListener::bind((HOST, 0)).await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(serve(l, SessionConfig::new(backend)));
    addr
}

struct Client {
    events: mpsc::UnboundedReceiver<GatewayMsg>,
    done: tokio::task::JoinHandle<anyhow::Result<()>>,
    _user: mpsc::Sender<UserInput>,
}

fn client(gateway_url: String) -> Client {
    let (user, user_rx) = mpsc::channel(1);
    let (ev_tx, events) = mpsc::unbounded_channel();
    let cfg = ClientConfig {
        gateway_url,
        ..Default::default()
    };
    let done = tokio::spawn(run(
        cfg,
        Box::new(SyntheticScreen::new(640, 480)),
        Box::new(|| Ok(Box::new(DryRunDriver::new(false)) as _)),
        ClientIo::new(user_rx, ev_tx),
    ));
    Client {
        events,
        done,
        _user: user,
    }
}

async fn soon<T>(f: impl std::future::Future<Output = T>) -> T {
    timeout(Duration::from_secs(20), f)
        .await
        .expect("timed out")
}

/// One test, because the trusted certificates are the same for the whole process.
#[test]
fn wss_both_ways() {
    let (authority, ca_pem) = with_authority();
    let (own, own_pem) = self_signed();
    let (stranger, _) = with_authority();
    let dir = tempfile::tempdir().unwrap();
    let trusted = dir.path().join("trusted.pem");
    std::fs::write(&trusted, ca_pem + &own_pem).unwrap();
    // In place of the certificates of the system. No other thread runs yet.
    std::env::set_var("SSL_CERT_FILE", &trusted);
    std::env::remove_var("SSL_CERT_DIR");

    let rt = tokio::runtime::Runtime::new().unwrap();
    rt.block_on(async {
        // Trusted: a session goes through both connections.
        let (model, mut seen) = fake_model().await;
        let url = tls_proxy(own, model).await;
        let gw = gateway(BackendConfig::Ws { url }).await;
        let mut c = client(tls_proxy(authority, gw).await);
        assert_eq!(soon(seen.recv()).await, Some("start"));
        assert_eq!(soon(seen.recv()).await, Some("video"));
        let m = soon(c.events.recv()).await;
        assert!(matches!(m, Some(GatewayMsg::Welcome { .. })), "{m:?}");
        c.done.abort();

        // The client refuses a gateway that it does not trust.
        let gw = gateway(BackendConfig::Mock(MockConfig::default())).await;
        let c = client(tls_proxy(stranger.clone(), gw).await);
        let e = soon(c.done).await.unwrap().unwrap_err().to_string();
        assert!(e.contains("invalid peer certificate"), "{e}");

        // So does the gateway with a model server, and says so.
        let url = tls_proxy(stranger, gw).await;
        let gw = gateway(BackendConfig::Ws { url }).await;
        let mut c = client(format!("ws://{gw}"));
        let e = loop {
            match soon(c.events.recv()).await.expect("client closed") {
                GatewayMsg::Error { message, .. } => break message,
                _ => continue,
            }
        };
        assert!(e.contains("invalid peer certificate"), "{e}");
    });
}
