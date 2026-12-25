use std::fmt::Display;
use std::path::PathBuf;

use anyhow::{Result, bail};

use crate::privilege::User;
use crate::service::{self, Service};
use crate::settings::RESOLVER_PATH;
use crate::{paths, process, setup};

/// Undoes `install`. Needs root, so that it is all or nothing: without it, the
/// data would go while the trusted certificate stayed behind.
pub fn run(user: User) -> Result<()> {
    let service = Service::of(user.uid)?;
    let resolver = PathBuf::from(RESOLVER_PATH.get());
    let ca_cert = paths::ca_cert_path()?;
    let data_dir = paths::data_dir()?;
    let mut cleanup = Cleanup::default();

    // Comes first, because it waits for someone to type a password, and others
    // may want to use dd-ferryman until then.
    if ca_cert.exists() && setup::ca_is_trusted(&ca_cert) != Some(false) {
        let done = "Removed trust in the certificate authority";
        cleanup.step(done, setup::distrust_ca(&ca_cert));
    }

    // From here on, a `start` would bring back what is already gone.
    let _turn = service::wait_for_turn()?;
    match service.remove() {
        Ok(false) => {} // There was none.
        result => cleanup.step("Removed the launchd service", result.map(drop)),
    }
    if setup::has_old_service() {
        cleanup.step("Removed the old service", setup::remove_old_service());
    }
    for pid in process::listeners()? {
        cleanup.step("Stopped dd-ferryman", process::stop(pid));
    }
    if setup::resolver_is_configured()? == Some(true) {
        let done = format!("Removed {}", resolver.display());
        cleanup.step(done, std::fs::remove_file(&resolver).map_err(Into::into));
    }
    // Keeps the certificate around as long as something is left to retry.
    if data_dir.exists() && cleanup.failed == 0 {
        let done = format!("Removed {}", data_dir.display());
        cleanup.step(done, std::fs::remove_dir_all(&data_dir).map_err(Into::into));
    }

    cleanup.finish()?;
    // It may be somebody else's, so that is not for us to remove.
    if let Some(advice) = setup::leftover_trust() {
        println!("{advice}");
    }
    Ok(())
}

#[derive(Default)]
struct Cleanup {
    done: usize,
    failed: usize,
}

impl Cleanup {
    /// Reports one step and carries on, so that one failure does not leave
    /// everything after it behind too.
    fn step(&mut self, done: impl Display, result: Result<()>) {
        match result {
            Ok(()) => {
                self.done += 1;
                println!("{done}");
            }
            Err(e) => {
                self.failed += 1;
                eprintln!("Failed: {e:#}");
            }
        }
    }

    fn finish(self) -> Result<()> {
        match self {
            Self { done: 0, failed: 0 } => println!("dd-ferryman is not installed"),
            Self { failed: 0, .. } => println!("dd-ferryman is uninstalled"),
            _ => bail!("dd-ferryman is only partly uninstalled, run this again to retry"),
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use anyhow::anyhow;

    use super::*;

    #[test]
    fn nothing_to_remove_is_a_success() {
        assert!(Cleanup::default().finish().is_ok());
    }

    #[test]
    fn a_failed_step_is_not_hidden_by_later_ones() {
        let mut cleanup = Cleanup::default();

        cleanup.step("first", Err(anyhow!("no permission")));
        cleanup.step("second", Ok(()));

        assert_eq!(cleanup.done, 1);
        assert!(cleanup.finish().is_err());
    }
}
