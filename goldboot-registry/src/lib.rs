//! Library surface of the registry server, so integration tests can drive
//! the same code the binary runs.

pub mod api;
pub mod builder;
pub mod builds;
pub mod cmd;
pub mod cpu;
pub mod display;
pub mod isos;
pub mod pxe;
pub mod storage;
pub mod vms;
