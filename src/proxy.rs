use std::error::Error;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderValue, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use hyper::Request;
use hyper::upgrade::OnUpgrade;
use hyper_util::client::legacy::{self, Client};
use hyper_util::rt::{TokioExecutor, TokioIo};
use tokio::io::copy_bidirectional;
use tracing::{debug, warn};

pub const PORT_FILENAME: &str = ".dd-ferryman";

/// What to do when macOS itself refuses something. A daemon has to live with
/// that if the command that started it was confined.
const LEAVE_THE_SANDBOX: &str = "It was probably started in a sandbox. \
     Run this in a normal terminal: dd-ferryman install";

#[derive(Clone)]
pub struct ProxyState {
    apps_dir: PathBuf,
    client: Client<legacy::connect::HttpConnector, Body>,
}

impl ProxyState {
    pub fn new(apps_dir: PathBuf) -> Self {
        let client = Client::builder(TokioExecutor::new()).build_http();
        Self { apps_dir, client }
    }
}

fn extract_app_name(host: &str) -> Option<&str> {
    let host = host.split(':').next().unwrap_or(host);
    // It becomes a file name, which must not lead anywhere else.
    host.strip_suffix(".test")
        .filter(|name| !name.contains('/'))
}

/// Why there is no port to send a request to.
#[derive(Debug, PartialEq, Eq)]
enum NoPort {
    NotLinked,
    /// Linked or not, dd-ferryman may not look.
    Hidden,
    /// Linked, but this file is missing or does not hold a port number.
    In(PathBuf),
}

fn read_port(path: &Path) -> Option<u16> {
    let contents = std::fs::read_to_string(path).ok()?;
    contents.trim().parse().ok()
}

fn resolve_port(apps_dir: &Path, app_name: &str) -> Result<u16, NoPort> {
    let entry = apps_dir.join(app_name);
    if let Err(e) = std::fs::symlink_metadata(&entry) {
        return Err(match e.kind() {
            ErrorKind::PermissionDenied => NoPort::Hidden,
            _ => NoPort::NotLinked,
        });
    }
    // Either holds the port itself, or links to a project or file that does.
    let mut file = match std::fs::read_link(&entry) {
        Ok(target) => apps_dir.join(target),
        Err(_) => entry,
    };
    if file.is_dir() {
        file.push(PORT_FILENAME);
    }
    read_port(&file).ok_or(NoPort::In(file))
}

#[allow(clippy::missing_panics_doc)]
pub async fn handler(State(state): State<ProxyState>, mut req: axum::extract::Request) -> Response {
    let host = req
        .headers()
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_owned();

    let Some(app_name) = extract_app_name(&host).map(ToOwned::to_owned) else {
        warn!(%host, "no .test domain in Host header");
        return (StatusCode::NOT_FOUND, "no .test domain in Host header").into_response();
    };

    // Reading a file can take until someone allows it: macOS asks first when a
    // project is in a folder such as Documents. That must not hold up others.
    let (apps_dir, name) = (state.apps_dir, app_name.clone());
    let port = tokio::task::spawn_blocking(move || resolve_port(&apps_dir, &name)).await;
    let port = match port {
        Ok(Ok(port)) => port,
        Ok(Err(reason)) => {
            warn!(%app_name, ?reason, "nowhere to send the request");
            return no_port_page(&app_name, &reason);
        }
        // The lookup was called off, because dd-ferryman is about to exit.
        Err(_) => {
            return (StatusCode::SERVICE_UNAVAILABLE, "dd-ferryman is stopping\n").into_response();
        }
    };

    debug!(%app_name, port, "proxying request");

    let browser = hyper::upgrade::on(&mut req);
    let (mut parts, body) = req.into_parts();

    let path_and_query = parts.uri.path_and_query().map_or("/", |pq| pq.as_str());

    let upstream_uri: Uri = format!("http://127.0.0.1:{port}{path_and_query}")
        .parse()
        .expect("valid URI from controlled format string");

    parts.uri = upstream_uri;
    parts
        .headers
        .insert("x-forwarded-proto", HeaderValue::from_static("https"));

    let upstream_req = Request::from_parts(parts, body);

    match state.client.request(upstream_req).await {
        Ok(mut response) => {
            if response.status() == StatusCode::SWITCHING_PROTOCOLS {
                let app = hyper::upgrade::on(&mut response);
                tokio::spawn(async move {
                    if let Err(e) = relay(browser, app).await {
                        debug!(%app_name, error = %e, "WebSocket ended");
                    }
                });
            }
            response.map(Body::new)
        }
        Err(e) => {
            warn!(%app_name, port, error = %e, "upstream connection failed");
            let page = app_failed_page(&app_name, port, &e);
            (StatusCode::BAD_GATEWAY, page).into_response()
        }
    }
}

/// Once the app has agreed to a WebSocket, the connection is no longer about
/// HTTP. Passes on whatever either side sends until one of them hangs up.
async fn relay(browser: OnUpgrade, app: OnUpgrade) -> Result<(), Box<dyn Error + Send + Sync>> {
    let (browser, app) = tokio::try_join!(browser, app)?;
    copy_bidirectional(&mut TokioIo::new(browser), &mut TokioIo::new(app)).await?;
    Ok(())
}

fn no_port_page(app_name: &str, reason: &NoPort) -> Response {
    match reason {
        NoPort::NotLinked => (
            StatusCode::NOT_FOUND,
            format!(
                "dd-ferryman is running, but no app is linked as {app_name}.test.\n\
                 Link it with: dd-ferryman link --name {app_name} --port <port>\n"
            ),
        ),
        NoPort::Hidden => (
            StatusCode::BAD_GATEWAY,
            format!(
                "dd-ferryman is running, but it is not allowed to look up {app_name}.test.\n\
                 {LEAVE_THE_SANDBOX}\n"
            ),
        ),
        // Without the path, which is nobody's business on the local network.
        NoPort::In(_) => (
            StatusCode::BAD_GATEWAY,
            format!(
                "dd-ferryman is running and {app_name}.test is linked, but its port is not set.\n\
                 The linked folder needs a file named {PORT_FILENAME} with nothing but the port \
                 number in it, and macOS has to let dd-ferryman read it.\n\
                 See which folder that is with: ls -l ~/.dd-ferryman/apps/{app_name}\n"
            ),
        ),
    }
    .into_response()
}

/// Says that dd-ferryman is fine, because the usual reaction to a bare "502" is
/// to restart the proxy instead of the app.
fn app_failed_page(app_name: &str, port: u16, error: &legacy::Error) -> String {
    let (problem, fix) = if is_forbidden(error) {
        ("it is not allowed to connect to", LEAVE_THE_SANDBOX)
    } else if error.is_connect() {
        (
            "nothing is listening on",
            "Start the app on that port. dd-ferryman itself does not need a restart.",
        )
    } else {
        (
            "the app closed the connection on",
            "Check the app's own log. dd-ferryman itself does not need a restart.",
        )
    };
    format!(
        "dd-ferryman is running, but {problem} http://127.0.0.1:{port} for {app_name}.test.\n\
         {fix}\n"
    )
}

/// Whether macOS itself refused.
fn is_forbidden(error: &legacy::Error) -> bool {
    std::iter::successors(error.source(), |&cause| cause.source())
        .filter_map(|cause| cause.downcast_ref::<std::io::Error>())
        .any(|cause| cause.kind() == ErrorKind::PermissionDenied)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extract_app_name_strips_test_suffix() {
        assert_eq!(extract_app_name("formyx.test"), Some("formyx"));
    }

    #[test]
    fn extract_app_name_strips_port_and_suffix() {
        assert_eq!(extract_app_name("formyx.test:443"), Some("formyx"));
    }

    #[test]
    fn extract_app_name_returns_none_for_non_test() {
        assert_eq!(extract_app_name("example.com"), None);
    }

    #[test]
    fn extract_app_name_handles_nested_subdomain() {
        assert_eq!(extract_app_name("api.formyx.test"), Some("api.formyx"));
    }

    #[test]
    fn extract_app_name_rejects_paths() {
        assert_eq!(extract_app_name("../ca/ca.crt.test"), None);
    }

    /// Whoever stops dd-ferryman would find a crash in the log otherwise.
    #[test]
    fn a_request_that_comes_while_stopping_is_turned_away() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let handle = runtime.handle().clone();
        runtime.shutdown_background();
        let request = Request::get("/").header("host", "myapp.test");
        let state = State(ProxyState::new(PathBuf::new()));

        let response = handle.block_on(handler(state, request.body(Body::empty()).unwrap()));

        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    }

    #[test]
    fn resolve_port_reads_file() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("myapp"), "3000\n").unwrap();
        assert_eq!(resolve_port(dir.path(), "myapp"), Ok(3000));
    }

    #[test]
    fn resolve_port_tells_a_missing_app_apart() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(resolve_port(dir.path(), "missing"), Err(NoPort::NotLinked));
    }

    #[test]
    fn resolve_port_names_a_file_without_a_port() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("badapp"), "not-a-port").unwrap();
        let file = dir.path().join("badapp");
        assert_eq!(resolve_port(dir.path(), "badapp"), Err(NoPort::In(file)));
    }

    #[test]
    fn resolve_port_follows_symlink_to_directory() {
        let dir = tempfile::tempdir().unwrap();
        let app_dir = dir.path().join("my_project");
        std::fs::create_dir(&app_dir).unwrap();
        std::fs::write(app_dir.join(PORT_FILENAME), "4000\n").unwrap();

        let apps = dir.path().join("apps");
        std::fs::create_dir(&apps).unwrap();
        std::os::unix::fs::symlink(&app_dir, apps.join("myapp")).unwrap();

        assert_eq!(resolve_port(&apps, "myapp"), Ok(4000));
    }

    #[test]
    fn resolve_port_names_the_file_missing_from_a_linked_project() {
        let dir = tempfile::tempdir().unwrap();
        let app_dir = dir.path().join("my_project");
        std::fs::create_dir(&app_dir).unwrap();

        let apps = dir.path().join("apps");
        std::fs::create_dir(&apps).unwrap();
        std::os::unix::fs::symlink(&app_dir, apps.join("myapp")).unwrap();

        let file = app_dir.join(PORT_FILENAME);
        assert_eq!(resolve_port(&apps, "myapp"), Err(NoPort::In(file)));
    }

    #[test]
    fn resolve_port_names_the_target_of_a_broken_link() {
        let dir = tempfile::tempdir().unwrap();
        let apps = dir.path().join("apps");
        std::fs::create_dir(&apps).unwrap();
        std::os::unix::fs::symlink("/nonexistent/path", apps.join("ghost")).unwrap();

        let file = PathBuf::from("/nonexistent/path");
        assert_eq!(resolve_port(&apps, "ghost"), Err(NoPort::In(file)));
    }

    #[test]
    fn resolve_port_follows_symlink_to_file() {
        let dir = tempfile::tempdir().unwrap();
        let port_file = dir.path().join("port");
        std::fs::write(&port_file, "5000\n").unwrap();

        let apps = dir.path().join("apps");
        std::fs::create_dir(&apps).unwrap();
        std::os::unix::fs::symlink(&port_file, apps.join("myapp")).unwrap();

        assert_eq!(resolve_port(&apps, "myapp"), Ok(5000));
    }
}
