//! PXE netboot support: serves per-MAC UKIs assembled from the netboot
//! section of images in the registry, and the images' disks, which the
//! netbooted machines have their root filesystems on.

pub mod nvme;
pub mod targets;
pub mod tftp;
pub mod uki;

use crate::storage::Storage;
use anyhow::{Context, Result};
use goldboot_image::{ImageArch, ImageHandle, mac::MacAddress};
use targets::{Target, Targets};
use std::{
    collections::HashMap,
    fs,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket},
    path::PathBuf,
    sync::Arc,
};
use tracing::info;

/// A systemd-boot EFI stub loaded at startup.
pub struct Stub {
    pub path: PathBuf,
    pub bytes: Vec<u8>,
}

/// Why a UKI could not be produced for a MAC address.
#[derive(Debug)]
pub enum PxeError {
    /// No image is for this machine.
    NoImage(MacAddress),
    /// No EFI stub was configured for the image's architecture.
    NoStub(ImageArch),
    Internal(anyhow::Error),
}

impl std::fmt::Display for PxeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PxeError::NoImage(mac) => write!(f, "no image has a `netboot` option for {mac}"),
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
    pub stubs: HashMap<ImageArch, Stub>,
    root_address: RootAddress,
}

/// Where netbooted machines connect to for their root filesystem.
#[derive(Debug, Clone, Copy)]
pub enum RootAddress {
    Fixed(SocketAddr),
    /// This port of whichever of the host's addresses a machine reaches it at.
    Port(u16),
}

impl RootAddress {
    fn for_client(self, client: IpAddr) -> Result<SocketAddr> {
        match self {
            RootAddress::Fixed(address) => Ok(address),
            RootAddress::Port(port) => {
                // Connecting a UDP socket sends nothing, but selects the
                // address that packets to the client come from
                let client = client.to_canonical();
                let any: IpAddr = match client {
                    IpAddr::V4(_) => Ipv4Addr::UNSPECIFIED.into(),
                    IpAddr::V6(_) => Ipv6Addr::UNSPECIFIED.into(),
                };
                let socket = UdpSocket::bind((any, 0))?;
                socket
                    .connect((client, port))
                    .with_context(|| format!("no route to {client}"))?;
                Ok(SocketAddr::new(socket.local_addr()?.ip(), port))
            }
        }
    }
}

impl PxeState {
    pub fn new(
        storage: Arc<Storage>,
        stub_paths: Vec<(ImageArch, PathBuf)>,
        root_address: RootAddress,
    ) -> Result<Self> {
        let mut stubs = HashMap::new();
        for (arch, path) in stub_paths {
            let bytes = fs::read(&path)
                .with_context(|| format!("read EFI stub {}", path.display()))?;
            info!(arch = ?arch, path = %path.display(), size = bytes.len(), "Loaded EFI stub");
            stubs.insert(arch, Stub { path, bytes });
        }

        Ok(Self {
            storage,
            stubs,
            root_address,
        })
    }

    /// The image that a machine netboots.
    pub fn target(&self, mac: MacAddress) -> Result<Target, PxeError> {
        let targets = Targets::scan(&self.storage)?;
        targets.find(mac).cloned().ok_or(PxeError::NoImage(mac))
    }

    /// Assemble the UKI for the machine with the given MAC address, requested
    /// by `client`. Blocking — call from `spawn_blocking`.
    ///
    /// It takes about as long as reading it from a cache would, and every
    /// machine's is different, so it's done again for each request.
    pub fn uki_for_mac(&self, mac: MacAddress, client: IpAddr) -> Result<Vec<u8>, PxeError> {
        let Target { name, tag, .. } = self.target(mac)?;
        let image_ref = format!("{name}:{tag}");
        let handle = ImageHandle::open(self.storage.image_path(&name, &tag)?)
            .with_context(|| format!("open image {image_ref}"))?;

        let arch = handle.primary_header.arch;
        let stub = self.stubs.get(&arch).ok_or(PxeError::NoStub(arch))?;

        let assets = handle
            .read_netboot()?
            .with_context(|| format!("image {image_ref} has no readable netboot payload"))?;
        // Read by the init in the image's netboot initrd
        let root = self.root_address.for_client(client)?;
        let cmdline = format!(
            "{} goldboot.root={root}/{} goldboot.mac={mac}",
            assets.cmdline, handle.id
        );
        let osrel = os_release(&name, &tag);

        info!(%mac, image = %image_ref, %cmdline, "Assembling UKI");
        uki::assemble_uki(
            &stub.bytes,
            &uki::UkiSections {
                osrel: osrel.as_bytes(),
                cmdline: cmdline.as_bytes(),
                initrd: &assets.initrd,
                linux: &assets.kernel,
            },
        )
        .map_err(PxeError::Internal)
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
