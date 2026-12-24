//! Sends real HTTPS requests through the proxy to a small scripted app.

use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use dd_ferryman::proxy::ProxyState;
use dd_ferryman::server;
use dd_ferryman::tls::ca;
use dd_ferryman::tls::resolver::CertResolver;
use http_body_util::BodyExt;
use hyper::body::Incoming;
use hyper::{Request, Response};
use hyper_util::rt::TokioIo;
use rustls::pki_types::ServerName;
use rustls::{ClientConfig, RootCertStore};
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::timeout;
use tokio_rustls::TlsConnector;

const PATIENCE: Duration = Duration::from_secs(2);

struct Proxy {
    addr: std::net::SocketAddr,
    tls: TlsConnector,
    apps: TempDir,
}

impl Proxy {
    async fn start() -> Self {
        let ca = ca::generate_ca().unwrap();
        let mut roots = RootCertStore::empty();
        roots.add(ca.cert.der().clone()).unwrap();
        let client = ClientConfig::builder()
            .with_root_certificates(roots)
            .with_no_client_auth();

        let apps = TempDir::new().unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(server::serve(
            listener,
            Arc::new(CertResolver::new(ca)),
            ProxyState::new(apps.path().to_owned()),
        ));

        Self {
            addr,
            tls: TlsConnector::from(Arc::new(client)),
            apps,
        }
    }

    fn link(&self, name: &str, port: u16) {
        std::fs::write(self.apps.path().join(name), port.to_string()).unwrap();
    }

    async fn send(&self, host: &str, request: Request<Body>) -> Response<Incoming> {
        let tcp = TcpStream::connect(self.addr).await.unwrap();
        let name = ServerName::try_from(host.to_owned()).unwrap();
        let tls = self.tls.connect(name, tcp).await.unwrap();
        let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(tls))
            .await
            .unwrap();
        tokio::spawn(connection);
        timeout(PATIENCE, sender.send_request(request))
            .await
            .expect("no response headers in time")
            .unwrap()
    }

    async fn get(&self, host: &str) -> Response<Incoming> {
        let request = Request::get("/").header("host", host);
        self.send(host, request.body(Body::empty()).unwrap()).await
    }
}

/// An app that reads one request, sends `reply`, then either hangs up or keeps
/// the connection open as if it had more to say.
async fn app(reply: &'static str, then_hang_up: bool) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let _ = stream.read(&mut [0; 4096]).await.unwrap();
        stream.write_all(reply.as_bytes()).await.unwrap();
        if !then_hang_up {
            std::future::pending::<()>().await;
        }
    });
    port
}

#[tokio::test]
async fn first_chunk_arrives_while_the_app_is_still_sending() {
    let proxy = Proxy::start().await;
    let reply = "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\n\
                 transfer-encoding: chunked\r\n\r\n6\r\nhello\n\r\n";
    proxy.link("live", app(reply, false).await);

    let mut response = proxy.get("live.test").await;

    let first = timeout(PATIENCE, response.frame()).await;
    let first = first.expect("the first chunk was held back").unwrap();
    assert_eq!(first.unwrap().into_data().unwrap(), "hello\n");
}

#[tokio::test]
async fn a_reply_cut_short_is_not_passed_off_as_complete() {
    let proxy = Proxy::start().await;
    let reply = "HTTP/1.1 200 OK\r\ncontent-length: 100\r\n\r\nhello\n";
    proxy.link("flaky", app(reply, true).await);

    let response = proxy.get("flaky.test").await;

    let status = response.status();
    let body = timeout(PATIENCE, response.collect()).await.unwrap();
    assert!(
        body.is_err(),
        "the browser was told a broken reply was a complete {status}"
    );
}
