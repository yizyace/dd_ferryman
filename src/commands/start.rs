use std::process::ExitCode;
use std::sync::Arc;

use anyhow::{Context, Result};
use tokio::net::{TcpListener, UdpSocket};
use tokio::signal::unix::{SignalKind, signal};
use tracing::info;

use super::status;
use crate::health::{self, Health};
use crate::service::Service;
use crate::settings::{DNS_ADDR, HTTPS_ADDR};
use crate::{dns, paths, proxy, server, tls};

/// Makes sure the daemon is running, then reports like `status` does. Fine to
/// call at any time.
pub fn run() -> Result<ExitCode> {
    if health::check()? == Health::Stopped {
        Service::current()?.start()?;
    }
    status::run()
}

/// The daemon itself, which is what launchd runs.
pub async fn run_foreground() -> Result<()> {
    info!(pid = std::process::id(), "dd-ferryman starting");

    let ca = tls::ca::load_or_create_ca()?;
    let cert_resolver = Arc::new(tls::resolver::CertResolver::new(ca));
    let proxy_state = proxy::ProxyState::new(paths::apps_dir()?);

    // Claim both ports before answering on either: a daemon that answers DNS
    // is taken to be fully up.
    let dns_addr = DNS_ADDR.addr()?;
    let dns_socket = UdpSocket::bind(dns_addr)
        .await
        .with_context(|| format!("failed to bind DNS server to {dns_addr}"))?;
    let https_addr = HTTPS_ADDR.addr()?;
    let https_listener = TcpListener::bind(https_addr)
        .await
        .with_context(|| format!("failed to bind HTTPS server to {https_addr}"))?;

    let mut sigterm = signal(SignalKind::terminate()).context("failed to listen for SIGTERM")?;
    let mut sigint = signal(SignalKind::interrupt()).context("failed to listen for SIGINT")?;

    tokio::select! {
        result = tokio::spawn(dns::serve(dns_socket)) => {
            result?.context("DNS server failed")?;
        }
        result = tokio::spawn(server::serve(https_listener, cert_resolver, proxy_state)) => {
            result?.context("HTTPS server failed")?;
        }
        _ = sigterm.recv() => info!("received SIGTERM"),
        _ = sigint.recv() => info!("received SIGINT"),
    }

    info!("dd-ferryman stopped");
    Ok(())
}
