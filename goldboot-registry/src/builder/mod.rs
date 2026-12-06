use self::ovmf::Firmware;
use self::qemu::{Accel, OsCategory, detect_accel};
use self::resources::VmResources;
use self::session::BuildSession;
use crate::builder::os::OsConfig;
use crate::isos::IsoLibrary;

use anyhow::{Context, Result, bail};
use goldboot::registry::protocol::BuildPhase;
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
pub mod resources;
pub mod serial;
pub mod session;
pub mod sources;
pub mod ssh;
pub mod steps;
pub mod unattend;
pub mod vnc;

/// A random alphanumeric name for a temporary file.
pub(crate) fn random_name() -> String {
    rand::rng()
        .sample_iter(&rand::distr::Alphanumeric)
        .take(12)
        .map(char::from)
        .collect()
}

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

    /// UEFI firmware to use instead of what the system provides, by
    /// architecture
    pub firmware: Vec<(ImageArch, Firmware)>,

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

    /// Install media stored in the registry (`registry:<name>:<tag>` URLs)
    pub isos: Arc<IsoLibrary>,

    /// Ephemeral directory for per-run files (SSH keys, FAT images, TPM sockets)
    pub tmp: tempfile::TempDir,

    /// UEFI firmware for the image's architecture
    pub firmware: Option<Firmware>,

    /// UEFI variable store of the element being built, when the firmware
    /// keeps its variables separately
    pub vars_path: Option<PathBuf>,

    /// Working qcow2 of the element being built
    pub qcow_path: PathBuf,

    /// SSH keys of the element being built. They're kept with its working
    /// qcow2 because a VM resumed from a checkpoint still trusts them.
    pub ssh_dir: PathBuf,

    pub qcow: Option<Qcow3>,

    /// CPUs and memory of the element's VM: what it asks for, reduced to
    /// what this machine can give
    pub resources: VmResources,

    /// Checkpoint the element's VM resumes from, with its memory and devices
    /// as well as its disk
    pub resume_from: Option<String>,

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
        isos: Arc<IsoLibrary>,
        session: Arc<BuildSession>,
    ) -> Result<Self> {
        let tmp = tempfile::tempdir().context("failed to create a temporary directory")?;

        Ok(Self {
            accel: detect_accel(),
            end_time: None,
            qcow: None,
            resources: VmResources::default_for(OsCategory::Linux),
            resume_from: None,
            qcow_path: element_qcow_path(&work_dir, &name, 0),
            ssh_dir: element_ssh_dir(&work_dir, &name, 0),
            start_time: None,
            vnc_port: find_open_port(5900, 5999),
            name,
            elements,
            firmware: None,
            vars_path: None,
            tmp,
            context_dir,
            work_dir,
            isos,
            session,
        })
    }

    /// Return true if the VM resumes from a checkpoint that comes at or after
    /// the one with the given name, meaning the steps leading up to it are
    /// already done.
    pub fn has_checkpoint(&self, name: &str) -> bool {
        self.resume_from.is_some()
            && self
                .qcow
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

        self.accel = qemu::select_accel(arch, options.no_accel)?;

        let firmware = ovmf::resolve(arch, &options.firmware)?;
        info!(code = %firmware.code.display(), "Using UEFI firmware");

        // Each element builds into its own working qcow2, which its VM
        // attaches as the primary drive.
        let qcow_paths: Vec<PathBuf> = (0..self.elements.len())
            .map(|i| element_qcow_path(&self.work_dir, &self.name, i))
            .collect();
        let alloy_path = alloy_qcow_path(&self.work_dir, &self.name);
        if let Some(parent) = alloy_path.parent() {
            std::fs::create_dir_all(parent)?;
        }

        let vars_paths: Vec<PathBuf> = (0..self.elements.len())
            .map(|i| element_vars_path(&self.work_dir, &self.name, i))
            .collect();
        let ssh_dirs: Vec<PathBuf> = (0..self.elements.len())
            .map(|i| element_ssh_dir(&self.work_dir, &self.name, i))
            .collect();

        let config_paths: Vec<PathBuf> = (0..self.elements.len())
            .map(|i| element_config_path(&self.work_dir, &self.name, i))
            .collect();

        if options.clean {
            for path in qcow_paths
                .iter()
                .chain(&vars_paths)
                .chain(&config_paths)
                .chain([&alloy_path])
            {
                if path.exists() {
                    std::fs::remove_file(path)?;
                }
            }
            for dir in &ssh_dirs {
                if dir.exists() {
                    std::fs::remove_dir_all(dir)?;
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
            // Checkpoints only apply to the configuration they were made
            // with. Discard them when it changed, and discard a snapshotless
            // qcow left behind by a failed run.
            let config_path = element_config_path(&self.work_dir, &self.name, i);
            // A checkpoint only restores into a VM with the CPUs and memory
            // it was taken with, so what the VM really gets counts too
            let resources = self.elements[i].0.os_resources()?.fit_host();
            let config = format!(
                "{}\n// VM: {resources}\n",
                self.elements[i]
                    .0
                    .serialize_ron(&ron::ser::PrettyConfig::default())?
            );
            if path.exists() {
                let stale = match Qcow3::open(path) {
                    Ok(qcow) if qcow.snapshots.is_empty() => true,
                    Ok(_) => {
                        let changed = std::fs::read_to_string(&config_path)
                            .map(|previous| previous != config)
                            .unwrap_or(true);
                        if changed {
                            info!(element = i, "Configuration changed; discarding checkpoints");
                        }
                        changed
                    }
                    Err(_) => true,
                };
                if stale {
                    std::fs::remove_file(path)?;
                    if vars_paths[i].exists() {
                        std::fs::remove_file(&vars_paths[i])?;
                    }
                    if ssh_dirs[i].exists() {
                        std::fs::remove_dir_all(&ssh_dirs[i])?;
                    }
                }
            }
            std::fs::write(&config_path, &config)?;

            self.qcow_path = path.clone();
            self.ssh_dir = ssh_dirs[i].clone();
            self.resources = resources;
            self.qcow = Some(if path.exists() {
                Qcow3::open(path)?
            } else {
                let minimum_size = self.elements[i].0.os_minimum_size();
                // qemu-img rounds up to the next 512-byte sector, so align the
                // requested minimum up to that boundary ourselves. This honors the
                // requested minimum while guaranteeing the disk is exactly this size.
                Qcow3::create(path, minimum_size.next_multiple_of(512))?
            });

            // Split firmware keeps the element's EFI variables in a store of
            // its own, checkpointed along with its disk
            self.vars_path = match &firmware.vars_template {
                Some(template) => {
                    let vars_path = &vars_paths[i];
                    if !vars_path.exists() {
                        ovmf::create_vars(template, vars_path)?;
                    }
                    Some(vars_path.clone())
                }
                None => None,
            };
            self.firmware = Some(firmware.clone());

            // Resume the VM from its last checkpoint. Every writable drive
            // must have the snapshot for QEMU to load it.
            self.resume_from = self
                .qcow
                .as_ref()
                .and_then(|qcow| qcow.snapshots.last())
                .map(|last| last.name.clone())
                .filter(|name| match &self.vars_path {
                    Some(vars_path) => Qcow3::open(vars_path)
                        .map(|vars| vars.snapshot_by_name(name).is_some())
                        .unwrap_or(false),
                    None => true,
                });
            if let Some(name) = &self.resume_from {
                info!(checkpoint = %name, "Resuming from checkpoint");
            }

            // Becomes `Running` once the element's VM is up
            self.session.set_phase(BuildPhase::Preparing);
            let output = self.elements[i].0.build(self)?;
            if netboot.is_none() {
                netboot = output.netboot;
            }
        }

        // Combine per-element disks into a single multiboot disk
        if let Some(goldboot_efi_path) = goldboot_efi_path {
            self.session.set_phase(BuildPhase::Merging);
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

        // The screen of the last element's VM just before it shut down
        let screenshot = match self.session.final_screen() {
            Some(screen) => match screen.to_png() {
                Ok(png) => Some(png),
                Err(e) => {
                    warn!("Failed to encode the final screenshot: {e:#}");
                    None
                }
            },
            None => None,
        };

        // Convert into final immutable image
        self.session.set_phase(BuildPhase::Converting);
        let session = self.session.clone();
        ImageHandle::from_qcow(
            ImageConfig {
                name: self.name.clone(),
                tag: options.tag.clone(),
                arch,
                metadata: element_headers,
                // TODO encrypted builds
                password: None,
                netboot,
                screenshot,
            },
            self.qcow.as_ref().unwrap(),
            &options.output,
            |bytes, total| session.add_converted(bytes, total),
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

/// Return the path of the UEFI variable store that belongs with the working
/// qcow2 of the element at `index`.
pub fn element_vars_path(work_dir: &Path, name: &str, index: usize) -> PathBuf {
    element_qcow_path(work_dir, name, index).with_extension("vars.qcow2")
}

/// Return the path of the configuration the working qcow2 of the element at
/// `index` was built from.
pub fn element_config_path(work_dir: &Path, name: &str, index: usize) -> PathBuf {
    element_qcow_path(work_dir, name, index).with_extension("ron")
}

/// Return the directory of the SSH keys that belong with the working qcow2
/// of the element at `index`.
pub fn element_ssh_dir(work_dir: &Path, name: &str, index: usize) -> PathBuf {
    element_qcow_path(work_dir, name, index).with_extension("ssh")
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
            element_vars_path(work_dir, "alpine", 0),
            Path::new("/data/.build/qcow/alpine.vars.qcow2")
        );
        assert_eq!(
            element_vars_path(work_dir, "alpine", 2),
            Path::new("/data/.build/qcow/alpine.2.vars.qcow2")
        );
        assert_eq!(
            element_ssh_dir(work_dir, "alpine", 2),
            Path::new("/data/.build/qcow/alpine.2.ssh")
        );
        assert_eq!(
            alloy_qcow_path(work_dir, "alpine"),
            Path::new("/data/.build/qcow/alpine.alloy.qcow2")
        );
    }
}
