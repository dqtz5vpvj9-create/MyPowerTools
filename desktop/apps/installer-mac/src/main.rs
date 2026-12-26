#![forbid(unsafe_code)]

//! Entry point for `MyPowerTools Installer.app` (`mpt-installer-mac`).

use mpt_installer_mac::{InstallerApp, InstallerArgs, window_options};

fn main() -> Result<(), cpui::Error> {
    let args = InstallerArgs::parse(std::env::args().skip(1));
    let app = InstallerApp::new(args);
    cpui::run(window_options(), app)
}
