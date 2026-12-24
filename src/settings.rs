//! Addresses, paths and names that exist once per Mac.
//!
//! Tests override them through the environment, because a temporary HOME does
//! not isolate any of them. They are not meant for everyday use.

use std::net::SocketAddr;

use anyhow::{Context, Result};

pub struct Setting {
    env: &'static str,
    default: &'static str,
}

pub const DNS_ADDR: Setting = Setting {
    env: "DD_FERRYMAN_DNS_ADDR",
    default: "127.0.0.1:9253",
};

/// Has to stay on `0.0.0.0`: macOS lets ordinary users bind ports below 1024
/// on the wildcard address only.
pub const HTTPS_ADDR: Setting = Setting {
    env: "DD_FERRYMAN_HTTPS_ADDR",
    default: "0.0.0.0:443",
};

pub const RESOLVER_PATH: Setting = Setting {
    env: "DD_FERRYMAN_RESOLVER_PATH",
    default: "/etc/resolver/test",
};

pub const SERVICE_LABEL: Setting = Setting {
    env: "DD_FERRYMAN_SERVICE_LABEL",
    default: "com.dd-ferryman",
};

/// The service 0.1.x installed, which runs the daemon as root.
pub const OLD_SERVICE: Setting = Setting {
    env: "DD_FERRYMAN_OLD_SERVICE",
    default: "/Library/LaunchDaemons/com.dd-ferryman.plist",
};

/// Overrides the daemon needs to be started with to end up on the same ports.
pub fn daemon_overrides() -> Vec<(&'static str, String)> {
    [DNS_ADDR, HTTPS_ADDR]
        .iter()
        .filter_map(|setting| Some((setting.env, std::env::var(setting.env).ok()?)))
        .collect()
}

impl Setting {
    pub fn get(&self) -> String {
        std::env::var(self.env).unwrap_or_else(|_| self.default.to_owned())
    }

    pub fn addr(&self) -> Result<SocketAddr> {
        let value = self.get();
        value
            .parse()
            .with_context(|| format!("invalid address in {}: {value}", self.env))
    }
}
