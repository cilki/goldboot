use rand::RngExt;

use std::net::TcpListener;

pub mod boot;
#[cfg(any(feature = "build", feature = "uki"))]
pub mod boot_scan;
#[cfg(feature = "build")]
pub mod builder;
#[cfg(feature = "cli")]
pub mod cli;
pub mod fs;
pub mod gpt;
#[cfg(feature = "gui")]
pub mod gui;
pub mod library;
pub mod registry;

/// Find a random open TCP port in the given range.
pub fn find_open_port(lower: u16, upper: u16) -> u16 {
    loop {
        let port = rand::rng().random_range(lower..upper);
        match TcpListener::bind(format!("0.0.0.0:{port}")) {
            Ok(_) => break port,
            Err(_) => continue,
        }
    }
}

/// Returns whether a buffer of `size` bytes can fit in available memory (with a 2% safety buffer).
#[cfg(any(feature = "cli", feature = "gui"))]
pub fn can_preload(size: u64) -> bool {
    let mut sys = sysinfo::System::new();
    sys.refresh_memory();
    let avail = sys.available_memory();
    avail > 0 && size <= avail * 98 / 100
}
