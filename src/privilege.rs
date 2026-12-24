//! Only one-time setup and removal need root. Everything else runs as the
//! person at the keyboard, even when it is typed after `sudo`.

use std::os::unix::fs::MetadataExt;
use std::os::unix::process::CommandExt;
use std::process::Command;

use anyhow::{Context, Result, bail};

#[derive(Clone, Copy, Debug)]
pub struct User {
    pub uid: u32,
    pub gid: u32,
}

pub fn is_root() -> bool {
    rustix::process::geteuid().is_root()
}

/// The person behind `sudo`, which on macOS leaves HOME pointing at their home.
pub fn real_user() -> Result<User> {
    let home = dirs::home_dir().context("could not determine home directory")?;
    let owner = std::fs::metadata(&home)
        .with_context(|| format!("failed to look up the owner of {}", home.display()))?;
    if owner.uid() == 0 {
        bail!(
            "cannot tell which user to run dd-ferryman for: HOME is {}, which belongs to root\n\
             Run it from your own account, without `sudo -H` or `sudo -i`",
            home.display()
        );
    }
    Ok(User {
        uid: owner.uid(),
        gid: owner.gid(),
    })
}

impl User {
    /// Replaces this process with the same command line, run as this user.
    /// Returns only when that fails.
    pub fn rerun(self) -> anyhow::Error {
        let exe = match std::env::current_exe() {
            Ok(exe) => exe,
            Err(e) => return e.into(),
        };
        let error = Command::new(exe)
            .args(std::env::args_os().skip(1))
            .uid(self.uid)
            .gid(self.gid)
            .exec();
        anyhow::Error::new(error).context("failed to switch from root to your user")
    }
}
