use std::process::ExitCode;

use anyhow::Result;

use crate::health::{self, Health};
use crate::service::Service;
use crate::settings::{DNS_ADDR, HTTPS_ADDR, RESOLVER_PATH};
use crate::{paths, setup};

const INSTALLED_VERSION: &str = env!("CARGO_PKG_VERSION");

/// What starts the daemon again after a crash or a reboot.
enum StartedBy {
    Service,
    /// Left behind by 0.1.x. Runs whatever version is installed.
    OldService,
    Nobody,
}

/// Only reports, never repairs. People and agents run this, without sudo, to
/// decide what to do next.
pub fn run() -> Result<ExitCode> {
    let health = health::check()?;
    let started_by = if setup::has_old_service() {
        StartedBy::OldService
    } else if Service::current()?.starts_at_login() {
        StartedBy::Service
    } else {
        StartedBy::Nobody
    };

    let resolver_configured = setup::resolver_is_configured()?;
    print!("{}", report(&health, resolver_configured, &started_by)?);

    Ok(match health {
        Health::Running { .. } | Health::Outdated => ExitCode::SUCCESS,
        Health::Stopped | Health::Unknown(_) => ExitCode::FAILURE,
    })
}

fn report(
    health: &Health,
    resolver_configured: Option<bool>,
    started_by: &StartedBy,
) -> Result<String> {
    let text = match health {
        Health::Running { version, pid } => {
            let (dns, https, resolver) = (DNS_ADDR.get(), HTTPS_ADDR.get(), RESOLVER_PATH.get());
            let resolver_status = match resolver_configured {
                Some(true) => "configured",
                Some(false) => "does not point here, fix it with: sudo dd-ferryman install",
                None => "cannot be read from here",
            };
            let service_status = match started_by {
                StartedBy::Service => "starts at login",
                StartedBy::OldService => "starts at boot, through a service that runs as root",
                StartedBy::Nobody => {
                    "does not start at login, change that with: dd-ferryman install"
                }
            };
            let upgrade = match started_by {
                StartedBy::OldService => format!("\n{}\n", finish_upgrade(started_by)),
                _ if version == INSTALLED_VERSION => String::new(),
                _ => format!(
                    "\nv{INSTALLED_VERSION} is installed, but v{version} is still running. \
                     Switch with: dd-ferryman install\n"
                ),
            };
            format!(
                "dd-ferryman is running (v{version}, PID {pid})\n  \
                 DNS:      {dns}\n  \
                 HTTPS:    {https}\n  \
                 Resolver: {resolver} ({resolver_status})\n  \
                 Service:  {service_status}\n  \
                 Log:      {}\n{upgrade}",
                paths::log_path()?.display()
            )
        }
        Health::Outdated => format!(
            "dd-ferryman is running, but it is an older version that runs as root\n\
             {}\n",
            finish_upgrade(started_by)
        ),
        Health::Stopped => {
            // Not being allowed to look is something for `start` to explain.
            let todo = setup::todo().ok().flatten();
            let todo = todo.as_deref();
            format!(
                "dd-ferryman is not running\n{}\n",
                todo.unwrap_or("Start it with: dd-ferryman start (no sudo needed)")
            )
        }
        Health::Unknown(reason) => {
            format!("Cannot tell whether dd-ferryman is running: {reason}\n")
        }
    };
    Ok(text)
}

/// What to do about an old version. Agents read this too, and must not end up
/// waiting for a password while it is working fine.
fn finish_upgrade(started_by: &StartedBy) -> &'static str {
    match started_by {
        StartedBy::OldService => {
            "It works, so there is no hurry. \
             Finish the upgrade when convenient: sudo dd-ferryman install"
        }
        StartedBy::Service | StartedBy::Nobody => {
            "It works, so there is no hurry, but it will not survive a restart of this Mac. \
             Finish the upgrade before that: sudo dd-ferryman install"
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
        let text = report(&running(INSTALLED_VERSION), Some(true), &StartedBy::Service).unwrap();

        assert!(text.contains("PID 12345"), "{text}");
        assert!(text.contains("DNS:      127.0.0.1:9253"), "{text}");
        assert!(text.contains("HTTPS:    0.0.0.0:443"), "{text}");
        assert!(text.contains("/etc/resolver/test (configured)"), "{text}");
        assert!(text.contains("Service:  starts at login"), "{text}");
        assert!(text.contains(".dd-ferryman/ferryman.log"), "{text}");
        assert!(!text.contains("still running"), "{text}");
    }

    #[test]
    fn a_resolver_file_that_does_not_work_is_pointed_out() {
        let text = report(
            &running(INSTALLED_VERSION),
            Some(false),
            &StartedBy::Service,
        )
        .unwrap();

        assert!(text.contains("/etc/resolver/test (does not"), "{text}");
        assert!(text.contains("sudo dd-ferryman install"), "{text}");
    }

    #[test]
    fn not_being_allowed_to_look_is_no_reason_for_sudo() {
        let text = report(&running(INSTALLED_VERSION), None, &StartedBy::Service).unwrap();

        assert!(!text.contains("sudo"), "{text}");
    }

    #[test]
    fn a_daemon_left_over_from_before_an_upgrade_is_pointed_out() {
        let text = report(&running("0.0.9"), Some(true), &StartedBy::Service).unwrap();

        assert!(text.contains("v0.0.9 is still running"), "{text}");
        assert!(text.contains("dd-ferryman install"), "{text}");
        assert!(!text.contains("sudo"), "{text}");
    }

    #[test]
    fn a_root_daemon_from_an_older_version_counts_as_running() {
        let text = report(&Health::Outdated, Some(true), &StartedBy::Nobody).unwrap();

        assert!(text.starts_with("dd-ferryman is running"), "{text}");
        assert!(text.contains("no hurry"), "{text}");
        assert!(text.contains("restart of this Mac"), "{text}");
        assert!(text.contains("sudo dd-ferryman install"), "{text}");
    }

    /// Its service starts it again, so nobody has to hurry.
    #[test]
    fn an_older_version_with_a_service_does_not_warn_of_a_restart() {
        let text = report(&Health::Outdated, Some(true), &StartedBy::OldService).unwrap();

        assert!(text.contains("when convenient"), "{text}");
        assert!(text.contains("sudo dd-ferryman install"), "{text}");
        assert!(!text.contains("restart of this Mac"), "{text}");
    }
}
