use self::options::context_path::ContextPath;
use self::ovmf::Firmware;
use self::ports::{ReservedPort, SSH_PORTS, VNC_PORTS};
use self::qemu::{Accel, DiskBus, detect_accel};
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
    path::{Path, PathBuf},
    sync::Arc,
    time::Instant,
};
use tracing::{info, warn};

pub mod agent;
pub mod alloy;
pub mod config;
pub mod ext4;
pub mod http;
pub mod kickstart;
pub mod netboot;
pub mod options;
pub mod os;
pub mod ovmf;
pub mod ports;
pub mod preseed;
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

/// Registry-wide settings of the VMs that build images and try them out.
#[derive(Debug, Default)]
pub struct VmConfig {
    /// Disable virtual machine acceleration even when available
    pub no_accel: bool,

    /// UEFI firmware to use instead of what the system provides, by
    /// architecture
    pub firmware: Vec<(ImageArch, Firmware)>,

    /// goldboot.efi to embed as the chain-loader in multiboot images
    pub goldboot_efi: Option<PathBuf>,
}

/// Settings for a single run of a [`Builder`].
pub struct BuildOptions {
    /// Tag written into the image
    pub tag: String,

    /// Delete any cached build state and start fresh
    pub clean: bool,

    pub config: Arc<VmConfig>,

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

    /// The VM of the element being built
    vm: Option<ElementVm>,

    /// VNC port for the VM
    pub vnc_port: ReservedPort,

    /// Host port forwarded to the VM's agent or SSH server
    pub ssh_port: ReservedPort,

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
        let config_path = context_root.join(config_file);
        let context_dir = config_path.parent().unwrap_or(&context_root).to_path_buf();

        Ok(Self {
            accel: detect_accel(),
            vm: None,
            vnc_port: ReservedPort::new(VNC_PORTS)?,
            ssh_port: ReservedPort::new(SSH_PORTS)?,
            name,
            elements,
            tmp,
            context_root,
            context_dir,
            config_path,
            work_dir,
            isos,
            session,
        })
    }

    /// Where a path of the config leads in the build context, which it has
    /// to stay in.
    pub fn context_path(&self, path: &ContextPath) -> Result<PathBuf> {
        path.resolve(&self.context_root, &self.context_dir)
    }

    /// Return true if the VM resumes from a checkpoint that comes at or after
    /// the one with the given name, meaning the steps leading up to it are
    /// already done.
    pub fn has_checkpoint(&self, name: &str) -> bool {
        self.vm
            .as_ref()
            .is_some_and(|vm| vm.checkpoints.iter().any(|c| c == name))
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
        // Each element builds into its own working qcow2, which its VM
        // attaches as the primary drive.
        let states: Vec<ElementState> = (0..self.elements.len())
            .map(|i| ElementState::new(&self.work_dir, &self.name, i))
            .collect();
        let alloy_path = alloy_qcow_path(&self.work_dir, &self.name);

        let result = self.build_image(options, &states, &alloy_path);

        // Only a checkpoint gives the next build a use for the working disks.
        // Those of a failed build may be what filled up the registry's disk.
        let discarded = states
            .iter()
            .try_for_each(ElementState::discard_unless_checkpointed)
            .and_then(|_| remove_if_exists(&alloy_path));
        if let Err(e) = discarded {
            warn!("Failed to delete the build's working disks: {e:#}");
        }
        result
    }

    fn build_image(
        &mut self,
        options: BuildOptions,
        states: &[ElementState],
        alloy_path: &Path,
    ) -> Result<()> {
        let start_time = Instant::now();
        validate_ref_segment(&options.tag)?;

        let arch = self.arch()?;
        if self.elements.iter().any(|e| e.0.os_arch() != arch) {
            bail!("All elements of a multiboot image must share the same architecture");
        }

        self.accel = qemu::select_accel(arch, options.config.no_accel);

        // An OS that boots from the BIOS can't be part of a multiboot image,
        // so the first element's firmware is that of all of them
        let firmware =
            ovmf::resolve_for(self.elements[0].0.os_name(), arch, &options.config.firmware)?;
        match &firmware {
            Some(firmware) => info!(code = %firmware.code.display(), "Using UEFI firmware"),
            None => info!("Using the BIOS"),
        }
        let vars_template = firmware
            .as_ref()
            .and_then(|firmware| firmware.vars_template.as_ref());

        if let Some(parent) = alloy_path.parent() {
            std::fs::create_dir_all(parent)?;
        }

        if options.clean {
            for state in states {
                state.discard()?;
            }
            remove_if_exists(alloy_path)?;
        }

        // Multiboot images embed goldboot.efi as the default
        // (chain-loader) bootloader; resolve it up front so a
        // missing file fails before the lengthy element builds.
        let goldboot_efi_path = if self.elements.len() > 1 {
            Some(resolve_goldboot_efi(
                options.config.goldboot_efi.clone(),
                &self.work_dir,
            )?)
        } else {
            None
        };

        // The context is already the registry's private copy of what the
        // client uploaded, so pre-steps modify it in place.
        for element in self.elements.iter() {
            for pre_step in element.0.pre_steps() {
                pre_step.run(self)?;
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

            let qcow = if state.qcow.exists() {
                Qcow3::open(&state.qcow)?
            } else {
                let minimum_size = self.elements[i].0.os_minimum_size();
                // qemu-img rounds up to the next 512-byte sector, so align the
                // requested minimum up to that boundary ourselves. This honors the
                // requested minimum while guaranteeing the disk is exactly this size.
                Qcow3::create(&state.qcow, minimum_size.next_multiple_of(512))?
            };

            // Split firmware keeps the element's EFI variables in a store of
            // its own, checkpointed along with its disk
            if let Some(template) = vars_template
                && !state.vars.exists()
            {
                qemu::create_qcow2(template, &state.vars)?;
            }

            // Resume the VM from its last checkpoint. Every writable drive
            // must have the snapshot for QEMU to load it.
            let mut checkpoints: Vec<String> = qcow.snapshots.into_iter().map(|s| s.name).collect();
            if let Some(last) = checkpoints.last()
                && vars_template.is_some()
                && !Qcow3::open(&state.vars).is_ok_and(|vars| vars.snapshot_by_name(last).is_some())
            {
                checkpoints.clear();
            }
            if let Some(name) = checkpoints.last() {
                info!(checkpoint = %name, "Resuming from checkpoint");
            }

            self.vm = Some(ElementVm {
                state: state.clone(),
                firmware: firmware.clone(),
                disk_bus: DiskBus::for_os(self.elements[i].0.os_name()),
                resources,
                checkpoints,
            });

            // Becomes `Running` once the element's VM is up
            self.session.set_phase(BuildPhase::Preparing);
            let output = self.elements[i]
                .0
                .build(self)
                .map_err(|e| self.session.explain(e))?;
            if let (None, Some(mut assets), Some(option)) =
                (&netboot, output.netboot, self.elements[i].0.os_netboot())
            {
                assets.macs = option.patterns()?;
                netboot = Some(assets);
            }
        }

        // Combine per-element disks into a single multiboot disk
        let disk = if let Some(goldboot_efi_path) = goldboot_efi_path {
            self.session.set_phase(BuildPhase::Merging);
            let sources = states
                .iter()
                .map(|state| Qcow3::open(&state.qcow))
                .collect::<Result<Vec<_>>>()?;
            alloy::merge_qcows(&sources, alloy_path, &goldboot_efi_path, arch)?;
            Qcow3::open(alloy_path)?
        } else {
            Qcow3::open(&states[0].qcow)?
        };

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
        let reorganized = self.reorganize(&disk, &options).unwrap_or_else(|e| {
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
                None => &disk,
            },
            &options.output,
            |bytes, total| {
                session.add_converted(bytes, total);
                session.check_aborted()
            },
        )?;
        if let Some(reorganized) = reorganized {
            reorganized.log_unchanged(&options.output)?;
        }

        info!(duration = ?start_time.elapsed(), "Build completed");

        Ok(())
    }

    /// Lay out a copy of the finished `disk` like the newest image of the same
    /// name. Returns nothing if there's no such image, or none of the disk's
    /// filesystems can be laid out like it.
    fn reorganize(&self, disk: &Qcow3, options: &BuildOptions) -> Result<Option<Reorganized>> {
        let Some(previous) = options.storage.newest(&self.name, self.arch()?)? else {
            return Ok(None);
        };
        self.session.set_phase(BuildPhase::Reorganizing);
        reorganize::reorganize(disk, previous, &self.work_dir, &self.session)
    }
}

/// What the VM of an element is started with.
struct ElementVm {
    state: ElementState,

    /// UEFI firmware, or none for an OS that boots from the BIOS
    firmware: Option<Firmware>,

    /// How the working qcow2 is attached
    disk_bus: DiskBus,

    /// CPUs and memory: what the element asks for, reduced to what this
    /// machine can give
    resources: VmResources,

    /// The checkpoints made by earlier builds, oldest first. The VM resumes
    /// from the last, with its memory and devices as well as its disk.
    checkpoints: Vec<String>,
}

/// The state kept between builds for the element at `index` of the image
/// with the given name. The paths are stable across builds so a later build
/// of the same image resumes from the last checkpoint.
#[derive(Clone)]
struct ElementState {
    /// Working qcow2
    qcow: PathBuf,

    /// UEFI variable store, checkpointed along with the qcow2. Only there
    /// when the firmware keeps its variables separately.
    vars: PathBuf,

    /// goldboot-agent's drive when attached over IDE, checkpointed along
    /// with the qcow2
    agent: PathBuf,

    /// The configuration the qcow2 was built from
    config: PathBuf,

    /// SSH keys the guest was set up to trust, as a VM resumed from a
    /// checkpoint still does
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
        match Qcow3::open(&self.qcow) {
            Ok(qcow) if !qcow.snapshots.is_empty() => Ok(()),
            _ => self.discard(),
        }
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

        // A build can fail before it has a disk
        std::fs::write(&state.config, "config")?;
        state.discard_unless_checkpointed()?;
        assert!(!state.config.exists());
        Ok(())
    }
}
