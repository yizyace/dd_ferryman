use std::path::PathBuf;

use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(
    name = "dd-ferryman",
    version,
    about = "Local DNS + HTTPS for .test domains",
    long_about = "dd-ferryman runs a local DNS and HTTPS server so that .test domains \
                  resolve and serve trusted TLS on your Mac — no /etc/hosts editing, \
                  no self-signed cert warnings."
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Commands,
}

#[derive(Subcommand)]
pub enum Commands {
    /// Make sure the DNS and HTTPS servers are running
    #[command(
        long_about = "Make sure the DNS and HTTPS servers are running in the background.\n\n\
                      Works without sudo and never asks for a password. Succeeds at once if \
                      they are already running, and otherwise returns when they answer.\n\n\
                      From then on they start when you log in and restart after a crash."
    )]
    Start {
        /// Run in foreground, with the log in your terminal
        #[arg(long)]
        foreground: bool,
    },
    /// Stop the running servers and free all ports
    #[command(long_about = "Stop the running servers and free all ports.\n\n\
                      Works without sudo. They stay off until you run `dd-ferryman start` \
                      or log in again.")]
    Stop,
    /// Check if servers are running and healthy
    #[command(long_about = "Check if servers are running and healthy.\n\n\
                      Works without sudo and changes nothing. Asks the servers themselves, \
                      so the answer is never out of date.\n\n\
                      Exits with 0 if they are running and with 1 if not.")]
    Status,
    /// Set up this Mac, or switch to a newly installed version
    #[command(
        long_about = "Set up this Mac, or switch to a newly installed version.\n\n\
                      The first time, run it with sudo. It creates a local certificate \
                      authority, has macOS trust it, and writes /etc/resolver/test. Then it \
                      starts the servers as your own user, through a launchd service.\n\n\
                      After an upgrade, run it again to restart the servers with the new \
                      version. That does not need sudo, except when upgrading from 0.1."
    )]
    Install,
    /// Remove dd-ferryman from this Mac
    #[command(long_about = "Remove dd-ferryman from this Mac.\n\n\
                      Stops the servers and removes the launchd service, /etc/resolver/test, \
                      the trust in the certificate authority, and ~/.dd-ferryman with the \
                      certificate authority and all linked apps. An untrusted copy of its \
                      certificate stays in the system keychain.\n\n\
                      Requires sudo. macOS may also ask for your password in a window.")]
    Uninstall,
    /// Register an app for proxying on a .test domain
    #[command(long_about = "Register an app for proxying on a .test domain.\n\n\
                      With no flags, creates a symlink from the apps directory to the \
                      current (or specified) path. The app must contain a .dd-ferryman \
                      file with the port number.\n\n\
                      With --port, writes a plain-text port file directly (no symlink). \
                      The name defaults to the directory basename, or can be set with --name.")]
    Link {
        /// Name for the .test domain (defaults to directory basename)
        #[arg(long)]
        name: Option<String>,
        /// Write a port file instead of creating a symlink
        #[arg(long)]
        port: Option<u16>,
        /// Path to the app directory (defaults to current directory)
        path: Option<PathBuf>,
    },
    /// Remove an app registration
    #[command(long_about = "Remove an app registration.\n\n\
                      Removes the symlink or port file from the apps directory. \
                      The app itself is not modified.")]
    Unlink {
        /// Name of the .test domain to remove
        name: String,
    },
}

#[cfg(test)]
mod tests {
    use clap::CommandFactory;

    use super::*;

    #[test]
    fn help_contains_key_phrases() {
        let mut buf = Vec::new();
        Cli::command().write_long_help(&mut buf).unwrap();
        let help = String::from_utf8(buf).unwrap();

        assert!(help.contains(".test domains"));
        assert!(help.contains("start"));
        assert!(help.contains("stop"));
        assert!(help.contains("status"));
        assert!(help.contains("install"));
        assert!(help.contains("uninstall"));
        assert!(help.contains("link"));
        assert!(help.contains("unlink"));
    }

    fn help_for(command: &str) -> String {
        let mut cli = Cli::command();
        let command = cli.find_subcommand_mut(command).unwrap();
        command.render_long_help().to_string()
    }

    /// `start` used to say "Requires sudo". Agents read that, asked for a
    /// password, and got stuck when nobody was around.
    #[test]
    fn everyday_commands_do_not_send_anyone_to_sudo() {
        for command in ["start", "stop", "status"] {
            let help = help_for(command);
            assert!(help.contains("without sudo"), "{help}");
            assert!(!help.to_lowercase().contains("requires sudo"), "{help}");
        }
    }

    #[test]
    fn status_help_explains_its_exit_code() {
        assert!(help_for("status").contains("Exits with 0"));
    }

    #[test]
    fn install_and_uninstall_help_say_when_to_use_sudo() {
        assert!(help_for("install").contains("The first time, run it with sudo"));
        assert!(help_for("uninstall").contains("Requires sudo"));
    }

    #[test]
    fn uninstall_help_warns_that_links_are_deleted() {
        assert!(help_for("uninstall").contains("all linked apps"));
    }

    #[test]
    fn start_help_mentions_background() {
        let help = help_for("start");

        assert!(help.contains("background"));
        assert!(help.contains("--foreground"));
    }

    #[test]
    fn link_help_mentions_symlink() {
        let help = help_for("link");

        assert!(help.contains("symlink"));
        assert!(help.contains("--port"));
        assert!(help.contains("--name"));
    }

    #[test]
    fn unlink_help_mentions_remove() {
        assert!(help_for("unlink").contains("Remove"));
    }
}
