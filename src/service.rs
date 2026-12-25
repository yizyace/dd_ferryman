//! Keeps the daemon running through a launchd service that belongs to the user.
//!
//! macOS lets ordinary users bind port 443 on `0.0.0.0`, so nothing about this
//! needs root: not starting, not stopping, not restarting after an upgrade.

use std::fs::{File, OpenOptions, TryLockError};
use std::io::ErrorKind;
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};

use crate::health::{self, Health};
use crate::settings::{self, HTTPS_ADDR, SERVICE_LABEL};
use crate::{paths, process, server, setup};

/// Why `stop` leaves alone what 0.1.x has set up.
const ONLY_ROOT_CAN_STOP_IT: &str = "an older version set dd-ferryman up to run as root, \
     so only root can stop it\n\
     Replace it once with: sudo dd-ferryman install";

pub struct Service {
    uid: u32,
    label: String,
    plist: PathBuf,
}

impl Service {
    pub fn of(uid: u32) -> Result<Self> {
        let home = dirs::home_dir().context("could not determine home directory")?;
        let label = SERVICE_LABEL.get();
        let plist = home.join(format!("Library/LaunchAgents/{label}.plist"));
        Ok(Self { uid, label, plist })
    }

    pub fn current() -> Result<Self> {
        Self::of(rustix::process::getuid().as_raw())
    }

    pub fn starts_at_login(&self) -> bool {
        self.plist.exists() && !self.is_disabled()
    }

    /// Whether launchd refuses to run the service, because somebody has used
    /// `launchctl disable` or `unload -w` on it.
    fn is_disabled(&self) -> bool {
        // Without an answer, there is no reason to believe so.
        let list = launchctl(&["print-disabled", &self.domain()]).unwrap_or_default();
        is_disabled_in(&list, &self.label)
    }

    pub fn enable(&self) -> Result<()> {
        if self.is_disabled() {
            launchctl(&["enable", &self.target()])?;
        }
        Ok(())
    }

    /// Starts the daemon and returns once it answers.
    pub fn start(&self) -> Result<()> {
        let _turn = wait_for_turn()?;
        if matches!(health::check()?, Health::Running { .. }) {
            return Ok(()); // Another command was faster.
        }
        setup::require()?;
        self.launch().context(setup::NOT_A_JOB_FOR_SUDO)
    }

    fn launch(&self) -> Result<()> {
        let log = NewLogLines::from_now()?;
        let Err(e) = self.load() else {
            return wait_until_running(&log).context(
                "launchd tries again every 10 seconds, so dd-ferryman starts by itself \
                 once the problem is gone",
            );
        };
        println!(
            "launchd cannot run dd-ferryman here ({e:#}), so it becomes a plain background process.\n\
             It will not restart after a crash, and if this shell is in a sandbox, so is dd-ferryman.\n\
             To fix both, run this in a normal terminal: dd-ferryman install"
        );
        detach()?;
        wait_until_running(&log)
    }

    /// Stops the daemon, however it was started. Returns whether there was
    /// anything to stop.
    pub fn stop(&self) -> Result<bool> {
        let _turn = wait_for_turn()?;
        if setup::has_old_service() {
            bail!(ONLY_ROOT_CAN_STOP_IT);
        }
        let was_loaded = self.unload()?;
        match health::check()? {
            Health::Running { pid, .. } => {
                process::stop(pid)?;
                Ok(true)
            }
            Health::Stopped => Ok(was_loaded),
            Health::Outdated => bail!(ONLY_ROOT_CAN_STOP_IT),
            Health::Unknown(reason) => bail!("cannot tell whether dd-ferryman stopped: {reason}"),
        }
    }

    /// Stops the service and forgets about it, so it stays off after a reboot.
    /// Returns whether there was one, be it only in the memory of launchd.
    pub fn remove(&self) -> Result<bool> {
        let was_loaded = self.unload()?;
        match std::fs::remove_file(&self.plist) {
            Ok(()) => Ok(true),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(was_loaded),
            Err(e) => Err(e).with_context(|| format!("failed to remove {}", self.plist.display())),
        }
    }

    fn load(&self) -> Result<()> {
        if let Some(dir) = self.plist.parent() {
            std::fs::create_dir_all(dir)
                .with_context(|| format!("failed to create {}", dir.display()))?;
        }
        std::fs::write(&self.plist, self.definition()?)
            .with_context(|| format!("failed to write {}", self.plist.display()))?;
        self.unload()?;
        launchctl(&["bootstrap", &self.domain(), &self.plist.to_string_lossy()])?;
        Ok(())
    }

    fn unload(&self) -> Result<bool> {
        if !self.is_loaded() {
            return Ok(false);
        }
        launchctl(&["bootout", &self.target()])?;

        // launchd refuses to load a service it is still unloading.
        let deadline = Instant::now() + Duration::from_secs(10);
        while self.is_loaded() {
            if Instant::now() > deadline {
                bail!("launchd did not stop {} in time", self.label);
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        Ok(true)
    }

    fn is_loaded(&self) -> bool {
        launchctl(&["print", &self.target()]).is_ok()
    }

    fn domain(&self) -> String {
        format!("gui/{}", self.uid)
    }

    fn target(&self) -> String {
        format!("gui/{}/{}", self.uid, self.label)
    }

    fn definition(&self) -> Result<String> {
        let exe = std::env::current_exe().context("failed to get current executable path")?;
        let home = dirs::home_dir().context("could not determine home directory")?;
        let mut environment = vec![("HOME", home.to_string_lossy().into_owned())];
        environment.extend(settings::daemon_overrides());
        Ok(render_plist(
            &self.label,
            &exe.to_string_lossy(),
            &paths::log_path()?.to_string_lossy(),
            &environment,
        ))
    }
}

/// `ProcessType` keeps macOS from slowing the proxy down as background work,
/// and the default limit of 256 open files is tight at two per connection.
fn render_plist(label: &str, exe: &str, log: &str, environment: &[(&str, String)]) -> String {
    let environment = environment
        .iter()
        .map(|(key, value)| {
            format!(
                "\n        <key>{key}</key>\n        <string>{}</string>",
                escape(value)
            )
        })
        .collect::<Vec<_>>()
        .concat();
    let (exe, log) = (escape(exe), escape(log));
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>{label}</string>
    <key>ProgramArguments</key>
    <array>
        <string>{exe}</string>
        <string>start</string>
        <string>--foreground</string>
    </array>
    <key>RunAtLoad</key>
    <true/>
    <key>KeepAlive</key>
    <true/>
    <key>ProcessType</key>
    <string>Interactive</string>
    <key>SoftResourceLimits</key>
    <dict>
        <key>NumberOfFiles</key>
        <integer>8192</integer>
    </dict>
    <key>EnvironmentVariables</key>
    <dict>{environment}
    </dict>
    <key>StandardOutPath</key>
    <string>{log}</string>
    <key>StandardErrorPath</key>
    <string>{log}</string>
</dict>
</plist>
"#
    )
}

fn escape(text: &str) -> String {
    text.replace('&', "&amp;").replace('<', "&lt;")
}

fn is_disabled_in(list: &str, label: &str) -> bool {
    list.contains(&format!("\"{label}\" => disabled"))
}

/// Returns what launchctl says.
fn launchctl(args: &[&str]) -> Result<String> {
    let output = Command::new("launchctl")
        .args(args)
        .output()
        .context("failed to run launchctl")?;
    if !output.status.success() {
        // Without the second line, which recommends to try again as root.
        let error = String::from_utf8_lossy(&output.stderr);
        let error = error.lines().next().unwrap_or("no reason given");
        bail!("launchctl {} failed: {error}", args[0]);
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// Makes commands that start or stop the daemon take turns, because agents
/// working side by side run them at the same moment. Lasts until dropped.
pub fn wait_for_turn() -> Result<Option<File>> {
    // Without a data directory there is no daemon to argue about.
    let Ok(turn) = File::open(paths::data_dir()?) else {
        return Ok(None);
    };
    lock(&turn, Duration::from_secs(120))?;
    Ok(Some(turn))
}

/// Does not wait forever, because the other command may never finish. Somebody
/// may have suspended it.
fn lock(turn: &File, patience: Duration) -> Result<()> {
    let began = Instant::now();
    let mut silent = true;
    loop {
        match turn.try_lock() {
            Ok(()) => return Ok(()),
            Err(TryLockError::WouldBlock) if began.elapsed() < patience => {
                if silent && began.elapsed() > Duration::from_secs(1) {
                    println!("Waiting for another dd-ferryman command to finish");
                    silent = false;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(TryLockError::WouldBlock) => bail!(still_busy(patience)),
            Err(TryLockError::Error(e)) => {
                return Err(e).context("failed to wait for another dd-ferryman command");
            }
        }
    }
}

/// The pattern leaves out the daemon, whose command line ends in `--foreground`.
fn still_busy(patience: Duration) -> String {
    format!(
        "another dd-ferryman command is still busy after {patience:?}\n\
         Find it with: pgrep -fl 'dd-ferryman [a-z]*$'"
    )
}

fn detach() -> Result<()> {
    let log_path = paths::log_path()?;
    let log = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)
        .with_context(|| format!("failed to open log file: {}", log_path.display()))?;
    Command::new(std::env::current_exe().context("failed to get current executable path")?)
        .args(["start", "--foreground"])
        .stdin(Stdio::null())
        .stdout(log.try_clone().context("failed to clone log file handle")?)
        .stderr(log)
        // Its own group, so it outlives the shell or agent that started it.
        .process_group(0)
        .spawn()
        .context("failed to start the daemon")?;
    Ok(())
}

/// What the daemon logs from now on, to explain a failed start.
struct NewLogLines {
    path: PathBuf,
    start: usize,
}

impl NewLogLines {
    fn from_now() -> Result<Self> {
        let path = paths::log_path()?;
        let start = std::fs::read(&path).map_or(0, |log| log.len());
        Ok(Self { path, start })
    }

    fn read(&self) -> String {
        let log = std::fs::read(&self.path).unwrap_or_default();
        String::from_utf8_lossy(log.get(self.start..).unwrap_or_default()).into_owned()
    }
}

/// Being started is not the same as working, so wait for an answer.
fn wait_until_running(log: &NewLogLines) -> Result<()> {
    let mut deadline = Instant::now() + Duration::from_secs(15);
    let mut waits_for_port = false;
    loop {
        if matches!(health::check()?, Health::Running { .. }) {
            return Ok(());
        }
        let news = log.read();
        if !waits_for_port && news.contains(server::WAITING) {
            waits_for_port = true;
            deadline += server::PATIENCE;
            println!(
                "Waiting for macOS to release port {}. It can hold on to closed connections \
                 for a minute",
                HTTPS_ADDR.addr()?.port()
            );
        }
        if news.contains("Error: ") || Instant::now() > deadline {
            bail!("the daemon does not answer. Its log says:\n\n{news}");
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[cfg(test)]
mod tests {
    use std::process::Child;

    use rustix::process::{Pid, Signal, kill_process_group};

    use super::*;

    /// Somebody may have suspended it with Ctrl-Z.
    #[test]
    fn waiting_for_another_command_ends_at_some_point() {
        let dir = tempfile::tempdir().unwrap();
        let other = File::open(dir.path()).unwrap();
        let this = File::open(dir.path()).unwrap();
        other.lock().unwrap();

        let error = lock(&this, Duration::from_millis(100)).unwrap_err();
        assert!(error.to_string().contains("another dd-ferryman command"));

        // Another test that starts a program can hold on to it for a moment.
        drop(other);
        assert!(lock(&this, Duration::from_secs(30)).is_ok());
    }

    /// Whoever is told to look for a stuck command must not end up with the
    /// daemon, which is fine.
    #[test]
    fn the_advice_for_finding_the_other_command_does_not_find_the_daemon() {
        let pretend_to_be = |command_line: &str| {
            Command::new("sh")
                .args(["-c", "sleep 30; :"])
                .args(command_line.split(' '))
                .process_group(0)
                .spawn()
                .unwrap()
        };
        let mut daemon = pretend_to_be("/opt/homebrew/bin/dd-ferryman start --foreground");
        let mut stuck = ["start", "stop", "install", "uninstall"]
            .map(|command| pretend_to_be(&format!("dd-ferryman {command}")));

        let advice = still_busy(Duration::from_secs(120));
        let (_, command) = advice.split_once("Find it with: ").unwrap();
        let output = Command::new("sh").args(["-c", command]).output().unwrap();

        for child in stuck.iter_mut().chain([&mut daemon]) {
            let group = Pid::from_child(child);
            kill_process_group(group, Signal::KILL).unwrap();
            child.wait().unwrap();
        }
        let listed = String::from_utf8(output.stdout).unwrap();
        let lists = |child: &Child| {
            let pid = child.id().to_string();
            listed
                .lines()
                .any(|line| line.split(' ').next() == Some(&pid))
        };
        assert!(stuck.iter().all(lists), "{listed}");
        assert!(!lists(&daemon), "{listed}");
    }

    #[test]
    fn only_the_service_itself_counts_as_disabled() {
        let list = "\tdisabled services = {\n\t\t\"com.dd-ferryman\" => enabled\n\
                    \t\t\"com.dd-ferryman.other\" => disabled\n\t}\n";

        assert!(!is_disabled_in(list, "com.dd-ferryman"));
        assert!(!is_disabled_in(list, "other"));
        assert!(is_disabled_in(list, "com.dd-ferryman.other"));
    }

    fn sample() -> String {
        let environment = [("HOME", "/Users/R&D <test>".to_owned())];
        render_plist(
            "com.dd-ferryman",
            "/opt/homebrew/bin/dd-ferryman",
            "/Users/me/.dd-ferryman/ferryman.log",
            &environment,
        )
    }

    #[test]
    fn plist_starts_the_daemon_and_keeps_it_running() {
        let plist = sample();

        assert!(plist.contains("<string>com.dd-ferryman</string>"));
        assert!(plist.contains("<string>/opt/homebrew/bin/dd-ferryman</string>"));
        assert!(plist.contains("<string>--foreground</string>"));
        assert!(plist.contains("<key>RunAtLoad</key>\n    <true/>"));
        assert!(plist.contains("<key>KeepAlive</key>\n    <true/>"));
        assert!(plist.contains("<string>/Users/me/.dd-ferryman/ferryman.log</string>"));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn plist_is_valid_even_with_awkward_paths() {
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(file.path(), sample()).unwrap();

        let home = Command::new("plutil")
            .args(["-extract", "EnvironmentVariables.HOME", "raw"])
            .arg(file.path())
            .output()
            .unwrap();

        assert_eq!(
            String::from_utf8_lossy(&home.stdout).trim(),
            "/Users/R&D <test>"
        );
    }
}
