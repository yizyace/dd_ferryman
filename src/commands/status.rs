use std::path::Path;
use std::process::ExitCode;

use anyhow::Result;

use super::PLIST_PATH;
use crate::health::{self, Health};
use crate::settings::{DNS_ADDR, HTTPS_ADDR, RESOLVER_PATH};

const INSTALLED_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Only reports, never repairs. People and agents run this, without sudo, to
/// decide what to do next.
pub fn run() -> Result<ExitCode> {
    let health = health::check()?;
    let resolver_configured = Path::new(&RESOLVER_PATH.get()).exists();
    let launchd_installed = Path::new(PLIST_PATH).exists();

    print!(
        "{}",
        report(&health, resolver_configured, launchd_installed)
    );

    Ok(match health {
        Health::Running { .. } | Health::Outdated => ExitCode::SUCCESS,
        Health::Stopped | Health::Unknown(_) => ExitCode::FAILURE,
    })
}

fn report(health: &Health, resolver_configured: bool, launchd_installed: bool) -> String {
    match health {
        Health::Running { version, pid } => {
            let (dns, https, resolver) = (DNS_ADDR.get(), HTTPS_ADDR.get(), RESOLVER_PATH.get());
            let resolver_status = if resolver_configured {
                "configured"
            } else {
                "missing, restore it with: sudo dd-ferryman install"
            };
            let launchd_status = if launchd_installed {
                "installed"
            } else {
                "not installed"
            };
            let upgrade = if version == INSTALLED_VERSION {
                String::new()
            } else {
                format!(
                    "\nv{INSTALLED_VERSION} is installed, but v{version} is still running. \
                     Switch with: dd-ferryman install\n"
                )
            };
            format!(
                "dd-ferryman is running (v{version}, PID {pid})\n  \
                 DNS:      {dns}\n  \
                 HTTPS:    {https}\n  \
                 Resolver: {resolver} ({resolver_status})\n  \
                 Launchd:  {launchd_status}\n{upgrade}"
            )
        }
        Health::Outdated => {
            "dd-ferryman is running, but it is an older version that runs as root\n\
             Finish the upgrade once with: sudo dd-ferryman install\n"
                .to_owned()
        }
        Health::Stopped => "dd-ferryman is not running\n\
             Start it with: dd-ferryman start (no sudo needed)\n"
            .to_owned(),
        Health::Unknown(reason) => {
            format!("Cannot tell whether dd-ferryman is running: {reason}\n")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn running(version: &str) -> Health {
        Health::Running {
            version: version.to_owned(),
            pid: 12345,
        }
    }

    #[test]
    fn running_daemon_shows_where_it_listens() {
        let text = report(&running(INSTALLED_VERSION), true, true);

        assert!(text.contains("PID 12345"), "{text}");
        assert!(text.contains("DNS:      127.0.0.1:9253"), "{text}");
        assert!(text.contains("HTTPS:    0.0.0.0:443"), "{text}");
        assert!(text.contains("/etc/resolver/test (configured)"), "{text}");
        assert!(text.contains("Launchd:  installed"), "{text}");
        assert!(!text.contains("still running"), "{text}");
    }

    #[test]
    fn missing_resolver_is_pointed_out() {
        let text = report(&running(INSTALLED_VERSION), false, true);

        assert!(text.contains("/etc/resolver/test (missing"), "{text}");
    }

    #[test]
    fn a_daemon_left_over_from_before_an_upgrade_is_pointed_out() {
        let text = report(&running("0.0.9"), true, true);

        assert!(text.contains("v0.0.9 is still running"), "{text}");
        assert!(text.contains("dd-ferryman install"), "{text}");
        assert!(!text.contains("sudo"), "{text}");
    }

    #[test]
    fn a_root_daemon_from_an_older_version_counts_as_running() {
        let text = report(&Health::Outdated, true, false);

        assert!(text.starts_with("dd-ferryman is running"), "{text}");
        assert!(text.contains("sudo dd-ferryman install"), "{text}");
    }
}
