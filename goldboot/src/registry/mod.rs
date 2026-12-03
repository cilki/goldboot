pub mod client;
pub mod protocol;

pub use client::{Client, DEFAULT_REGISTRY, registry_root};

// Re-export so callers needn't depend on goldboot_image directly.
pub use goldboot_image::{ImageRef, host_without_scheme};
