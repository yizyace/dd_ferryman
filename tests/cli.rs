//! Runs the real binary against a temporary HOME and spare ports.
//!
//! A temporary HOME is not enough on its own: the ports, the resolver file and
//! the launchd label exist once per Mac, so every run overrides those as well.
//! Nothing here can touch an installed dd-ferryman.

use std::collections::BTreeSet;
use std::fs::File;
use std::io::{BufRead, BufReader, Read};
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream, UdpSocket};
use std::path::PathBuf;
use std::process::{Child, Command, Output, Stdio};
use std::sync::atomic::{AtomicU16, Ordering};
use std::time::{Duration, Instant};

use simple_dns::{CLASS, Name, Packet, QCLASS, QTYPE, Question, TYPE};
use tempfile::TempDir;

struct Sandbox {
    home: TempDir,
    path: String,
    dns: SocketAddr,
    https: SocketAddr,
}

impl Sandbox {
    fn new() -> Self {
        Self {
            home: TempDir::new().unwrap(),
            path: std::env::var("PATH").unwrap(),
            dns: SocketAddr::from((Ipv4Addr::LOCALHOST, spare_port())),
            https: SocketAddr::from((Ipv4Addr::LOCALHOST, spare_port())),
        }
    }

    /// What `sudo dd-ferryman install` leaves behind, without involving the
    /// real keychain or launchd.
    fn installed() -> Self {
        Self::installed_with_stubs(&["keychain", "no-launchd"])
    }

    /// Uses the programs in `tests/stubs/<name>` instead of the real ones.
    fn installed_with_stubs(names: &[&str]) -> Self {
        let mut sandbox = Self::new();
        let ca = dd_ferryman::tls::ca::generate_ca().unwrap();
        let dir = sandbox.data().join("ca");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("ca.crt"), ca.cert.pem()).unwrap();
        std::fs::write(dir.join("ca.key"), ca.key_pair.serialize_pem()).unwrap();
        let resolver = format!("nameserver 127.0.0.1\nport {}\n", sandbox.dns.port());
        std::fs::write(sandbox.resolver(), resolver).unwrap();
        for name in names {
            let stubs = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/stubs");
            sandbox.path = format!("{stubs}/{name}:{}", sandbox.path);
        }
        sandbox
    }

    /// Without symlinks, which is what a confined process gets to see.
    fn data(&self) -> PathBuf {
        let home = self.home.path().canonicalize().unwrap();
        home.join(".dd-ferryman")
    }

    fn resolver(&self) -> PathBuf {
        self.home.path().join("resolver")
    }

    fn old_service(&self) -> PathBuf {
        self.home.path().join("old.plist")
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_dd-ferryman"));
        command
            .args(args)
            .env("HOME", self.home.path())
            .env("PATH", &self.path)
            .env("DD_FERRYMAN_DNS_ADDR", self.dns.to_string())
            .env("DD_FERRYMAN_HTTPS_ADDR", self.https.to_string())
            .env("DD_FERRYMAN_RESOLVER_PATH", self.resolver())
            .env("DD_FERRYMAN_SERVICE_LABEL", self.service_label())
            .env("DD_FERRYMAN_OLD_SERVICE", self.old_service())
            .stdin(Stdio::null());
        command
    }

    fn service_label(&self) -> String {
        format!("com.dd-ferryman.test-{}", self.dns.port())
    }

    fn run(&self, args: &[&str]) -> Output {
        self.command(args).output().unwrap()
    }

    /// Starts a command and returns as soon as it says `text`.
    fn run_until(&self, text: &str, args: &[&str]) -> Child {
        let mut command = self.command(args);
        command.stdout(Stdio::piped()).stderr(Stdio::piped());
        let mut child = command.spawn().unwrap();
        let mut output = BufReader::new(child.stdout.take().unwrap());
        let said = output
            .by_ref()
            .lines()
            .any(|line| line.unwrap().contains(text));
        // It could not say anything more if this went away.
        child.stdout = Some(output.into_inner());
        if !said {
            let output = child.wait_with_output().unwrap();
            panic!("it never said {text:?}: {}", stderr(&output));
        }
        child
    }

    /// Runs a command the way agents often do, with some of macOS off limits.
    #[cfg(target_os = "macos")]
    fn run_confined(&self, rule: &str, args: &[&str]) -> Output {
        let command = self.command(args);
        Command::new("sandbox-exec")
            .args(["-p", &format!("(version 1)(allow default){rule}")])
            .arg(command.get_program())
            .args(command.get_args())
            .envs(command.get_envs().filter_map(|(k, v)| Some((k, v?))))
            .output()
            .unwrap()
    }

    #[cfg(target_os = "macos")]
    fn request(&self, name: &str) -> Output {
        let port = self.https.port();
        Command::new("curl")
            .args(["--silent", "--show-error", "--insecure", "--max-time", "10"])
            .args(["--resolve", &format!("{name}:{port}:127.0.0.1")])
            .arg(format!("https://{name}:{port}/"))
            .output()
            .unwrap()
    }

    /// The page a browser would show.
    #[cfg(target_os = "macos")]
    fn visit(&self, name: &str) -> String {
        let output = self.request(name);
        assert!(output.status.success(), "{}", stderr(&output));
        stdout(&output)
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

impl Drop for Sandbox {
    /// `start` leaves a daemon running in the background.
    fn drop(&mut self) {
        let _ = self.command(&["stop"]).output();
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
    let deadline = Instant::now() + Duration::from_secs(30);
    while !condition() {
        assert!(Instant::now() < deadline, "timed out waiting until {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn daemon_listens_on_the_configured_addresses() {
    let sandbox = Sandbox::installed();
    let _daemon = sandbox.start_daemon();

    assert!(TcpStream::connect(sandbox.https).is_ok());
}

/// `status` used to call a daemon owned by root dead and delete its PID file,
/// so the next person to ask was told it was down as well.
#[test]
fn status_recognises_a_running_daemon_and_changes_nothing() {
    let sandbox = Sandbox::installed();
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
    let output = Sandbox::installed().run(&["status"]);

    let text = stdout(&output);
    assert_eq!(output.status.code(), Some(1), "{text}");
    assert!(text.contains("not running"), "{text}");
    assert!(text.contains("dd-ferryman start"), "{text}");
    assert!(!text.contains("sudo dd-ferryman"), "{text}");
}

/// Promising that this needs no sudo would only lead to a second failure.
#[test]
fn status_does_not_send_anyone_to_a_start_that_must_fail() {
    let sandbox = Sandbox::installed();
    std::fs::write(sandbox.old_service(), "").unwrap();

    for sandbox in [Sandbox::new(), sandbox] {
        let output = sandbox.run(&["status"]);

        let text = stdout(&output);
        assert_eq!(output.status.code(), Some(1), "{text}");
        assert!(text.contains("not running"), "{text}");
        assert!(text.contains("sudo dd-ferryman install"), "{text}");
        assert!(!text.contains("dd-ferryman start"), "{text}");
    }
}

/// Agents often run commands in a sandbox without network access. That says
/// nothing about the daemon, so it must not be reported as down.
#[cfg(target_os = "macos")]
#[test]
fn status_and_start_admit_when_a_sandbox_keeps_them_from_looking() {
    let sandbox = Sandbox::installed();
    let _daemon = sandbox.start_daemon();

    for command in ["status", "start"] {
        let output = sandbox.run_confined("(deny network*)", &[command]);

        let text = stdout(&output) + &stderr(&output);
        assert_eq!(output.status.code(), Some(1), "{command}: {text}");
        assert!(text.contains("Cannot tell"), "{command}: {text}");
        assert!(text.contains("sandbox"), "{command}: {text}");
        assert!(!text.contains("not running"), "{command}: {text}");
        assert!(!text.contains("sudo"), "{command}: {text}");
    }
}

fn stderr(output: &Output) -> String {
    String::from_utf8(output.stderr.clone()).unwrap()
}

/// Agents run `start` to be sure the daemon is up, so that has to succeed.
#[test]
fn start_succeeds_when_already_running() {
    let sandbox = Sandbox::installed();
    let daemon = sandbox.start_daemon();

    let output = sandbox.run(&["start"]);

    assert!(output.status.success(), "{}", stderr(&output));
    assert!(stdout(&output).contains(&daemon.0.id().to_string()));
}

/// Waiting for a password nobody is there to type is how agents got stuck.
#[test]
fn start_without_setup_fails_at_once_and_names_the_one_command() {
    let sandbox = Sandbox::new();
    let began = Instant::now();

    let output = sandbox.run(&["start"]);

    let text = stderr(&output);
    assert_eq!(output.status.code(), Some(1), "{text}");
    assert!(text.contains("sudo dd-ferryman install"), "{text}");
    assert!(began.elapsed() < Duration::from_secs(3));
    assert_eq!(sandbox.files(), BTreeSet::new(), "left something behind");
}

#[test]
fn stop_ends_a_daemon_that_was_started_by_hand() {
    let sandbox = Sandbox::installed();
    let _daemon = sandbox.start_daemon();

    let output = sandbox.run(&["stop"]);

    assert!(output.status.success(), "{}", stderr(&output));
    assert!(!sandbox.resolves("probe.test"));
    assert_eq!(sandbox.run(&["status"]).status.code(), Some(1));
}

/// macOS may be asking whether dd-ferryman may read a folder, with nobody there
/// to answer. Like that, reading from a pipe takes until somebody writes to it.
#[cfg(target_os = "macos")]
#[test]
fn the_daemon_stops_even_while_it_waits_for_a_file() {
    let sandbox = Sandbox::installed();
    let apps = sandbox.data().join("apps");
    std::fs::create_dir(&apps).unwrap();
    let pipe = apps.join("stuck");
    let mkfifo = Command::new("mkfifo").arg(&pipe).status();
    assert!(mkfifo.unwrap().success());
    let mut daemon = sandbox.start_daemon();

    std::thread::scope(|scope| {
        scope.spawn(|| sandbox.request("stuck.test"));
        // Opening it takes until the daemon wants to read from it.
        let (opened, open) = std::sync::mpsc::channel();
        std::thread::spawn(move || opened.send(File::options().write(true).open(pipe)));
        let writer = open.recv_timeout(Duration::from_secs(30));
        let _never_writes = writer.expect("nobody reads from the pipe").unwrap();

        let output = sandbox.run(&["stop"]);
        assert!(output.status.success(), "{}", stderr(&output));
        wait_until("the daemon ends", || daemon.0.try_wait().unwrap().is_some());
    });
}

#[test]
fn a_second_daemon_fails_clearly_and_leaves_the_first_alone() {
    let sandbox = Sandbox::installed();
    let daemon = sandbox.start_daemon();

    let output = sandbox.run(&["start", "--foreground"]);

    assert_eq!(output.status.code(), Some(1));
    assert!(stderr(&output).contains("Address already in use"));
    let status = stdout(&sandbox.run(&["status"]));
    assert!(status.contains(&daemon.0.id().to_string()), "{status}");
}

/// It used to delete whatever it could and report success for the rest, which
/// for an ordinary user meant losing the CA and every linked app.
#[test]
fn uninstall_without_root_touches_nothing() {
    let sandbox = Sandbox::new();
    let apps = sandbox.data().join("apps");
    std::fs::create_dir_all(&apps).unwrap();
    std::fs::write(apps.join("myapp"), "3000").unwrap();
    std::fs::write(sandbox.resolver(), "").unwrap();
    let files = sandbox.files();

    let output = sandbox.run(&["uninstall"]);

    assert_eq!(sandbox.files(), files);
    assert_eq!(output.status.code(), Some(1));
    assert!(stderr(&output).contains("sudo dd-ferryman uninstall"));
}

#[test]
fn start_works_without_launchd() {
    let sandbox = Sandbox::installed();

    let started = sandbox.run(&["start"]);

    assert!(started.status.success(), "{}", stderr(&started));
    let text = stdout(&started);
    assert!(text.contains("plain background process"), "{text}");
    // From a sandbox, that process would be confined as well.
    assert!(text.contains("dd-ferryman install"), "{text}");
    assert!(text.contains("dd-ferryman is running"), "{text}");
    // launchctl itself recommends that, and agents would follow it.
    assert!(!text.contains("as root"), "{text}");
    // Ready by the time `start` returns, not some time later.
    assert!(sandbox.resolves("probe.test"));
    assert!(TcpStream::connect(sandbox.https).is_ok());

    assert!(sandbox.run(&["stop"]).status.success());
    assert!(!sandbox.resolves("probe.test"));
}

#[test]
fn start_shows_why_the_daemon_could_not_start() {
    let sandbox = Sandbox::installed();
    let _other_program = TcpListener::bind(sandbox.https).unwrap();

    let output = sandbox.run(&["start"]);

    let text = stderr(&output);
    assert_eq!(output.status.code(), Some(1), "{text}");
    assert!(text.contains("Address already in use"), "{text}");
    assert!(text.contains("Using sudo would not help"), "{text}");
    // Scripts take that command as a sign that the setup is missing.
    assert!(!text.contains("sudo dd-ferryman"), "{text}");
}

/// `launchctl disable` and `unload -w` last until somebody undoes them. `start`
/// makes do without launchd then, and sends people to `install`.
#[test]
fn install_but_not_start_has_launchd_run_a_disabled_service_again() {
    let sandbox = Sandbox::installed_with_stubs(&["keychain", "disabled"]);
    let was_enabled = || {
        let log = std::fs::read_to_string(sandbox.home.path().join("launchctl.log"));
        log.unwrap().lines().any(|command| command == "enable")
    };

    let started = sandbox.run(&["start"]);
    let text = stdout(&started);
    assert!(started.status.success(), "{}", stderr(&started));
    assert!(text.contains("does not start at login"), "{text}");
    assert!(text.contains("dd-ferryman install"), "{text}");
    assert!(!was_enabled());

    let installed = sandbox.run(&["install"]);
    assert!(installed.status.success(), "{}", stderr(&installed));
    assert!(was_enabled());
}

/// When the old root daemon stops, macOS remembers its connections for up to a
/// minute, and nobody else gets the port until then. A port that is taken but
/// not listening behaves the same.
#[test]
fn start_waits_while_only_leftovers_hold_the_port() {
    let sandbox = Sandbox::installed();
    let leftovers = tokio::net::TcpSocket::new_v4().unwrap();
    leftovers.bind(sandbox.https).unwrap();

    let start = sandbox.run_until("Waiting for macOS to release", &["start"]);
    drop(leftovers);

    let output = start.wait_with_output().unwrap();
    assert!(output.status.success(), "{}", stderr(&output));
    assert!(TcpStream::connect(sandbox.https).is_ok());
}

/// In here nobody can ask macOS whether it trusts the certificate. Taking that
/// for a no would send people to sudo for nothing.
#[cfg(target_os = "macos")]
#[test]
fn start_works_where_the_keychain_and_launchd_are_out_of_reach() {
    let sandbox = Sandbox::installed_with_stubs(&[]);

    let output = sandbox.run_confined("(deny mach-lookup)", &["start"]);

    assert!(output.status.success(), "{}", stderr(&output));
    assert!(sandbox.resolves("probe.test"));
}

/// The app may well be running. Blaming it would send people the wrong way.
#[cfg(target_os = "macos")]
#[test]
fn a_daemon_confined_by_a_sandbox_does_not_blame_the_app() {
    let sandbox = Sandbox::installed();
    let app = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = app.local_addr().unwrap().port().to_string();
    assert!(
        sandbox
            .run(&["link", "--name", "myapp", "--port", &port])
            .status
            .success()
    );
    let rule = format!("(deny network-outbound (remote ip \"localhost:{port}\"))");
    let started = sandbox.run_confined(&rule, &["start"]);
    assert!(started.status.success(), "{}", stderr(&started));

    let page = sandbox.visit("myapp.test");

    assert!(page.contains("not allowed to connect"), "{page}");
    assert!(page.contains("dd-ferryman install"), "{page}");
    assert!(!page.contains("Start the app"), "{page}");
}

/// Linking the app again, as the page for unknown apps says, would not help.
#[cfg(target_os = "macos")]
#[test]
fn a_daemon_that_may_not_look_at_the_apps_does_not_call_them_unknown() {
    let sandbox = Sandbox::installed();
    let linked = sandbox.run(&["link", "--name", "myapp", "--port", "3000"]);
    assert!(linked.status.success(), "{}", stderr(&linked));
    let apps = sandbox.data().join("apps");
    let rule = format!("(deny file-read* (subpath {apps:?}))");
    let started = sandbox.run_confined(&rule, &["start"]);
    assert!(started.status.success(), "{}", stderr(&started));

    let page = sandbox.visit("myapp.test");

    assert!(page.contains("not allowed to look"), "{page}");
    assert!(page.contains("dd-ferryman install"), "{page}");
    assert!(!page.contains("dd-ferryman link"), "{page}");
}

/// Nor must it take files it is not allowed to see for missing ones. Agents are
/// often kept away from private keys.
#[cfg(target_os = "macos")]
#[test]
fn start_does_not_blame_hidden_files_on_the_setup() {
    let sandbox = Sandbox::installed();
    let data = sandbox.data();
    let key = data.join("ca/ca.key");

    for rule in [
        format!("(deny file-read* (subpath {data:?}))"),
        format!("(deny file-read* (literal {key:?}))"),
        format!("(deny file-read-data (literal {key:?}))"),
    ] {
        let output = sandbox.run_confined(&rule, &["start"]);

        let text = stderr(&output);
        assert_eq!(output.status.code(), Some(1), "{rule}: {text}");
        assert!(text.contains("Using sudo would not help"), "{rule}: {text}");
        assert!(!text.contains("sudo dd-ferryman"), "{rule}: {text}");
    }
}

/// 0.1.x kept the key for root, which only root can change.
#[test]
fn start_wants_a_key_that_the_user_can_read() {
    let sandbox = Sandbox::installed();
    let key = sandbox.data().join("ca/ca.key");
    std::fs::remove_file(&key).unwrap();
    std::os::unix::fs::symlink("/etc/hosts", &key).unwrap(); // Belongs to root.

    let output = sandbox.run(&["start"]);

    let text = stderr(&output);
    assert_eq!(output.status.code(), Some(1), "{text}");
    assert!(text.contains("belongs to root"), "{text}");
    assert!(text.contains("sudo dd-ferryman install"), "{text}");
}

/// macOS would not trust it, while everything here would look fine.
#[test]
fn the_daemon_never_makes_up_a_certificate_authority() {
    let sandbox = Sandbox::new();
    let command = sandbox
        .command(&["start", "--foreground"])
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn();
    let mut daemon = Daemon(command.unwrap());

    wait_until("the daemon gives up", || {
        daemon.0.try_wait().unwrap().is_some()
    });

    let mut text = String::new();
    let stderr = daemon.0.stderr.as_mut().unwrap();
    stderr.read_to_string(&mut text).unwrap();
    assert!(text.contains("sudo dd-ferryman install"), "{text}");
    assert_eq!(sandbox.files(), BTreeSet::new(), "left something behind");
}

/// Laravel Valet, for one, puts a file of the same name there.
#[test]
fn start_notices_that_lookups_go_to_another_dns_server() {
    let sandbox = Sandbox::installed();
    std::fs::write(sandbox.resolver(), "nameserver 127.0.0.1\n").unwrap();

    let output = sandbox.run(&["start"]);

    let text = stderr(&output);
    assert_eq!(output.status.code(), Some(1), "{text}");
    assert!(text.contains("does not point to dd-ferryman"), "{text}");
    assert!(text.contains("sudo dd-ferryman install"), "{text}");
}

/// Otherwise it looks stuck, and nobody knows on what.
#[test]
fn a_command_that_waits_for_another_one_says_so() {
    let sandbox = Sandbox::installed();
    let turn = File::open(sandbox.data()).unwrap();
    turn.lock().unwrap();

    let start = sandbox.run_until("Waiting for another dd-ferryman", &["start"]);
    drop(turn);

    let output = start.wait_with_output().unwrap();
    assert!(output.status.success(), "{}", stderr(&output));
}

/// While it waited, `uninstall` may have removed everything.
#[test]
fn start_looks_at_the_setup_after_waiting_its_turn() {
    let sandbox = Sandbox::installed();
    let turn = File::open(sandbox.data()).unwrap();
    turn.lock().unwrap();
    let start = sandbox.run_until("Waiting for another dd-ferryman", &["start"]);
    std::fs::remove_file(sandbox.resolver()).unwrap();
    drop(turn);

    let output = start.wait_with_output().unwrap();

    let text = stderr(&output);
    assert_eq!(output.status.code(), Some(1), "{text}");
    assert!(text.contains("sudo dd-ferryman install"), "{text}");
}

/// After `brew upgrade` and a reboot, the old service runs the new version.
#[test]
fn the_old_root_service_gets_the_same_advice_everywhere() {
    let sandbox = Sandbox::installed();
    let _daemon = sandbox.start_daemon();
    std::fs::write(sandbox.old_service(), "").unwrap();

    let status = stdout(&sandbox.run(&["status"]));
    assert!(status.contains("dd-ferryman is running"), "{status}");
    assert!(status.contains("no hurry"), "{status}");
    assert_eq!(status.matches("dd-ferryman install").count(), 1, "{status}");
    assert!(status.contains("sudo dd-ferryman install"), "{status}");

    let began = Instant::now();
    let stop = sandbox.run(&["stop"]);
    let text = stderr(&stop);
    assert_eq!(stop.status.code(), Some(1), "{text}");
    assert!(text.contains("sudo dd-ferryman install"), "{text}");
    assert!(began.elapsed() < Duration::from_secs(3), "{text}");
    assert!(sandbox.resolves("probe.test"));
}

/// It would keep starting a daemon of its own, and the two would fight over the
/// ports. Only root can remove it.
#[test]
fn start_wants_the_old_root_service_removed_first() {
    let sandbox = Sandbox::installed();
    std::fs::write(sandbox.old_service(), "").unwrap();

    let output = sandbox.run(&["start"]);

    let text = stderr(&output);
    assert_eq!(output.status.code(), Some(1), "{text}");
    assert!(text.contains("sudo dd-ferryman install"), "{text}");
}

/// Not part of a plain `cargo test`, because these register real services with
/// launchd, under names of their own. Run them with `-- --include-ignored`.
#[cfg(target_os = "macos")]
mod launchd {
    use super::*;

    fn pid(sandbox: &Sandbox) -> Option<String> {
        let status = stdout(&sandbox.run(&["status"]));
        let (_, rest) = status.split_once("PID ")?;
        Some(rest.split_once(')')?.0.to_owned())
    }

    fn is_loaded(sandbox: &Sandbox) -> bool {
        let list = Command::new("launchctl")
            .args(["list", &sandbox.service_label()])
            .output();
        list.unwrap().status.success()
    }

    #[test]
    #[ignore = "registers a real launchd service"]
    fn the_daemon_comes_back_after_a_crash_but_not_after_stop() {
        let sandbox = Sandbox::installed_with_stubs(&["keychain"]);
        let started = sandbox.run(&["start"]);
        assert!(started.status.success(), "{}", stderr(&started));
        assert!(stdout(&started).contains("starts at login"));
        assert!(is_loaded(&sandbox));

        let crashed = pid(&sandbox).unwrap();
        let kill = Command::new("kill").args(["-9", &crashed]).status();
        assert!(kill.unwrap().success());
        wait_until("launchd restarts the daemon", || {
            pid(&sandbox).is_some_and(|pid| pid != crashed)
        });

        assert!(sandbox.run(&["stop"]).status.success());
        assert_eq!(pid(&sandbox), None);
        // Or it would come back later: launchd takes ten seconds to restart
        // something that has only just started.
        assert!(!is_loaded(&sandbox));

        // launchd refuses this while it is still busy stopping.
        assert!(sandbox.run(&["start"]).status.success());
    }

    /// That surprises people unless they are told.
    #[test]
    #[ignore = "registers a real launchd service"]
    fn a_failed_start_succeeds_by_itself_once_the_port_is_free() {
        let sandbox = Sandbox::installed_with_stubs(&["keychain"]);
        let mut other = Sandbox::installed();
        other.https = sandbox.https;
        let other_program = other.start_daemon();

        let output = sandbox.run(&["start"]);
        let text = stderr(&output);
        assert_eq!(output.status.code(), Some(1), "{text}");
        assert!(text.contains("Address already in use"), "{text}");
        assert!(text.contains("tries again"), "{text}");

        drop(other_program);
        wait_until("launchd starts the daemon", || pid(&sandbox).is_some());
    }

    /// Agents working side by side all run `start` when they find it down.
    #[test]
    #[ignore = "registers a real launchd service"]
    fn starting_several_at_once_succeeds_for_all() {
        let sandbox = Sandbox::installed_with_stubs(&["keychain"]);

        let starting: Vec<Child> = (0..6)
            .map(|_| {
                sandbox
                    .command(&["start"])
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped())
                    .spawn()
                    .unwrap()
            })
            .collect();

        for child in starting {
            let output = child.wait_with_output().unwrap();
            assert!(output.status.success(), "{}", stderr(&output));
        }
    }
}
