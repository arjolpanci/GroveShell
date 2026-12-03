//! `groveshell-settings`: the tray-resident launcher/settings app. Spawns
//! and supervises `groveshell-watchdog`, `groveshell-host`, and
//! `groveshell-ui`; shows their health; offers a one-click Explorer-restore
//! toggle; hosts the dock/top-bar/overview/input settings window.

// Release builds have no console: launched from Explorer or a shortcut,
// a console-subsystem exe drags a cmd window along for its whole life.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

#[cfg(windows)]
mod imp;

#[cfg(windows)]
fn main() -> groveshell_common::Result<()> {
    imp::run()
}

#[cfg(not(windows))]
fn main() {
    eprintln!("groveshell-settings is Windows-only.");
    std::process::exit(1);
}
