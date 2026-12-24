//! Stops daemons that launchd does not manage.

use std::process::Command;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use rustix::io::Errno;
use rustix::process::{Pid, Signal, kill_process};

use crate::health::{self, Health};
use crate::settings::HTTPS_ADDR;

const PROCESS_NAME: &str = "dd-ferryman";

/// Asks a daemon to stop and waits until its ports are free.
pub fn stop(pid: u32) -> Result<()> {
    terminate(pid)?;

    let deadline = Instant::now() + Duration::from_secs(5);
    while health::check()? != Health::Stopped {
        if Instant::now() > deadline {
            bail!("dd-ferryman (PID {pid}) is still running after being asked to stop");
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    Ok(())
}

fn terminate(pid: u32) -> Result<()> {
    let target = i32::try_from(pid).ok().and_then(Pid::from_raw);
    let target = target.with_context(|| format!("invalid PID: {pid}"))?;
    match kill_process(target, Signal::TERM) {
        Err(Errno::SRCH) => Ok(()), // Already gone.
        result => result.with_context(|| format!("failed to stop dd-ferryman (PID {pid})")),
    }
}

/// Every dd-ferryman that holds the HTTPS port, according to the kernel. Root
/// must not rely on a PID file, or on what a process says about itself.
pub fn listeners() -> Result<Vec<u32>> {
    let port = HTTPS_ADDR.addr()?.port();
    let output = Command::new("lsof")
        .args(["-nP", &format!("-iTCP:{port}"), "-sTCP:LISTEN", "-Fpc"])
        .output()
        .context("failed to run lsof")?;
    Ok(pids_of_daemons(&String::from_utf8_lossy(&output.stdout)))
}

/// Reads `lsof -Fpc`: a line with `p` and the PID, then one with `c` and the
/// command name.
fn pids_of_daemons(lsof: &str) -> Vec<u32> {
    let mut pid: Option<u32> = None;
    let mut found = Vec::new();
    for line in lsof.lines() {
        if let Some(value) = line.strip_prefix('p') {
            pid = value.parse().ok();
        } else if line.strip_prefix('c') == Some(PROCESS_NAME) {
            found.extend(pid);
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    /// It may end by itself in the moment before we ask it to.
    #[test]
    fn a_process_that_is_already_gone_counts_as_stopped() {
        let mut child = Command::new("true").spawn().unwrap();
        child.wait().unwrap();

        assert!(terminate(child.id()).is_ok());
    }

    #[test]
    fn finds_the_daemon_among_listeners() {
        let lsof = "p72166\ncdd-ferryman\nf10\n";
        assert_eq!(pids_of_daemons(lsof), [72166]);
    }

    #[test]
    fn leaves_other_programs_alone() {
        let lsof = "p501\ncnginx\nf6\np502\ncdd-ferryman-ui\nf7\n";
        assert_eq!(pids_of_daemons(lsof), Vec::<u32>::new());
    }
}
