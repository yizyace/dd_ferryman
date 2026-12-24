use std::io::IsTerminal;
use std::process::ExitCode;

use anyhow::{Result, bail};
use clap::Parser;
use tokio::runtime::Runtime;

use dd_ferryman::cli::{Cli, Commands};
use dd_ferryman::{commands, paths, privilege, setup};

fn setup_logging() {
    use tracing_subscriber::EnvFilter;

    let filter =
        EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("dd_ferryman=info"));
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_ansi(std::io::stdout().is_terminal())
        .init();
}

fn main() -> Result<ExitCode> {
    let command = Cli::parse().command;

    if privilege::is_root() {
        return run_as_root(&command);
    }

    match command {
        Commands::Start { foreground: true } => {
            setup_logging();
            let runtime = Runtime::new()?;
            let result = runtime.block_on(commands::start::run_foreground());
            // Anything else would wait for files that nobody lets it read.
            runtime.shutdown_background();
            result?;
        }
        Commands::Start { foreground: false } => return commands::start::run(),
        Commands::Stop => commands::stop::run()?,
        Commands::Status => return commands::status::run(),
        Commands::Install => return commands::install::run(),
        Commands::Uninstall => bail!(
            "uninstall removes a certificate macOS trusts and a file in /etc, which needs root\n\
             Run: sudo dd-ferryman uninstall"
        ),
        Commands::Link { name, port, path } => {
            commands::link::run(name.as_deref(), port, path.as_deref())?;
        }
        Commands::Unlink { name } => commands::unlink::run(&name)?,
    }

    Ok(ExitCode::SUCCESS)
}

/// Does the part that needs root, if any, then carries on as the real user.
/// That way no command can leave a daemon or files behind that belong to root.
fn run_as_root(command: &Commands) -> Result<ExitCode> {
    let user = privilege::real_user()?;
    match command {
        Commands::Uninstall => {
            commands::uninstall::run(user)?;
            return Ok(ExitCode::SUCCESS);
        }
        Commands::Install | Commands::Start { foreground: false } => setup::run_as_root(user)?,
        // The service installed by 0.1.x starts the daemon as root.
        Commands::Start { foreground: true } => paths::give_data_dir_to(user)?,
        _ => {}
    }
    Err(user.rerun())
}
