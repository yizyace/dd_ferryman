//! Runs the real binary against a temporary HOME and spare ports.
//!
//! A temporary HOME is not enough on its own: the ports, the resolver file and
//! the launchd label exist once per Mac, so every run overrides those as well.
//! Nothing here can touch an installed dd-ferryman.

use std::net::{SocketAddr, TcpListener, TcpStream, UdpSocket};
use std::process::{Child, Command, Stdio};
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
        let udp = UdpSocket::bind("127.0.0.1:0").unwrap();
        let tcp = TcpListener::bind("127.0.0.1:0").unwrap();
        Self {
            home: TempDir::new().unwrap(),
            dns: udp.local_addr().unwrap(),
            https: tcp.local_addr().unwrap(),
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

    fn start_daemon(&self) -> Daemon {
        let child = self
            .command(&["start", "--foreground"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let daemon = Daemon(child);
        wait_until("the daemon answers DNS", || self.resolves("probe.test"));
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

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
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
