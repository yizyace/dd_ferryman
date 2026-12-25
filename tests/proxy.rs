//! Sends real HTTPS requests through the proxy to a small scripted app.

use std::fs::File;
use std::io::Write;
use std::sync::{Arc, mpsc};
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
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use tokio::time::timeout;
use tokio_rustls::TlsConnector;
use tokio_rustls::client::TlsStream;

/// Only a test that fails takes this long.
const PATIENCE: Duration = Duration::from_secs(10);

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

    async fn connect(&self, host: &str) -> TlsStream<TcpStream> {
        let tcp = TcpStream::connect(self.addr).await.unwrap();
        let name = ServerName::try_from(host.to_owned()).unwrap();
        self.tls.connect(name, tcp).await.unwrap()
    }

    async fn send(&self, host: &str, request: Request<Body>) -> Response<Incoming> {
        let tls = TokioIo::new(self.connect(host).await);
        let (mut sender, connection) = hyper::client::conn::http1::handshake(tls).await.unwrap();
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

async fn text(response: Response<Incoming>) -> String {
    let body = response.collect().await.unwrap().to_bytes();
    String::from_utf8(body.to_vec()).unwrap()
}

/// People and agents who see these pages tend to restart dd-ferryman, so they
/// have to say that it is fine and what to do instead.
#[tokio::test]
async fn an_app_that_is_down_is_not_blamed_on_dd_ferryman() {
    let proxy = Proxy::start().await;
    let unused = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = unused.local_addr().unwrap().port();
    drop(unused);
    proxy.link("asleep", port);

    let response = proxy.get("asleep.test").await;

    assert_eq!(response.status(), 502);
    let page = text(response).await;
    assert!(page.contains("dd-ferryman is running"), "{page}");
    assert!(page.contains(&format!("127.0.0.1:{port}")), "{page}");
    assert!(page.contains("Start the app"), "{page}");
}

#[tokio::test]
async fn an_app_that_hangs_up_is_told_apart_from_one_that_is_down() {
    let proxy = Proxy::start().await;
    proxy.link("crashy", app("", true).await);

    let response = proxy.get("crashy.test").await;

    assert_eq!(response.status(), 502);
    let page = text(response).await;
    assert!(page.contains("closed the connection"), "{page}");
}

/// Before a program may read a folder such as Documents, macOS asks the user.
/// Until someone answers, reading from there hangs.
#[tokio::test]
async fn a_port_that_takes_long_to_read_does_not_hold_up_other_apps() {
    let proxy = Proxy::start().await;
    let reply = "HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\nok";
    proxy.link("quick", app(reply, true).await);
    // Reading from a pipe takes until somebody writes to it.
    let pipe = proxy.apps.path().join("stuck");
    let mkfifo = std::process::Command::new("mkfifo").arg(&pipe).status();
    assert!(mkfifo.unwrap().success());
    let (is_stuck, stuck) = oneshot::channel();
    let (is_answered, answered) = mpsc::channel();
    let writer = std::thread::spawn(move || {
        // Takes until the proxy wants to read from it.
        let mut pipe = File::options().write(true).open(pipe).unwrap();
        is_stuck.send(()).unwrap();
        let answered = answered.recv_timeout(PATIENCE / 2);
        pipe.write_all(b"not a port").unwrap();
        answered
    });

    let (slow, quick) = tokio::join!(proxy.get("stuck.test"), async {
        let stuck = timeout(PATIENCE, stuck).await;
        stuck.expect("nobody reads from the pipe").unwrap();
        let quick = proxy.get("quick.test").await;
        let _ = is_answered.send(());
        quick
    });

    let answered = writer.join().unwrap();
    assert!(answered.is_ok(), "the other app had to wait");
    assert_eq!(quick.status(), 200);
    assert_eq!(slow.status(), 502);
}

/// Linking it again, as the page for unknown apps says, would not help.
#[tokio::test]
async fn a_linked_app_without_a_port_is_not_called_unknown() {
    let proxy = Proxy::start().await;
    let project = TempDir::new().unwrap();
    std::os::unix::fs::symlink(project.path(), proxy.apps.path().join("vague")).unwrap();

    for contents in [None, Some("three thousand")] {
        if let Some(contents) = contents {
            std::fs::write(project.path().join(".dd-ferryman"), contents).unwrap();
        }

        let response = proxy.get("vague.test").await;

        assert_eq!(response.status(), 502);
        let page = text(response).await;
        assert!(page.contains("vague.test is linked"), "{page}");
        assert!(page.contains("a file named .dd-ferryman"), "{page}");
        // Phones on the same network can open this page as well.
        assert!(!page.contains(project.path().to_str().unwrap()), "{page}");
    }
}

#[tokio::test]
async fn an_unknown_app_page_shows_how_to_link_it() {
    let proxy = Proxy::start().await;

    let response = proxy.get("ghost.test").await;

    assert_eq!(response.status(), 404);
    let page = text(response).await;
    assert!(page.contains("dd-ferryman is running"), "{page}");
    assert!(
        page.contains("dd-ferryman link --name ghost --port"),
        "{page}"
    );
}

/// Reads up to the empty line after the headers.
async fn read_head(stream: &mut (impl AsyncRead + Unpin)) -> String {
    let mut head = Vec::new();
    while !head.ends_with(b"\r\n\r\n") {
        let byte = timeout(PATIENCE, stream.read_u8()).await;
        head.push(byte.expect("no headers in time").unwrap());
    }
    String::from_utf8(head).unwrap()
}

async fn assert_arrives(expected: &str, stream: &mut (impl AsyncRead + Unpin)) {
    let mut received = vec![0; expected.len()];
    let reading = timeout(PATIENCE, stream.read_exact(&mut received)).await;
    reading
        .expect("did not arrive in time")
        .expect("the connection was closed");
    assert_eq!(String::from_utf8_lossy(&received), expected);
}

/// An app that accepts one WebSocket and returns its end of the connection.
async fn websocket_app() -> (u16, JoinHandle<TcpStream>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let accepted = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let request = read_head(&mut stream).await;
        assert!(request.contains("upgrade: websocket"), "{request}");
        // Rails greets the browser right away, so both can arrive as one.
        let reply = "HTTP/1.1 101 Switching Protocols\r\n\
                     connection: Upgrade\r\nupgrade: websocket\r\n\r\nwelcome";
        stream.write_all(reply.as_bytes()).await.unwrap();
        stream
    });
    (port, accepted)
}

/// Opens a WebSocket through the proxy. Returns the end of the browser and that
/// of the app.
async fn open_websocket(proxy: &Proxy) -> (TlsStream<TcpStream>, TcpStream) {
    let (port, accepted) = websocket_app().await;
    proxy.link("chat", port);
    let mut browser = proxy.connect("chat.test").await;
    // As Firefox puts it. Others leave out "keep-alive".
    let request = "GET /cable HTTP/1.1\r\nhost: chat.test\r\n\
                   connection: keep-alive, Upgrade\r\nupgrade: websocket\r\n\r\n";
    browser.write_all(request.as_bytes()).await.unwrap();

    let reply = read_head(&mut browser).await;
    assert!(reply.starts_with("HTTP/1.1 101 "), "{reply}");
    assert!(reply.contains("upgrade: websocket"), "{reply}");
    assert_arrives("welcome", &mut browser).await;
    (browser, accepted.await.unwrap())
}

#[tokio::test]
async fn a_websocket_carries_messages_both_ways() {
    let proxy = Proxy::start().await;
    let (mut browser, mut app) = open_websocket(&proxy).await;

    browser.write_all(b"from the browser").await.unwrap();
    assert_arrives("from the browser", &mut app).await;

    app.write_all(b"from the app").await.unwrap();
    assert_arrives("from the app", &mut browser).await;
}

/// Or the app would go on sending to tabs that were closed long ago, and a page
/// would not notice that it has to reconnect.
#[tokio::test]
async fn closing_a_websocket_on_one_side_closes_the_other() {
    let proxy = Proxy::start().await;

    let (browser, mut app) = open_websocket(&proxy).await;
    drop(browser);
    let left = timeout(PATIENCE, app.read(&mut [0; 1])).await;
    assert!(matches!(left, Ok(Ok(0) | Err(_))), "{left:?}");

    let (mut browser, app) = open_websocket(&proxy).await;
    drop(app);
    let left = timeout(PATIENCE, browser.read(&mut [0; 1])).await;
    assert!(matches!(left, Ok(Ok(0) | Err(_))), "{left:?}");
}

#[tokio::test]
async fn an_app_can_turn_a_websocket_down() {
    let proxy = Proxy::start().await;
    let reply = "HTTP/1.1 404 Not Found\r\ncontent-length: 7\r\n\r\nno chat";
    proxy.link("quiet", app(reply, true).await);
    let request = Request::get("/cable")
        .header("host", "quiet.test")
        .header("connection", "Upgrade")
        .header("upgrade", "websocket");

    let response = proxy
        .send("quiet.test", request.body(Body::empty()).unwrap())
        .await;

    assert_eq!(response.status(), 404);
    assert_eq!(text(response).await, "no chat");
}
