use self::ovmf::Firmware;
use self::qemu::{Accel, DiskBus, OsCategory, detect_accel};
use self::reorganize::Reorganized;
use self::resources::VmResources;
use self::session::BuildSession;
use crate::builder::os::OsConfig;
use crate::isos::IsoLibrary;
use crate::storage::Storage;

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
    time::Instant,
};
use tracing::{info, warn};

pub mod agent;
pub mod alloy;
pub mod config;
pub mod http;
pub mod netboot;
pub mod options;
pub mod os;
pub mod ovmf;
pub mod prompt;
pub mod qemu;
pub mod reorganize;
pub mod resources;
pub mod serial;
pub mod session;
pub mod sources;
pub mod ssh;
pub mod steps;
pub mod unattend;
pub mod vnc;
pub mod windows;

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

    /// The library, whose newest image of the same name the new one is laid
    /// out like
    pub storage: Arc<Storage>,
}

/// Machinery that creates Goldboot images from image elements.
pub struct Builder {
    /// Image name (written into `PrimaryHeader.name`).
    pub name: String,

    pub elements: Vec<OsConfig>,

    pub accel: Accel,

    /// The registry's copy of the uploaded context directory. Pre-steps are
    /// free to modify it.
    pub context_root: PathBuf,

    /// The directory of the config in the context, which the paths in the
    /// config are relative to
    pub context_dir: PathBuf,

    /// The config in the context, which has its secrets in plaintext
    pub config_path: PathBuf,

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

    /// How that disk is attached to the element's VM
    pub disk_bus: DiskBus,

    /// Where the element's goldboot-agent drive is kept when it's attached
    /// over IDE, which makes it writable and so part of every checkpoint
    pub agent_drive: PathBuf,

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
}

impl Builder {
    /// `config_file` is the path of the config in the context at
    /// `context_root`.
    pub fn new(
        name: String,
        elements: Vec<OsConfig>,
        context_root: PathBuf,
        config_file: &Path,
        work_dir: PathBuf,
        isos: Arc<IsoLibrary>,
        session: Arc<BuildSession>,
    ) -> Result<Self> {
        let tmp = tempfile::tempdir().context("failed to create a temporary directory")?;
        let first = ElementState::new(&work_dir, &name, 0);
        let config_path = context_root.join(config_file);
        let context_dir = config_path.parent().unwrap_or(&context_root).to_path_buf();

        Ok(Self {
            accel: detect_accel(),
            qcow: None,
            resources: VmResources::default_for(OsCategory::Linux),
            resume_from: None,
            qcow_path: first.qcow,
            disk_bus: DiskBus::Virtio,
            agent_drive: first.agent,
            ssh_dir: first.ssh_dir,
            vnc_port: find_open_port(5900, 5999),
            name,
            elements,
            firmware: None,
            vars_path: None,
            tmp,
            context_root,
            context_dir,
            config_path,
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
        let start_time = Instant::now();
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
        let states: Vec<ElementState> = (0..self.elements.len())
            .map(|i| ElementState::new(&self.work_dir, &self.name, i))
            .collect();
        let alloy_path = alloy_qcow_path(&self.work_dir, &self.name);
        if let Some(parent) = alloy_path.parent() {
            std::fs::create_dir_all(parent)?;
        }

        if options.clean {
            for state in &states {
                state.discard()?;
            }
            remove_if_exists(&alloy_path)?;
        }

        // Multiboot images embed goldboot.efi as the default
        // (chain-loader) bootloader; resolve it up front so a
        // missing file fails before the lengthy element builds.
        let goldboot_efi_path = if self.elements.len() > 1 {
            Some(resolve_goldboot_efi(options.goldboot_efi.clone(), &self.work_dir)?)
        } else {
            None
        };

        // The context is already the registry's private copy of what the
        // client uploaded, so pre-steps modify it in place.
        for element in self.elements.iter() {
            for pre_step in element.0.pre_steps() {
                pre_step.run(&self.context_dir)?;
            }
        }

        let mut netboot = None;
        for (i, state) in states.iter().enumerate() {
            // Checkpoints only apply to the configuration they were made
            // with. Discard them when it changed, and discard a snapshotless
            // qcow left behind by a failed run.
            // A checkpoint only restores into a VM with the CPUs and memory
            // it was taken with, so what the VM really gets counts too
            let resources = self.elements[i].0.os_resources()?.fit_host();
            let config = format!(
                "{}\n// VM: {resources}\n",
                self.elements[i]
                    .0
                    .serialize_ron(&ron::ser::PrettyConfig::default())?
            );
            if state.qcow.exists() {
                let stale = match Qcow3::open(&state.qcow) {
                    Ok(qcow) if qcow.snapshots.is_empty() => true,
                    Ok(_) => {
                        let changed = std::fs::read_to_string(&state.config)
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
                    state.discard()?;
                }
            }
            std::fs::write(&state.config, &config)?;

            self.qcow_path = state.qcow.clone();
            self.disk_bus = DiskBus::for_os(self.elements[i].0.os_name());
            self.agent_drive = state.agent.clone();
            self.ssh_dir = state.ssh_dir.clone();
            self.resources = resources;
            self.qcow = Some(if state.qcow.exists() {
                Qcow3::open(&state.qcow)?
            } else {
                let minimum_size = self.elements[i].0.os_minimum_size();
                // qemu-img rounds up to the next 512-byte sector, so align the
                // requested minimum up to that boundary ourselves. This honors the
                // requested minimum while guaranteeing the disk is exactly this size.
                Qcow3::create(&state.qcow, minimum_size.next_multiple_of(512))?
            });

            // Split firmware keeps the element's EFI variables in a store of
            // its own, checkpointed along with its disk
            self.vars_path = match &firmware.vars_template {
                Some(template) => {
                    if !state.vars.exists() {
                        ovmf::create_vars(template, &state.vars)?;
                    }
                    Some(state.vars.clone())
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
            let sources = states
                .iter()
                .map(|state| Qcow3::open(&state.qcow))
                .collect::<Result<Vec<_>>>()?;
            alloy::merge_qcows(&sources, &alloy_path, &goldboot_efi_path, arch)?;
            self.qcow_path = alloy_path.clone();
        }

        // Re-open qcow to pick up any new snapshots written during the build
        self.qcow = Some(Qcow3::open(&self.qcow_path)?);

        let element_headers: Vec<ElementHeader> = self
            .elements
            .iter()
            .map(|e| ElementHeader::new(e.0.os_name(), e.0.os_name()))
            .collect();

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

        // Keep what didn't change since the previous image where it was. It's
        // only an optimization, so the image is good without it.
        let reorganized = self.reorganize(&options).unwrap_or_else(|e| {
            warn!("Failed to lay out the image like the previous one: {e:#}");
            None
        });
        self.session.check_aborted()?;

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
            match &reorganized {
                Some(reorganized) => &reorganized.disk,
                None => self.qcow.as_ref().unwrap(),
            },
            &options.output,
            |bytes, total| session.add_converted(bytes, total),
        )?;
        if let Some(reorganized) = reorganized {
            reorganized.log_unchanged(&options.output)?;
        }

        // The image has everything now, and only a checkpoint gives the next
        // build a use for the working disks
        self.qcow = None;
        let discarded = states
            .iter()
            .try_for_each(ElementState::discard_unless_checkpointed)
            .and_then(|_| remove_if_exists(&alloy_path));
        if let Err(e) = discarded {
            warn!("Failed to delete the build's working disks: {e:#}");
        }

        info!(duration = ?start_time.elapsed(), "Build completed");

        Ok(())
    }

    /// Lay out a copy of the finished disk like the newest image of the same
    /// name. Returns nothing if there's no such image, or none of the disk's
    /// filesystems can be laid out like it.
    fn reorganize(&self, options: &BuildOptions) -> Result<Option<Reorganized>> {
        let Some(previous) = options.storage.newest(&self.name, self.arch()?)? else {
            return Ok(None);
        };
        self.session.set_phase(BuildPhase::Reorganizing);
        reorganize::reorganize(
            self.qcow.as_ref().expect("the disk is finished"),
            previous,
            &self.work_dir,
            options.no_accel,
            &self.session,
        )
    }
}

/// The state kept between builds for the element at `index` of the image
/// with the given name. The paths are stable across builds so a later build
/// of the same image resumes from the last checkpoint.
struct ElementState {
    /// Working qcow2
    qcow: PathBuf,

    /// UEFI variable store, checkpointed along with the qcow2
    vars: PathBuf,

    /// goldboot-agent's drive when attached over IDE, checkpointed along
    /// with the qcow2
    agent: PathBuf,

    /// The configuration the qcow2 was built from
    config: PathBuf,

    /// SSH keys the guest was set up to trust
    ssh_dir: PathBuf,
}

impl ElementState {
    fn new(work_dir: &Path, name: &str, index: usize) -> Self {
        let qcow = work_dir.join("qcow").join(match index {
            0 => format!("{name}.qcow2"),
            _ => format!("{name}.{index}.qcow2"),
        });
        Self {
            vars: qcow.with_extension("vars.qcow2"),
            agent: qcow.with_extension("agent.qcow2"),
            config: qcow.with_extension("ron"),
            ssh_dir: qcow.with_extension("ssh"),
            qcow,
        }
    }

    /// Delete the element's state unless it has a checkpoint to resume from.
    fn discard_unless_checkpointed(&self) -> Result<()> {
        if Qcow3::open(&self.qcow)?.snapshots.is_empty() {
            self.discard()?;
        }
        Ok(())
    }

    /// Delete the element's state so it's built from scratch.
    fn discard(&self) -> Result<()> {
        remove_if_exists(&self.qcow)?;
        remove_if_exists(&self.vars)?;
        remove_if_exists(&self.agent)?;
        remove_if_exists(&self.config)?;
        if self.ssh_dir.exists() {
            std::fs::remove_dir_all(&self.ssh_dir)?;
        }
        Ok(())
    }
}

fn remove_if_exists(path: &Path) -> Result<()> {
    match std::fs::remove_file(path) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.into()),
        _ => Ok(()),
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
        let first = ElementState::new(work_dir, "alpine", 0);
        assert_eq!(first.qcow, Path::new("/data/.build/qcow/alpine.qcow2"));
        assert_eq!(first.vars, Path::new("/data/.build/qcow/alpine.vars.qcow2"));
        assert_eq!(
            first.agent,
            Path::new("/data/.build/qcow/alpine.agent.qcow2")
        );
        assert_eq!(first.config, Path::new("/data/.build/qcow/alpine.ron"));
        let third = ElementState::new(work_dir, "alpine", 2);
        assert_eq!(third.qcow, Path::new("/data/.build/qcow/alpine.2.qcow2"));
        assert_eq!(
            third.vars,
            Path::new("/data/.build/qcow/alpine.2.vars.qcow2")
        );
        assert_eq!(third.ssh_dir, Path::new("/data/.build/qcow/alpine.2.ssh"));
        assert_eq!(
            alloy_qcow_path(work_dir, "alpine"),
            Path::new("/data/.build/qcow/alpine.alloy.qcow2")
        );
    }

    #[test]
    fn only_checkpointed_state_is_kept() -> Result<()> {
        let work_dir = tempfile::tempdir()?;
        std::fs::create_dir(work_dir.path().join("qcow"))?;
        let state = ElementState::new(work_dir.path(), "alpine", 0);
        let create = || -> Result<()> {
            Qcow3::create(&state.qcow, 1 << 20)?;
            std::fs::write(&state.config, "config")?;
            Ok(())
        };

        create()?;
        let status = std::process::Command::new("qemu-img")
            .args(["snapshot", "-c", "install"])
            .arg(&state.qcow)
            .status()?;
        assert!(status.success());
        state.discard_unless_checkpointed()?;
        assert!(state.qcow.exists() && state.config.exists());

        state.discard()?;
        create()?;
        state.discard_unless_checkpointed()?;
        assert!(!state.qcow.exists() && !state.config.exists());
        Ok(())
    }
}
