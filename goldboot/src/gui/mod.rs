//! The UI shared by the desktop GUI and UKI mode: the images of a registry
//! (and any on this machine), deploying them, and trying them out in test
//! VMs on the registry. The UI itself is in `ui/`.

mod app;
mod block_grid;
mod console;
mod display;
mod format;
mod labels;
pub mod state;
#[cfg(feature = "debug-shell")]
mod terminal;

#[cfg(feature = "uki")]
pub use app::reboot;
use std::process::ExitCode;

slint::include_modules!();

pub struct Options {
    /// Take the whole screen
    pub fullscreen: bool,
    /// The registry to show; the user is asked for another when it can't be
    /// reached
    pub registry: String,
    /// HTTP Basic Auth credentials for the registry
    pub auth: Option<(String, String)>,
}

pub fn run_gui(options: Options) -> ExitCode {
    tracing::debug!("Starting the UI");
    app::run(options)
}
