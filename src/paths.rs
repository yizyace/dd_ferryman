use std::fs::OpenOptions;
use std::io::{ErrorKind, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};

use crate::privilege::User;

pub(crate) fn data_dir() -> Result<PathBuf> {
    let home = dirs::home_dir().context("could not determine home directory")?;
    Ok(home.join(".dd-ferryman"))
}

pub fn ca_dir() -> Result<PathBuf> {
    Ok(data_dir()?.join("ca"))
}

pub fn ca_cert_path() -> Result<PathBuf> {
    Ok(ca_dir()?.join("ca.crt"))
}

pub fn ca_key_path() -> Result<PathBuf> {
    Ok(ca_dir()?.join("ca.key"))
}

pub fn apps_dir() -> Result<PathBuf> {
    Ok(data_dir()?.join("apps"))
}

pub fn log_path() -> Result<PathBuf> {
    Ok(data_dir()?.join("ferryman.log"))
}

/// Creates the directories that are missing, for `setup`, which runs as root.
pub fn ensure_dirs() -> Result<()> {
    create_dirs(&[data_dir()?, ca_dir()?, apps_dir()?])
}

fn create_dirs(dirs: &[PathBuf]) -> Result<()> {
    for dir in dirs {
        if !is_real_dir(dir)? {
            std::fs::create_dir(dir)
                .with_context(|| format!("failed to create directory: {}", dir.display()))?;
        }
    }
    Ok(())
}

/// Puts a new file in the place of whatever is there. Writing to what is there
/// would follow a symlink, and setup runs as root.
pub fn create_file(path: &Path, mode: u32, contents: &str) -> Result<()> {
    match std::fs::remove_file(path) {
        Err(e) if e.kind() != ErrorKind::NotFound => Err(e),
        _ => OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(mode)
            .open(path)
            .and_then(|mut file| file.write_all(contents.as_bytes())),
    }
    .with_context(|| format!("failed to write {}", path.display()))
}

/// Hands over what `sudo` or an older version created as root, so the daemon
/// and `link` can use it without privileges.
///
/// Never follows symlinks, because this runs as root, and linked apps point to
/// directories that are none of our business.
pub fn give_data_dir_to(user: User) -> Result<()> {
    for dir in [data_dir()?, ca_dir()?, apps_dir()?] {
        give(&dir, user)?;
    }
    Ok(())
}

/// Whether there is a directory. Anything else is an error, above all a symlink,
/// because it could lead root anywhere.
fn is_real_dir(dir: &Path) -> Result<bool> {
    match std::fs::symlink_metadata(dir) {
        Ok(meta) if meta.is_dir() => Ok(true),
        Ok(_) => bail!("{} has to be a real directory", dir.display()),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e).with_context(|| format!("cannot look at {}", dir.display())),
    }
}

fn give(dir: &Path, user: User) -> Result<()> {
    if !is_real_dir(dir)? {
        return Ok(());
    }
    let mut owned = vec![dir.to_owned()];
    for entry in
        std::fs::read_dir(dir).with_context(|| format!("failed to list {}", dir.display()))?
    {
        owned.push(entry?.path());
    }
    for path in owned {
        let meta = std::fs::symlink_metadata(&path)
            .with_context(|| format!("cannot look at {}", path.display()))?;
        if !meta.is_dir() && meta.nlink() > 1 {
            continue; // Also has a name elsewhere, so it is not one of ours.
        }
        std::os::unix::fs::lchown(&path, Some(user.uid), Some(user.gid))
            .with_context(|| format!("failed to change the owner of {}", path.display()))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Giving a file to its owner changes nothing except this.
    fn changed(path: &Path) -> (i64, i64) {
        let meta = std::fs::symlink_metadata(path).unwrap();
        (meta.ctime(), meta.ctime_nsec())
    }

    #[test]
    fn gives_away_links_but_not_what_they_point_to() {
        let me = User {
            uid: rustix::process::getuid().as_raw(),
            gid: rustix::process::getgid().as_raw(),
        };
        let dir = tempfile::tempdir().unwrap();
        let (apps, project) = (dir.path().join("apps"), dir.path().join("project"));
        std::fs::create_dir(&apps).unwrap();
        std::fs::create_dir(&project).unwrap();
        std::os::unix::fs::symlink(&project, apps.join("myapp")).unwrap();
        let (link_before, project_before) = (changed(&apps.join("myapp")), changed(&project));
        std::thread::sleep(std::time::Duration::from_millis(10));

        give(&apps, me).unwrap();

        assert_ne!(changed(&apps.join("myapp")), link_before);
        assert_eq!(changed(&project), project_before);

        std::os::unix::fs::symlink(&project, dir.path().join("elsewhere")).unwrap();
        assert!(give(&dir.path().join("elsewhere"), me).is_err());
        assert_eq!(changed(&project), project_before);

        assert!(give(&dir.path().join("missing"), me).is_ok());
    }

    /// macOS lets everybody make one for any file, also for those of root.
    #[test]
    fn a_second_name_of_a_file_elsewhere_is_not_given_away() {
        let me = User {
            uid: rustix::process::getuid().as_raw(),
            gid: rustix::process::getgid().as_raw(),
        };
        let dir = tempfile::tempdir().unwrap();
        let (apps, elsewhere) = (dir.path().join("apps"), dir.path().join("elsewhere"));
        std::fs::create_dir(&apps).unwrap();
        std::fs::write(&elsewhere, "").unwrap();
        std::fs::hard_link(&elsewhere, apps.join("myapp")).unwrap();
        let before = changed(&elsewhere);
        std::thread::sleep(std::time::Duration::from_millis(10));

        give(&apps, me).unwrap();

        assert_eq!(changed(&elsewhere), before);
    }

    #[test]
    fn nothing_is_created_behind_a_link() {
        let dir = tempfile::tempdir().unwrap();
        let (data, elsewhere) = (dir.path().join("data"), dir.path().join("elsewhere"));
        std::fs::create_dir(&elsewhere).unwrap();
        std::os::unix::fs::symlink(&elsewhere, &data).unwrap();

        assert!(create_dirs(&[data.clone(), data.join("ca")]).is_err());
        assert!(!elsewhere.join("ca").exists());

        std::fs::remove_file(&data).unwrap();
        for _ in 0..2 {
            create_dirs(&[data.clone(), data.join("ca")]).unwrap();
        }
        assert!(data.join("ca").is_dir());
    }

    #[test]
    fn data_dir_is_under_home() {
        let dir = data_dir().unwrap();
        assert!(dir.ends_with(".dd-ferryman"));
    }

    #[test]
    fn ca_paths_are_under_ca_dir() {
        let ca = ca_dir().unwrap();
        let cert = ca_cert_path().unwrap();
        let key = ca_key_path().unwrap();
        assert!(cert.starts_with(&ca));
        assert!(key.starts_with(&ca));
    }
}
