use rand::RngExt;

pub mod boot;
#[cfg(any(feature = "uki", test))]
pub mod boot_scan;
#[cfg(feature = "cli")]
pub mod cli;
pub mod config;
pub mod fs;
pub mod gpt;
#[cfg(feature = "ui")]
pub mod gui;
pub mod registry;
#[cfg(any(feature = "cli", feature = "ui"))]
pub mod sudo;

/// Returns whether a buffer of `size` bytes can fit in available memory (with a 2% safety buffer).
#[cfg(any(feature = "cli", feature = "ui"))]
pub fn can_preload(size: u64) -> bool {
    let Ok(mut sys) = sysinfo::System::new() else {
        return false;
    };
    sys.refresh_memory();
    let avail = sys.available_memory();
    avail > 0 && size <= avail * 98 / 100
}

/// Generate a random password
pub fn random_password() -> String {
    // TODO check for a dictionary to generate something memorable

    // Fallback to random letters and numbers
    rand::rng()
        .sample_iter(&rand::distr::Alphanumeric)
        .take(12)
        .map(char::from)
        .collect()
}
