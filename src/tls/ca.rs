use std::fs;
use std::io::{ErrorKind, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

use anyhow::{Context, Result, bail};
use rcgen::{BasicConstraints, CertificateParams, DnType, IsCa, KeyPair, KeyUsagePurpose};

use crate::paths;

pub const NAME: &str = "dd-ferryman Local CA";

pub struct CaBundle {
    pub cert: rcgen::Certificate,
    pub key_pair: KeyPair,
}

fn ca_params() -> CertificateParams {
    let mut params = CertificateParams::default();
    params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    params.distinguished_name.push(DnType::CommonName, NAME);
    params
        .distinguished_name
        .push(DnType::OrganizationName, "dd-ferryman");

    params.not_before = rcgen::date_time_ymd(2024, 1, 1);
    params.not_after = rcgen::date_time_ymd(2034, 1, 1);

    params.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];

    params
}

pub fn ca_exists() -> Result<bool> {
    ca_exists_in(&paths::ca_dir()?)
}

pub fn generate_ca() -> Result<CaBundle> {
    let params = ca_params();
    let key_pair = KeyPair::generate()?;
    let cert = params.self_signed(&key_pair)?;
    Ok(CaBundle { cert, key_pair })
}

/// Only for setup, which has macOS trust it as well.
pub fn create_ca() -> Result<()> {
    save_ca_to(&generate_ca()?, &paths::ca_dir()?)
}

pub fn load_ca() -> Result<CaBundle> {
    let dir = paths::ca_dir()?;
    if !ca_exists_in(&dir)? {
        bail!(
            "there is no certificate authority in {}\n\
             Create one with: sudo dd-ferryman install",
            dir.display()
        );
    }
    load_ca_from(&dir)
}

/// Fails when it is not allowed to look, which must not be taken for a no.
fn ca_exists_in(dir: &Path) -> Result<bool> {
    for file in ["ca.crt", "ca.key"] {
        let path = dir.join(file);
        let exists = path.try_exists();
        if !exists.with_context(|| format!("cannot look for {}", path.display()))? {
            return Ok(false);
        }
    }
    Ok(true)
}

fn save_ca_to(bundle: &CaBundle, dir: &Path) -> Result<()> {
    fs::create_dir_all(dir).context("failed to create CA directory")?;
    create_file(&dir.join("ca.crt"), 0o644, &bundle.cert.pem())?;
    create_file(&dir.join("ca.key"), 0o600, &bundle.key_pair.serialize_pem())
}

/// Puts a new file in the place of whatever is there. Writing to what is there
/// would follow a symlink, and setup runs as root.
fn create_file(path: &Path, mode: u32, contents: &str) -> Result<()> {
    match fs::remove_file(path) {
        Err(e) if e.kind() != ErrorKind::NotFound => Err(e),
        _ => fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(mode)
            .open(path)
            .and_then(|mut file| file.write_all(contents.as_bytes())),
    }
    .with_context(|| format!("failed to write {}", path.display()))
}

fn load_ca_from(dir: &Path) -> Result<CaBundle> {
    let key_pem = fs::read_to_string(dir.join("ca.key")).context("failed to read CA key")?;
    let key_pair = KeyPair::from_pem(&key_pem).context("failed to parse CA key")?;

    // Recreate the CA Certificate object for signing leaf certs.
    // The params must match the original CA so the Issuer DN in leaf certs
    // matches the Subject DN of the trusted CA certificate.
    let params = ca_params();
    let cert = params.self_signed(&key_pair)?;

    Ok(CaBundle { cert, key_pair })
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::MetadataExt;

    use tempfile::TempDir;

    use super::*;
    use crate::tls::cert::generate_leaf_cert;

    #[test]
    fn generates_valid_ca() {
        let bundle = generate_ca().unwrap();
        assert!(bundle.cert.pem().contains("BEGIN CERTIFICATE"));
        assert!(
            bundle
                .key_pair
                .serialize_pem()
                .contains("BEGIN PRIVATE KEY")
        );
    }

    #[test]
    fn save_load_round_trip() {
        let dir = TempDir::new().unwrap();
        let bundle = generate_ca().unwrap();
        save_ca_to(&bundle, dir.path()).unwrap();

        let loaded = load_ca_from(dir.path()).unwrap();
        let (cert, _key) = generate_leaf_cert("round-trip.test", &loaded).unwrap();
        assert!(cert.pem().contains("BEGIN CERTIFICATE"));
    }

    #[test]
    fn ca_exists_neither_file() {
        let dir = TempDir::new().unwrap();
        assert!(!ca_exists_in(dir.path()).unwrap());
    }

    #[test]
    fn ca_exists_cert_only() {
        let dir = TempDir::new().unwrap();
        fs::write(dir.path().join("ca.crt"), "cert-data").unwrap();
        assert!(!ca_exists_in(dir.path()).unwrap());
    }

    #[test]
    fn ca_exists_key_only() {
        let dir = TempDir::new().unwrap();
        fs::write(dir.path().join("ca.key"), "key-data").unwrap();
        assert!(!ca_exists_in(dir.path()).unwrap());
    }

    #[test]
    fn ca_exists_both_files() {
        let dir = TempDir::new().unwrap();
        let bundle = generate_ca().unwrap();
        save_ca_to(&bundle, dir.path()).unwrap();
        assert!(ca_exists_in(dir.path()).unwrap());
    }

    #[test]
    fn save_ca_creates_directory() {
        let dir = TempDir::new().unwrap();
        let nested = dir.path().join("nested").join("sub");
        let bundle = generate_ca().unwrap();
        save_ca_to(&bundle, &nested).unwrap();
        assert!(nested.join("ca.crt").exists());
        assert!(nested.join("ca.key").exists());
    }

    /// Setup runs as root, and somebody may have put the link there for it.
    #[test]
    fn a_link_in_place_of_a_file_is_replaced_and_not_followed() {
        let dir = TempDir::new().unwrap();
        let elsewhere = dir.path().join("elsewhere");
        fs::write(&elsewhere, "precious").unwrap();
        for file in ["ca.crt", "ca.key"] {
            std::os::unix::fs::symlink(&elsewhere, dir.path().join(file)).unwrap();
        }

        save_ca_to(&generate_ca().unwrap(), dir.path()).unwrap();

        assert_eq!(fs::read_to_string(&elsewhere).unwrap(), "precious");
        assert!(load_ca_from(dir.path()).is_ok());
    }

    #[test]
    fn key_file_permissions() {
        let dir = TempDir::new().unwrap();
        let bundle = generate_ca().unwrap();
        save_ca_to(&bundle, dir.path()).unwrap();
        let mode = fs::metadata(dir.path().join("ca.key")).unwrap().mode();
        assert_eq!(mode & 0o777, 0o600);
    }
}
