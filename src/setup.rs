//! One-time setup: the only part of dd-ferryman that needs root.

use std::io::ErrorKind;
use std::net::SocketAddr;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::process::Command;

use anyhow::{Context, Result, bail};

use crate::health::{self, Health};
use crate::privilege::User;
use crate::settings::{DNS_ADDR, OLD_SERVICE, RESOLVER_PATH};
use crate::{paths, process, tls};

const OLD_SERVICE_TARGET: &str = "system/com.dd-ferryman";
const SYSTEM_KEYCHAIN: &str = "/Library/Keychains/System.keychain";

/// For failures that look like a job for sudo, and are not.
pub const NOT_A_JOB_FOR_SUDO: &str = "failed to start dd-ferryman. Using sudo would not help. \
     If this shell is in a sandbox, try again outside it";

/// Fails with the one command to run if setup is incomplete. Never prompts,
/// because there may be nobody around to answer.
pub fn require() -> Result<()> {
    match todo().context(NOT_A_JOB_FOR_SUDO)? {
        Some(todo) => bail!(todo),
        None => Ok(()),
    }
}

/// What is left to set up, and how.
pub fn todo() -> Result<Option<String>> {
    let missing = missing()?;
    if missing.is_empty() {
        return Ok(None);
    }
    Ok(Some(format!(
        "dd-ferryman still needs its one-time setup:\n  - {}\n\
         Run this once: sudo dd-ferryman install\n\
         After that, nothing but uninstall needs sudo",
        missing.join("\n  - ")
    )))
}

fn missing() -> Result<Vec<String>> {
    let mut missing = Vec::new();
    if tls::ca::ca_exists()? {
        let key = paths::ca_key_path()?;
        let owner =
            std::fs::metadata(&key).with_context(|| format!("cannot look at {}", key.display()))?;
        if owner.uid() == 0 {
            missing.push("the certificate authority belongs to root".to_owned());
        }
        if ca_is_trusted(&paths::ca_cert_path()?) == Some(false) {
            missing.push("macOS does not trust the certificate authority".to_owned());
        }
    } else {
        missing.push("there is no certificate authority".to_owned());
    }
    if resolver_is_configured()? == Some(false) {
        let resolver = RESOLVER_PATH.get();
        missing.push(format!("{resolver} does not point to dd-ferryman"));
    }
    if has_old_service() {
        missing.push("the old service, which runs as root, is still there".to_owned());
    }
    Ok(missing)
}

/// Does everything that needs root. Safe to run again.
///
/// The old daemon goes last, so that it keeps serving if anything fails.
pub fn run_as_root(user: User) -> Result<()> {
    paths::ensure_dirs()?;
    // Right away, because `link` needs these folders even if the rest fails.
    paths::give_data_dir_to(user)?;
    if !tls::ca::ca_exists()? {
        println!("Creating a local certificate authority");
        tls::ca::create_ca()?;
        paths::give_data_dir_to(user)?;
    }

    let cert = paths::ca_cert_path()?;
    if ca_is_trusted(&cert) != Some(true) {
        println!("Trusting it in the macOS system keychain");
        trust_ca(&cert)?;
    }

    if resolver_is_configured()? != Some(true) {
        write_resolver_file(Path::new(&RESOLVER_PATH.get()), DNS_ADDR.addr()?)?;
    }

    // Nothing reads this any more, and a stale one is misleading.
    let _ = std::fs::remove_file(paths::data_dir()?.join("ferryman.pid"));
    remove_old_service()?;
    if health::check()? == Health::Outdated {
        for pid in process::listeners()? {
            println!("Stopping the old dd-ferryman, which runs as root (PID {pid})");
            process::stop(pid)?;
        }
    }
    Ok(())
}

pub fn has_old_service() -> bool {
    Path::new(&OLD_SERVICE.get()).exists()
}

pub fn remove_old_service() -> Result<()> {
    if !has_old_service() {
        return Ok(());
    }
    println!("Removing the old system service, which runs as root");
    // Fails when it is not loaded, which is where this is going anyway.
    let _ = Command::new("launchctl")
        .args(["bootout", OLD_SERVICE_TARGET])
        .output();
    let plist = OLD_SERVICE.get();
    std::fs::remove_file(&plist).with_context(|| format!("failed to remove {plist}"))
}

/// Has macOS evaluate the certificate. Its list of trust settings is no
/// substitute: a CA trusted for everything shows up with zero settings, and
/// matching by name would accept a different CA called the same.
///
/// `None` means there is no telling, as in a sandbox. `security` fails then as
/// well, but without naming anything wrong with the certificate.
pub fn ca_is_trusted(cert: &Path) -> Option<bool> {
    let output = Command::new("security")
        .args(["verify-cert", "-l", "-L", "-p", "basic", "-c"])
        .arg(cert)
        .output()
        .ok()?;
    if output.status.success() {
        return Some(true);
    }
    let found_a_problem = [output.stdout, output.stderr]
        .iter()
        .any(|text| String::from_utf8_lossy(text).contains("CSSMERR"));
    found_a_problem.then_some(false)
}

fn trust_ca(cert: &Path) -> Result<()> {
    let status = Command::new("security")
        .args(["add-trusted-cert", "-d", "-k", SYSTEM_KEYCHAIN])
        .arg(cert)
        .status()
        .context("failed to run security")?;
    if !status.success() {
        bail!("macOS did not accept the certificate authority");
    }
    Ok(())
}

pub fn distrust_ca(cert: &Path) -> Result<()> {
    // Or it looks stuck, because that window can be hidden behind others.
    println!(
        "Removing trust in the certificate authority. macOS may ask for your password in a window"
    );
    let status = Command::new("security")
        .args(["remove-trusted-cert", "-d"])
        .arg(cert)
        .status()
        .context("failed to run security")?;
    if !status.success() {
        bail!("macOS still trusts the certificate authority");
    }
    Ok(())
}

/// What to do if macOS trusts a certificate authority of ours that is not in
/// the data directory.
pub fn leftover_trust() -> Option<String> {
    let output = Command::new("security")
        .args(["dump-trust-settings", "-d"])
        .output()
        .ok()?;
    let name = tls::ca::NAME;
    lists_our_ca(&String::from_utf8_lossy(&output.stdout)).then(|| {
        format!(
            "macOS still trusts a certificate authority called \"{name}\". Either another \
             user of this Mac needs it, or its folder was deleted before uninstalling.\n\
             If nobody needs it, list the hashes of that name and remove each of them. macOS \
             may ask for your password in a window:\n  \
             security find-certificate -a -Z -c \"{name}\" {SYSTEM_KEYCHAIN} | grep SHA-1\n  \
             sudo security delete-certificate -t -Z <hash> {SYSTEM_KEYCHAIN}"
        )
    })
}

/// Reads the output of `security dump-trust-settings`.
fn lists_our_ca(trusted: &str) -> bool {
    trusted
        .lines()
        .filter_map(|line| line.strip_prefix("Cert ")?.split_once(": "))
        .any(|(_, name)| name == tls::ca::NAME)
}

/// Whether macOS sends lookups of `.test` names here. Other tools, such as
/// Laravel Valet, use the same file for a DNS server of their own.
///
/// `None` means that this process is not allowed to look.
pub fn resolver_is_configured() -> Result<Option<bool>> {
    match std::fs::read_to_string(RESOLVER_PATH.get()) {
        Ok(text) => Ok(Some(points_to(DNS_ADDR.addr()?, &text))),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(Some(false)),
        Err(_) => Ok(None),
    }
}

fn points_to(server: SocketAddr, resolver: &str) -> bool {
    let has = |key: &str, value: &str| {
        let mut lines = resolver.lines();
        lines.any(|line| line.split_whitespace().take(2).eq([key, value]))
    };
    has("nameserver", &server.ip().to_string()) && has("port", &server.port().to_string())
}

fn write_resolver_file(path: &Path, server: SocketAddr) -> Result<()> {
    let name = path.display();
    if let Ok(target) = std::fs::read_link(path) {
        // Without the text, which may not be meant for everybody.
        println!("Replacing {name}, which was a link to {}", target.display());
    } else if let Ok(old) = std::fs::read_to_string(path) {
        println!(
            "Replacing {name}, which pointed to another DNS server:\n{}",
            old.trim_end()
        );
    } else {
        println!("Writing {name}");
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("failed to create {}", parent.display()))?;
    }
    let text = format!("nameserver {}\nport {}\n", server.ip(), server.port());
    paths::create_file(path, 0o644, &text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_resolver_file_with_our_address_counts() {
        let ours = "127.0.0.1:9253".parse().unwrap();

        for (resolver, expected) in [
            ("nameserver 127.0.0.1\nport 9253\n", true),
            (
                "# by puma-dev\nport 9253\n nameserver\t127.0.0.1 # us\n",
                true,
            ),
            ("nameserver 127.0.0.1\n", false),
            ("nameserver 127.0.0.1\nport 53\n", false),
            ("nameserver 192.168.1.1\nport 9253\n", false),
            ("#nameserver 127.0.0.1\n#port 9253\n", false),
            ("", false),
        ] {
            assert_eq!(points_to(ours, resolver), expected, "{resolver}");
        }
    }

    /// Setup runs as root, which must not end up writing somewhere else.
    #[test]
    fn a_link_in_place_of_the_resolver_file_is_replaced_and_not_followed() {
        let dir = tempfile::tempdir().unwrap();
        let elsewhere = dir.path().join("elsewhere");
        std::fs::write(&elsewhere, "precious").unwrap();
        let resolver = dir.path().join("resolver/test");
        std::fs::create_dir(dir.path().join("resolver")).unwrap();
        std::os::unix::fs::symlink(&elsewhere, &resolver).unwrap();

        // The second time, a file takes the place of a file.
        for port in [9253, 9254] {
            let server = SocketAddr::from(([127, 0, 0, 1], port));
            write_resolver_file(&resolver, server).unwrap();

            let meta = std::fs::symlink_metadata(&resolver).unwrap();
            assert!(meta.is_file());
            assert_eq!(meta.mode() & 0o777, 0o644);
            let text = std::fs::read_to_string(&resolver).unwrap();
            assert!(points_to(server, &text), "{text}");
        }
        assert_eq!(std::fs::read_to_string(&elsewhere).unwrap(), "precious");
    }

    #[test]
    fn a_trusted_ca_called_like_ours_is_found_among_others() {
        let others = "Number of trusted certs = 2\nCert 0: mkcert me@my-mac\n   \
                      Number of trust settings : 2\nCert 1: not a dd-ferryman Local CA\n";
        let ours = "Cert 2: dd-ferryman Local CA\n   Number of trust settings : 0\n";

        assert!(!lists_our_ca(others));
        assert!(lists_our_ca(&format!("{others}{ours}")));
        assert!(!lists_our_ca(""));
    }

    /// Same name as the CA that may well be trusted on this machine.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_new_ca_is_not_trusted_just_for_its_name() {
        let dir = tempfile::tempdir().unwrap();
        let cert = dir.path().join("ca.crt");
        std::fs::write(&cert, tls::ca::generate_ca().unwrap().cert.pem()).unwrap();

        assert_eq!(ca_is_trusted(&cert), Some(false));
    }
}
