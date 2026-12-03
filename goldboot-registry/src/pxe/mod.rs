//! PXE netboot support: serves per-MAC UKIs assembled from the netboot
//! section of images in the registry.

pub mod mapping;
pub mod tftp;
pub mod uki;

use crate::storage::Storage;
use anyhow::{Context, Result};
use goldboot_image::{HeaderEncryptionType, ImageArch, ImageHandle};
use mapping::MappingStore;
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    fs,
    path::{Path, PathBuf},
    sync::Arc,
};
use tracing::{debug, info};

/// A systemd-boot EFI stub loaded at startup.
pub struct Stub {
    pub path: PathBuf,
    pub bytes: Vec<u8>,
    /// SHA256 of the stub bytes, hex-encoded; part of the UKI cache key.
    pub sha256: String,
}

/// Why a UKI could not be produced for a MAC address.
#[derive(Debug)]
pub enum PxeError {
    /// No mapping exists for this MAC.
    NoMapping(String),
    /// The mapped image is not in the registry.
    ImageNotFound(String),
    /// The mapped image is encrypted.
    Encrypted(String),
    /// The mapped image has no netboot section.
    NoNetboot(String),
    /// No EFI stub was configured for the image's architecture.
    NoStub(ImageArch),
    Internal(anyhow::Error),
}

impl std::fmt::Display for PxeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PxeError::NoMapping(mac) => write!(f, "no PXE mapping for MAC {mac}"),
            PxeError::ImageNotFound(image) => write!(f, "image {image} not found"),
            PxeError::Encrypted(image) => write!(
                f,
                "image {image} is encrypted; only unencrypted images can be netbooted"
            ),
            PxeError::NoNetboot(image) => write!(
                f,
                "image {image} has no netboot payload; rebuild it with `netboot: true`"
            ),
            PxeError::NoStub(arch) => write!(
                f,
                "no EFI stub configured for {arch:?}; pass --pxe-stub for this architecture"
            ),
            PxeError::Internal(e) => write!(f, "{e:#}"),
        }
    }
}

impl From<anyhow::Error> for PxeError {
    fn from(e: anyhow::Error) -> Self {
        PxeError::Internal(e)
    }
}

/// Shared state for the TFTP server and the `/v1/pxe` HTTP API.
pub struct PxeState {
    pub storage: Arc<Storage>,
    pub mappings: MappingStore,
    pub stubs: HashMap<ImageArch, Stub>,
    cache_dir: PathBuf,
}

impl PxeState {
    pub fn new(
        storage: Arc<Storage>,
        data_dir: &Path,
        stub_paths: Vec<(ImageArch, PathBuf)>,
    ) -> Result<Self> {
        let mut stubs = HashMap::new();
        for (arch, path) in stub_paths {
            let bytes = fs::read(&path)
                .with_context(|| format!("read EFI stub {}", path.display()))?;
            let sha256 = hex::encode(Sha256::digest(&bytes));
            info!(arch = ?arch, path = %path.display(), size = bytes.len(), "Loaded EFI stub");
            stubs.insert(
                arch,
                Stub {
                    path,
                    bytes,
                    sha256,
                },
            );
        }

        let cache_dir = data_dir.join(".pxe").join("cache");
        fs::create_dir_all(&cache_dir)
            .with_context(|| format!("create UKI cache dir {}", cache_dir.display()))?;

        Ok(Self {
            storage,
            mappings: MappingStore::load(data_dir)?,
            stubs,
            cache_dir,
        })
    }

    /// Produce the UKI for a (normalized) MAC address, assembling and
    /// caching it on first use. Blocking — call from `spawn_blocking`.
    ///
    /// The cache is content-addressed over (image content, effective
    /// cmdline override, stub), so re-pushed images and edited mappings
    /// naturally miss the old entries; stale cache files are inert and
    /// deleting the cache directory is always safe.
    pub fn uki_for_mac(&self, mac: &str) -> Result<Arc<Vec<u8>>, PxeError> {
        let entry = self
            .mappings
            .get(mac)
            .ok_or_else(|| PxeError::NoMapping(mac.to_string()))?;
        let image_ref = format!("{}:{}", entry.name, entry.tag);

        let path = self
            .storage
            .image_path(&entry.name, &entry.tag)
            .map_err(PxeError::Internal)?;
        if !path.is_file() {
            return Err(PxeError::ImageNotFound(image_ref));
        }
        let handle = ImageHandle::open(&path)
            .with_context(|| format!("open image {image_ref}"))
            .map_err(PxeError::Internal)?;
        if handle.primary_header.encryption_type != HeaderEncryptionType::None {
            return Err(PxeError::Encrypted(image_ref));
        }

        let arch = handle.primary_header.arch;
        let stub = self.stubs.get(&arch).ok_or(PxeError::NoStub(arch))?;

        let cache_key = {
            let mut hasher = Sha256::new();
            hasher.update(handle.primary_header.content_id);
            hasher.update([0]);
            hasher.update(entry.cmdline.as_deref().unwrap_or(""));
            hasher.update([0]);
            hasher.update(&stub.sha256);
            hasher.update([0]);
            hasher.update(b"v1");
            hex::encode(hasher.finalize())
        };
        let cache_path = self.cache_dir.join(format!("{cache_key}.efi"));
        if let Ok(bytes) = fs::read(&cache_path) {
            debug!(mac, image = %image_ref, "Serving cached UKI");
            return Ok(Arc::new(bytes));
        }

        let assets = handle
            .read_netboot()
            .map_err(PxeError::Internal)?
            .ok_or_else(|| PxeError::NoNetboot(image_ref.clone()))?;
        let cmdline = entry.cmdline.as_deref().unwrap_or(&assets.cmdline);
        let osrel = os_release(&entry.name, &entry.tag);

        info!(mac, image = %image_ref, %cmdline, "Assembling UKI");
        let uki = uki::assemble_uki(
            &stub.bytes,
            &uki::UkiSections {
                osrel: osrel.as_bytes(),
                cmdline: cmdline.as_bytes(),
                initrd: &assets.initrd,
                linux: &assets.kernel,
            },
        )
        .map_err(PxeError::Internal)?;

        // Cache atomically; serving proceeds even if caching fails.
        let tmp = cache_path.with_extension("efi.partial");
        if fs::write(&tmp, &uki).and_then(|_| fs::rename(&tmp, &cache_path)).is_err() {
            debug!(path = %cache_path.display(), "Failed to cache UKI");
        }

        Ok(Arc::new(uki))
    }
}

/// Synthesize an os-release for the `.osrel` section. The image's real
/// os-release lives on its root filesystem, which the registry never
/// parses; this is only used by boot menus to label the entry.
fn os_release(name: &str, tag: &str) -> String {
    format!(
        "NAME=\"{name}\"\nID={name}\nVERSION_ID=\"{tag}\"\nPRETTY_NAME=\"{name}:{tag} (goldboot)\"\n"
    )
}
