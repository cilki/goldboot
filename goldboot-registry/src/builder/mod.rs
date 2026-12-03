use self::qemu::{Accel, detect_accel};
use self::session::BuildSession;
use crate::builder::os::OsConfig;

use anyhow::{Result, bail};
use goldboot_image::{
    ElementHeader, ImageArch, ImageConfig, ImageHandle, qcow::Qcow3, validate_ref_segment,
};
use rand::RngExt;
use std::{
    net::TcpListener,
    path::{Path, PathBuf},
    sync::Arc,
    time::SystemTime,
};
use tracing::{info, warn};

pub mod alloy;
pub mod config;
pub mod http;
pub mod netboot;
pub mod options;
pub mod os;
pub mod ovmf;
pub mod prompt;
pub mod qemu;
pub mod serial;
pub mod session;
pub mod sources;
pub mod ssh;
pub mod steps;
pub mod vnc;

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

/// Settings for a single run of a [`Builder`].
pub struct BuildOptions {
    /// Tag written into the image
    pub tag: String,

    /// Delete any cached build state and start fresh
    pub clean: bool,

    /// Disable virtual machine acceleration even when available
    pub no_accel: bool,

    /// OVMF firmware to use instead of the bundled one
    pub ovmf_path: Option<PathBuf>,

    /// goldboot.efi to embed as the chain-loader in multiboot images
    pub goldboot_efi: Option<PathBuf>,

    /// Where to write the finished image
    pub output: PathBuf,
}

/// Machinery that creates Goldboot images from image elements.
pub struct Builder {
    /// Image name (written into `PrimaryHeader.name`).
    pub name: String,

    pub elements: Vec<OsConfig>,

    pub accel: Accel,

    /// The registry's copy of the uploaded context directory containing
    /// goldboot.ron. Pre-steps are free to modify it.
    pub context_dir: PathBuf,

    /// Persistent directory for state kept between builds (working disks and
    /// downloaded install media)
    pub work_dir: PathBuf,

    /// Ephemeral directory for per-run files (SSH keys, FAT images, TPM sockets)
    pub tmp: tempfile::TempDir,

    pub ovmf_path: PathBuf,

    /// Working qcow2 of the element being built
    pub qcow_path: PathBuf,

    pub qcow: Option<Qcow3>,

    /// VNC port for the VM
    pub vnc_port: u16,

    /// State shared with whoever is observing or driving this build
    pub session: Arc<BuildSession>,

    /// End time of the run
    pub end_time: Option<SystemTime>,

    /// Start time of the run
    pub start_time: Option<SystemTime>,
}

impl Builder {
    pub fn new(
        name: String,
        elements: Vec<OsConfig>,
        context_dir: PathBuf,
        work_dir: PathBuf,
        session: Arc<BuildSession>,
    ) -> Self {
        let tmp = tempfile::tempdir().unwrap();

        Self {
            accel: detect_accel(),
            end_time: None,
            qcow: None,
            qcow_path: element_qcow_path(&work_dir, &name, 0),
            start_time: None,
            vnc_port: find_open_port(5900, 5999),
            name,
            elements,
            ovmf_path: tmp.path().join("OVMF.fd"),
            tmp,
            context_dir,
            work_dir,
            session,
        }
    }

    /// Return true if the working qcow2 already contains a snapshot with the given name.
    pub fn has_checkpoint(&self, name: &str) -> bool {
        self.qcow
            .as_ref()
            .map(|q| q.snapshots.iter().any(|s| s.name == name))
            .unwrap_or(false)
    }

    /// The system architecture
    pub fn arch(&self) -> Result<ImageArch> {
        match self.elements.first() {
            Some(element) => Ok(element.0.os_arch()),
            None => bail!("No elements in builder"),
        }
    }

    /// Run the image build process and write the image to `options.output`.
    pub fn run(&mut self, options: BuildOptions) -> Result<()> {
        self.start_time = Some(SystemTime::now());
        validate_ref_segment(&options.tag)?;

        let arch = self.arch()?;
        if self.elements.iter().any(|e| e.0.os_arch() != arch) {
            bail!("All elements of a multiboot image must share the same architecture");
        }

        // Disable VM acceleration if requested
        if options.no_accel {
            self.accel = Accel::Tcg;
        }

        // Use the given firmware, one from the system, or unpack what's
        // bundled
        if let Some(path) = options.ovmf_path {
            self.ovmf_path = path;
        } else if let Some(path) = crate::builder::ovmf::find() {
            self.ovmf_path = path;
        } else {
            crate::builder::ovmf::write(arch, &self.ovmf_path)?;
        }

        // Check OVMF firmware path
        if !self.ovmf_path.exists() {
            bail!("No OVMF firmware found");
        }

        // Each element builds into its own working qcow2, which its VM
        // attaches as the primary drive.
        let qcow_paths: Vec<PathBuf> = (0..self.elements.len())
            .map(|i| element_qcow_path(&self.work_dir, &self.name, i))
            .collect();
        let alloy_path = alloy_qcow_path(&self.work_dir, &self.name);
        if let Some(parent) = alloy_path.parent() {
            std::fs::create_dir_all(parent)?;
        }

        if options.clean {
            for path in qcow_paths.iter().chain([&alloy_path]) {
                if path.exists() {
                    std::fs::remove_file(path)?;
                }
            }
        }

        // Multiboot images embed goldboot.efi as the default
        // (chain-loader) bootloader; resolve it up front so a
        // missing file fails before the lengthy element builds.
        let goldboot_efi_path = if self.elements.len() > 1 {
            Some(resolve_goldboot_efi(options.goldboot_efi, &self.work_dir)?)
        } else {
            None
        };

        // The context directory is already the registry's private copy of
        // what the client uploaded, so pre-steps modify it in place.
        for element in self.elements.iter() {
            for pre_step in element.0.pre_steps() {
                pre_step.run(&self.context_dir)?;
            }
        }

        let mut netboot = None;
        for (i, path) in qcow_paths.iter().enumerate() {
            // Discard a snapshotless qcow left behind by a failed run
            if path.exists() {
                if let Ok(qcow) = Qcow3::open(path) {
                    if qcow.snapshots.is_empty() {
                        std::fs::remove_file(path)?;
                    }
                }
            }

            self.qcow_path = path.clone();
            self.qcow = Some(if path.exists() {
                Qcow3::open(path)?
            } else {
                let minimum_size = self.elements[i].0.os_minimum_size();
                // qemu-img rounds up to the next 512-byte sector, so align the
                // requested minimum up to that boundary ourselves. This honors the
                // requested minimum while guaranteeing the disk is exactly this size.
                Qcow3::create(path, minimum_size.next_multiple_of(512))?
            });

            // Revert to the last snapshot if one exists
            if let Some(qcow) = &self.qcow {
                if let Some(last) = qcow.snapshots.last() {
                    qcow.revert(&last.name)?;
                }
            }

            let output = self.elements[i].0.build(self)?;
            if netboot.is_none() {
                netboot = output.netboot;
            }
        }

        // Combine per-element disks into a single multiboot disk
        if let Some(goldboot_efi_path) = goldboot_efi_path {
            let sources = qcow_paths
                .iter()
                .map(Qcow3::open)
                .collect::<Result<Vec<_>>>()?;
            alloy::merge_qcows(&sources, &alloy_path, &goldboot_efi_path, arch)?;
            self.qcow_path = alloy_path;
        }

        // Re-open qcow to pick up any new snapshots written during the build
        self.qcow = Some(Qcow3::open(&self.qcow_path)?);

        let element_headers: Vec<ElementHeader> = self
            .elements
            .iter()
            .map(|e| ElementHeader::new(e.0.os_name(), e.0.os_name()))
            .collect::<Result<_>>()?;

        // Multiboot disks have no single boot element, so a netboot
        // payload would be ambiguous.
        if netboot.is_some() && self.elements.len() > 1 {
            warn!("netboot payloads are not supported for multiboot images; dropping");
            netboot = None;
        }

        // Convert into final immutable image
        ImageHandle::from_qcow(
            ImageConfig {
                name: self.name.clone(),
                tag: options.tag.clone(),
                arch,
                metadata: element_headers,
                // TODO encrypted builds
                password: None,
                netboot,
            },
            self.qcow.as_ref().unwrap(),
            &options.output,
            |_, _| {},
        )?;

        self.end_time = Some(SystemTime::now());
        info!(
            duration = ?self.start_time.unwrap().elapsed()?,
            "Build completed",
        );

        Ok(())
    }
}

/// Return the working qcow2 path for the element at `index` of the image
/// with the given name. The path is stable across builds so a later build of
/// the same image resumes from the last checkpoint.
pub fn element_qcow_path(work_dir: &Path, name: &str, index: usize) -> PathBuf {
    let base = work_dir.join("qcow").join(format!("{name}.qcow2"));
    if index == 0 {
        base
    } else {
        base.with_extension(format!("{index}.qcow2"))
    }
}

/// Return the path of the merged multiboot ("alloy") qcow2 for the image
/// with the given name.
pub fn alloy_qcow_path(work_dir: &Path, name: &str) -> PathBuf {
    work_dir.join("qcow").join(format!("{name}.alloy.qcow2"))
}

/// Locate the goldboot.efi to embed in a multiboot image: the registry's
/// configured path, then $GOLDBOOT_EFI, then next to the build state in the
/// registry's data directory.
fn resolve_goldboot_efi(configured: Option<PathBuf>, work_dir: &Path) -> Result<PathBuf> {
    let path = if let Some(path) = configured {
        path
    } else if let Ok(env_path) = std::env::var("GOLDBOOT_EFI") {
        PathBuf::from(env_path)
    } else {
        work_dir
            .parent()
            .map(|p| p.join("goldboot.efi"))
            .unwrap_or_else(|| PathBuf::from("goldboot.efi"))
    };

    if !path.is_file() {
        bail!(
            "goldboot.efi not found at {} (multiboot images embed it as the chain-loader). \
             Start the registry with --goldboot-efi, set $GOLDBOOT_EFI, or place it in the \
             registry's data directory. Build it with `cd goldboot && nix build .#goldboot-uki`.",
            path.display()
        );
    }
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn qcow_paths_are_keyed_by_image_name() {
        let work_dir = Path::new("/data/.build");
        assert_eq!(
            element_qcow_path(work_dir, "alpine", 0),
            Path::new("/data/.build/qcow/alpine.qcow2")
        );
        assert_eq!(
            element_qcow_path(work_dir, "alpine", 2),
            Path::new("/data/.build/qcow/alpine.2.qcow2")
        );
        assert_eq!(
            alloy_qcow_path(work_dir, "alpine"),
            Path::new("/data/.build/qcow/alpine.alloy.qcow2")
        );
    }
}
