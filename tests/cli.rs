//! Runs the real binary against a temporary HOME and spare ports.
//!
//! A temporary HOME is not enough on its own: the ports, the resolver file and
//! the launchd label exist once per Mac, so every run overrides those as well.
//! Nothing here can touch an installed dd-ferryman.

use std::collections::BTreeSet;
use std::io::Read;
use std::net::{Ipv4Addr, SocketAddr, TcpStream, UdpSocket};
use std::path::PathBuf;
use std::process::{Child, Command, Output, Stdio};
use std::sync::atomic::{AtomicU16, Ordering};
use std::time::{Duration, Instant};

use simple_dns::{CLASS, Name, Packet, QCLASS, QTYPE, Question, TYPE};
use tempfile::TempDir;

struct Sandbox {
    home: TempDir,
    dns: SocketAddr,
    https: SocketAddr,
}

impl Sandbox {
    fn new() -> Self {
        Self {
            home: TempDir::new().unwrap(),
            dns: SocketAddr::from((Ipv4Addr::LOCALHOST, spare_port())),
            https: SocketAddr::from((Ipv4Addr::LOCALHOST, spare_port())),
        }
    }

    fn command(&self, args: &[&str]) -> Command {
        let label = format!("com.dd-ferryman.test-{}", self.dns.port());
        let mut command = Command::new(env!("CARGO_BIN_EXE_dd-ferryman"));
        command
            .args(args)
            .env("HOME", self.home.path())
            .env("DD_FERRYMAN_DNS_ADDR", self.dns.to_string())
            .env("DD_FERRYMAN_HTTPS_ADDR", self.https.to_string())
            .env(
                "DD_FERRYMAN_RESOLVER_PATH",
                self.home.path().join("resolver"),
            )
            .env("DD_FERRYMAN_SERVICE_LABEL", label)
            .stdin(Stdio::null());
        command
    }

    fn run(&self, args: &[&str]) -> Output {
        self.command(args).output().unwrap()
    }

    /// Every file under the temporary HOME, to notice side effects.
    fn files(&self) -> BTreeSet<PathBuf> {
        let mut found = BTreeSet::new();
        let mut pending = vec![self.home.path().to_owned()];
        while let Some(dir) = pending.pop() {
            for entry in std::fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    pending.push(path.clone());
                }
                found.insert(path);
            }
        }
        found
    }

    fn start_daemon(&self) -> Daemon {
        let child = self
            .command(&["start", "--foreground"])
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut daemon = Daemon(child);
        wait_until("the daemon answers DNS", || {
            daemon.assert_still_running();
            self.resolves("probe.test")
        });
        daemon
    }

    fn resolves(&self, name: &str) -> bool {
        let mut query = Packet::new_query(1);
        query.questions.push(Question::new(
            Name::new_unchecked(name),
            QTYPE::TYPE(TYPE::A),
            QCLASS::CLASS(CLASS::IN),
            false,
        ));

        let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
        socket
            .set_read_timeout(Some(Duration::from_millis(200)))
            .unwrap();
        socket.connect(self.dns).unwrap();
        let mut reply = [0; 512];
        socket.send(&query.build_bytes_vec().unwrap()).is_ok()
            && socket.recv(&mut reply).is_ok_and(|len| {
                Packet::parse(&reply[..len]).is_ok_and(|packet| packet.answers.len() == 1)
            })
    }
}

struct Daemon(Child);

impl Daemon {
    fn assert_still_running(&mut self) {
        if let Some(status) = self.0.try_wait().unwrap() {
            let mut error = String::new();
            let stderr = self.0.stderr.as_mut().unwrap();
            stderr.read_to_string(&mut error).unwrap();
            panic!("the daemon ended with {status}: {error}");
        }
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Below the range from which systems hand out ports by themselves.
///
/// Opening the port to see whether it is free would take it: a process that
/// another test starts at that moment inherits the socket and holds on to it.
fn spare_port() -> u16 {
    static NEXT: AtomicU16 = AtomicU16::new(0);
    let first = 20_000 + u16::try_from(std::process::id() % 250).unwrap() * 40;
    first + NEXT.fetch_add(1, Ordering::Relaxed)
}

fn stdout(output: &Output) -> String {
    String::from_utf8(output.stdout.clone()).unwrap()
}

fn wait_until(what: &str, mut condition: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !condition() {
        assert!(Instant::now() < deadline, "timed out waiting until {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn daemon_listens_on_the_configured_addresses() {
    let sandbox = Sandbox::new();
    let _daemon = sandbox.start_daemon();

    assert!(TcpStream::connect(sandbox.https).is_ok());
}

/// `status` used to call a daemon owned by root dead and delete its PID file,
/// so the next person to ask was told it was down as well.
#[test]
fn status_recognises_a_running_daemon_and_changes_nothing() {
    let sandbox = Sandbox::new();
    let daemon = sandbox.start_daemon();
    let files = sandbox.files();

    for _ in 0..2 {
        let output = sandbox.run(&["status"]);

        let text = stdout(&output);
        assert_eq!(output.status.code(), Some(0), "{text}");
        assert!(text.contains("dd-ferryman is running"), "{text}");
        assert!(text.contains(env!("CARGO_PKG_VERSION")), "{text}");
        assert!(text.contains(&daemon.0.id().to_string()), "{text}");
    }
    assert_eq!(sandbox.files(), files);
}

#[test]
fn status_says_how_to_start_a_stopped_daemon_without_sudo() {
    let output = Sandbox::new().run(&["status"]);

    let text = stdout(&output);
    assert_eq!(output.status.code(), Some(1), "{text}");
    assert!(text.contains("not running"), "{text}");
    assert!(text.contains("dd-ferryman start"), "{text}");
    assert!(!text.contains("sudo dd-ferryman"), "{text}");
}

/// Agents often run commands in a sandbox without network access. That says
/// nothing about the daemon, so it must not be reported as down.
#[cfg(target_os = "macos")]
#[test]
fn status_admits_when_a_sandbox_keeps_it_from_looking() {
    let sandbox = Sandbox::new();
    let _daemon = sandbox.start_daemon();
    let status = sandbox.command(&["status"]);

    let output = Command::new("sandbox-exec")
        .args(["-p", "(version 1)(allow default)(deny network*)"])
        .arg(status.get_program())
        .args(status.get_args())
        .envs(status.get_envs().filter_map(|(k, v)| Some((k, v?))))
        .output()
        .unwrap();

    let text = stdout(&output);
    assert_eq!(output.status.code(), Some(1), "{text}");
    assert!(text.contains("Cannot tell"), "{text}");
    assert!(text.contains("sandbox"), "{text}");
    assert!(!text.contains("not running"), "{text}");
}
