use std::io::ErrorKind;
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use axum::Router;
use axum::body::Body;
use axum::routing::any;
use hyper::Request;
use hyper::body::Incoming;
use rustls::ServerConfig;
use tokio::net::{TcpListener, TcpStream};
use tokio::time::{Instant, sleep, timeout};
use tokio_rustls::TlsAcceptor;
use tower::Service;
use tracing::{debug, error, info};

use crate::proxy::{self, ProxyState};
use crate::tls::resolver::CertResolver;

/// How long the daemon waits for a port that nobody listens on.
pub const PATIENCE: Duration = Duration::from_secs(90);

/// What the daemon logs when it starts waiting. `start` looks for this.
pub const WAITING: &str = "waiting for macOS to release the port";

/// Binds the HTTPS port, and waits if only closed connections are in the way.
///
/// macOS remembers those for up to a minute, and until then lets nobody have
/// the port except the user who had it before. That happens when this takes
/// over from 0.1.x, which ran as root, while a browser is connected.
pub async fn bind(addr: SocketAddr) -> Result<TcpListener> {
    let deadline = Instant::now() + PATIENCE;
    let mut waiting = false;
    loop {
        let error = match TcpListener::bind(addr).await {
            Ok(listener) => return Ok(listener),
            Err(e) => e,
        };
        if error.kind() != ErrorKind::AddrInUse
            || Instant::now() > deadline
            || somebody_listens(addr.port()).await
        {
            return Err(error).with_context(|| format!("failed to bind HTTPS server to {addr}"));
        }
        if !waiting {
            info!(%addr, "{WAITING}");
            waiting = true;
        }
        sleep(Duration::from_millis(250)).await;
    }
}

async fn somebody_listens(port: u16) -> bool {
    let connecting = TcpStream::connect((Ipv4Addr::LOCALHOST, port));
    // macOS can also leave this hanging when nobody listens.
    matches!(timeout(Duration::from_secs(1), connecting).await, Ok(Ok(_)))
}

pub async fn serve(
    listener: TcpListener,
    cert_resolver: Arc<CertResolver>,
    proxy_state: ProxyState,
) -> Result<()> {
    let tls_config = ServerConfig::builder()
        .with_no_client_auth()
        .with_cert_resolver(cert_resolver);

    let tls_acceptor = TlsAcceptor::from(Arc::new(tls_config));

    let app = Router::new()
        .fallback(any(proxy::handler))
        .with_state(proxy_state);

    info!(addr = %listener.local_addr()?, "HTTPS server listening");

    loop {
        let (stream, peer_addr) = match listener.accept().await {
            Ok(conn) => conn,
            Err(e) => {
                error!(error = %e, "failed to accept TCP connection");
                continue;
            }
        };

        let acceptor = tls_acceptor.clone();
        let app = app.clone();

        tokio::spawn(async move {
            let tls_stream = match acceptor.accept(stream).await {
                Ok(s) => s,
                Err(e) => {
                    debug!(error = %e, %peer_addr, "TLS handshake failed");
                    return;
                }
            };

            let io = hyper_util::rt::TokioIo::new(tls_stream);

            let tower_service = app;
            let hyper_service = hyper::service::service_fn(move |req: Request<Incoming>| {
                let mut svc = tower_service.clone();
                async move { svc.call(req.map(Body::new)).await }
            });

            if let Err(e) =
                hyper_util::server::conn::auto::Builder::new(hyper_util::rt::TokioExecutor::new())
                    .serve_connection_with_upgrades(io, hyper_service)
                    .await
            {
                debug!(error = %e, %peer_addr, "connection error");
            }
        });
    }
}
