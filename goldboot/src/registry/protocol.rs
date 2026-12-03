use goldboot_image::ImageArch;
use serde::{Deserialize, Serialize};

pub const API_VERSION: &str = "v1";
pub const MANIFEST_CONTENT_TYPE: &str = "application/vnd.goldboot.manifest";

// ── Images ──────────────────────────────────────────────────────────────────

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct RegistryImageEntry {
    pub name: String,
    pub tag: String,
    /// Total decompressed size of the image, in bytes.
    pub size: u64,
    /// Size of the stored image file on the registry's disk, in bytes.
    pub file_size: u64,
    pub arch: ImageArch,
    /// Image creation time (Unix seconds).
    pub timestamp: u64,
    /// SHA256 of the underlying `.gb` file, hex-encoded.
    pub id: String,
}

#[derive(Serialize, Deserialize, Debug, Clone, Default)]
pub struct ImageListResponse {
    pub images: Vec<RegistryImageEntry>,
}

// ── Errors ──────────────────────────────────────────────────────────────────

/// JSON body returned on 4xx/5xx responses.
#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct ErrorResponse {
    pub message: String,
}

/// A PXE netboot mapping: which image a machine with the given MAC address
/// boots. Served and managed at `/v1/pxe`.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct PxeMappingEntry {
    /// Normalized MAC address: lowercase, dash-separated
    /// (`aa-bb-cc-dd-ee-ff`).
    pub mac: String,

    /// Image name in the registry.
    pub name: String,

    /// Image tag in the registry.
    pub tag: String,

    /// Overrides the kernel command line stored in the image's netboot
    /// section.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cmdline: Option<String>,
}

#[derive(Serialize, Deserialize, Debug, Clone, Default)]
pub struct PxeMappingListResponse {
    pub mappings: Vec<PxeMappingEntry>,
}

/// `PUT /v1/pxe/{mac}` request body; the MAC comes from the path.
#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct PxeMappingRequest {
    pub name: String,
    pub tag: String,
    #[serde(default)]
    pub cmdline: Option<String>,
}
