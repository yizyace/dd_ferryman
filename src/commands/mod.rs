pub mod install;
pub mod link;
pub mod start;
pub mod status;
pub mod stop;
pub mod uninstall;
pub mod unlink;

pub(crate) const LAUNCHD_LABEL: &str = "com.dd-ferryman";
pub(crate) const PLIST_PATH: &str = "/Library/LaunchDaemons/com.dd-ferryman.plist";
