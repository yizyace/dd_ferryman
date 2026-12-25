use std::process::ExitCode;

use anyhow::Result;

use super::status;
use crate::service::Service;
use crate::setup;

/// Also the way to switch to a newly installed version, so it always restarts.
pub fn run() -> Result<ExitCode> {
    setup::require()?;

    let service = Service::current()?;
    service.enable()?;
    service.stop()?;
    service.start()?;

    status::run()
}
