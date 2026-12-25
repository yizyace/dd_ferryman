use anyhow::Result;

use crate::service::Service;

pub fn run() -> Result<()> {
    let service = Service::current()?;
    if !service.stop()? {
        println!("dd-ferryman is not running");
        return Ok(());
    }

    println!("dd-ferryman stopped");
    if service.starts_at_login() {
        println!(
            "It starts again when you next log in, or now with: dd-ferryman start\n\
             To remove it for good: sudo dd-ferryman uninstall"
        );
    }
    Ok(())
}
