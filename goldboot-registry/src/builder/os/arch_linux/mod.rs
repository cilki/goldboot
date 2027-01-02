use super::{BuildImage, BuildOutput};
use crate::builder::options::arch::Arch;
use crate::builder::options::aur::Aur;
use crate::builder::options::hostname::Hostname;
use crate::builder::options::image_name::ImageName;
use crate::builder::options::iso::Iso;
use crate::builder::options::locale::Locale;
use crate::builder::options::minimum_size::MinimumSize;
use crate::builder::options::ntp::Ntp;
use crate::builder::options::pacman::Pacman;
use crate::builder::options::partition_layout::PartitionLayout;
use crate::builder::options::timezone::Timezone;
use crate::builder::options::unix_users::UnixUsers;
use crate::builder::options::vm::{Cpus, Memory};
use crate::builder::prompt::Prompt;
use crate::builder::qemu::{GuestConnection, OsCategory, QemuBuilder};
use crate::wait;
use crate::{builder::Builder, wait_text_ocr};
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use smart_default::SmartDefault;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use tracing::{debug, info};
use validator::Validate;

mod archinstall;

/// Recursively merge `overlay` into `base`. Object fields in `overlay` overwrite
/// matching fields in `base`; all other values replace `base` entirely.
fn json_merge(base: &mut serde_json::Value, overlay: serde_json::Value) {
    match (base, overlay) {
        (serde_json::Value::Object(base_map), serde_json::Value::Object(overlay_map)) => {
            for (key, val) in overlay_map {
                json_merge(base_map.entry(key).or_insert(serde_json::Value::Null), val);
            }
        }
        (base, overlay) => *base = overlay,
    }
}

fn default_iso() -> Iso {
    Iso::with_sha256(
        // The archive keeps every release, unlike the mirrors' rotating latest/
        "https://archive.archlinux.org/iso/2026.12.01/archlinux-2026.12.01-x86_64.iso",
        "f8afaefe7db7f33017f6b510526f565867b4482977c68e8b2d3b6471f274f468",
    )
    .unwrap()
}

/// Arch Linux is an independently developed x86-64 general-purpose Linux distribution
/// that strives to provide the latest stable versions of most software by following
/// a rolling-release model.
///
/// Upstream: https://archlinux.org
/// Maintainer: cilki
#[goldboot_macros::Os(architectures(Amd64))]
#[derive(Clone, Serialize, Deserialize, Validate, Debug, SmartDefault, goldboot_macros::Prompt)]
#[serde(default)]
pub struct ArchLinux {
    /// Name of the image this element is built into. Elements that share a
    /// name become one multiboot image.
    pub name: ImageName,

    #[serde(default)]
    pub arch: Arch,
    pub minimum_size: MinimumSize,

    /// Virtual CPUs of the VM that builds the image
    #[serde(default)]
    pub cpus: Cpus,

    /// Memory of the VM that builds the image
    #[serde(default)]
    pub memory: Memory,

    #[serde(default)]
    pub hostname: Hostname,
    pub mirrorlist: Option<ArchLinuxMirrorlist>,

    /// Packages to install with pacman
    // Not None, which `goldboot init` wouldn't ask about
    #[validate(nested)]
    #[default(Some(Pacman::default()))]
    pub packages: Option<Pacman>,

    /// Packages to build from the AUR and install
    #[validate(nested)]
    #[default(Some(Aur::default()))]
    pub aur: Option<Aur>,

    /// User accounts: `root`, whose password is set, and any others to create
    #[serde(default)]
    #[validate(nested)]
    #[default(UnixUsers::with_root("root"))]
    pub users: UnixUsers,

    /// Kernel packages to install (e.g. "linux", "linux-lts", "linux-zen")
    #[serde(default)]
    pub kernels: ArchLinuxKernels,

    /// System timezone (e.g. "UTC", "America/New_York")
    #[serde(default)]
    pub timezone: Timezone,

    /// Locale configuration
    #[serde(default)]
    pub locale: Locale,

    /// Audio server to install
    pub audio: Option<ArchLinuxAudio>,

    /// Desktop environment / window manager profile
    pub profile: Option<ArchLinuxProfile>,

    // TODO grub themes
    /// Bootloader configuration
    #[serde(default)]
    pub bootloader: ArchLinuxBootloader,

    /// Swap configuration
    #[serde(default)]
    pub swap: ArchLinuxSwap,

    /// Disk partition layout and optional LUKS encryption
    #[serde(default)]
    pub partition_layout: PartitionLayout,

    /// Enable NTP time synchronization
    #[serde(default)]
    pub ntp: Ntp,

    /// Number of parallel pacman downloads (0 = default)
    #[serde(default)]
    pub parallel_downloads: ArchLinuxParallelDownloads,

    /// Path to an existing archinstall config JSON to merge with the generated config,
    /// relative to this file.
    /// Fields in the user-provided config take precedence over goldboot's defaults.
    pub archinstall_config: Option<ArchLinuxConfigPath>,

    #[serde(default = "default_iso")]
    #[default(_code = "default_iso()")]
    pub iso: Iso,
}

impl BuildImage for ArchLinux {
    fn build(&self, worker: &Builder) -> Result<BuildOutput> {
        // Generate an archinstall config, optionally merging a user-supplied
        // one, which is read before the install media is downloaded
        let mut archinstall_config = archinstall::config(self);
        if let Some(path) = &self.archinstall_config {
            json_merge(&mut archinstall_config, path.load(&worker.context_dir)?);
        }
        debug!(config = %serde_json::to_string_pretty(&archinstall_config)?, "Archinstall config");

        let archinstall_creds = archinstall::credentials(self);

        let mut qemu = QemuBuilder::new(worker, OsCategory::Linux)
            .with_iso(&self.iso)?
            .prepare_agent()?
            .start()?;

        // Send boot command
        let mut ssh = if worker.has_checkpoint("boot") {
            qemu.agent()?
        } else {
            #[rustfmt::skip]
    		qemu.vnc.run(vec![
    			// Initial wait
    			wait!(30),
    			// Wait for login
    			wait_text_ocr!("root.archiso"),
    		])?;

            qemu.start_agent()?;
            // Only once the agent answers, so a resumed build has it
            let ssh = qemu.agent()?;
            qemu.checkpoint("boot")?;
            ssh
        };

        if !worker.has_checkpoint("install") {
            // Run install script
            info!("Running base installation");
            ssh.upload(
                &serde_json::to_vec(&archinstall_config)?,
                "/tmp/config.json",
            )?;
            ssh.upload(&serde_json::to_vec(&archinstall_creds)?, "/tmp/creds.json")?;
            ssh.upload_run(include_bytes!("bootstrap.sh"), Vec::new())
                .context("Installation failed")?;

            qemu.checkpoint("install")?;
        }

        // After the checkpoint, so a package that fails to build doesn't cost
        // the whole install. archinstall leaves the system mounted.
        if let Some(Aur(packages)) = &self.aur
            && !packages.is_empty()
        {
            info!(?packages, "Installing packages from the AUR");
            ssh.upload(Aur::INSTALL_SCRIPT.as_bytes(), "/mnt/root/goldboot-aur.sh")?;
            ssh.run(&format!(
                "arch-chroot /mnt /root/goldboot-aur.sh {}",
                packages.join(" ")
            ))
            .context("Failed to install packages from the AUR")?;
            ssh.run("rm /mnt/root/goldboot-aur.sh")?;
        }

        // The install ran from the live ISO, whose free space isn't the image's
        qemu.shutdown_live(ssh, "poweroff")?;
        Ok(BuildOutput::default())
    }
}

// ---------------------------------------------------------------------------
// Supporting types
// ---------------------------------------------------------------------------

/// The mirrors pacman downloads from, during the install and in the image, ahead
/// of those it would use anyway.
#[derive(Clone, Serialize, Deserialize, Validate, Debug)]
pub struct ArchLinuxMirrorlist {
    /// URLs of mirrors (e.g. "https://mirror.rackspace.com/archlinux/"). One
    /// that contains `$repo` is used as it is, for other directory layouts.
    pub mirrors: Vec<String>,
}

impl Default for ArchLinuxMirrorlist {
    fn default() -> Self {
        Self {
            mirrors: vec![
                String::from("https://geo.mirror.pkgbuild.com/"),
                String::from("https://mirror.rackspace.com/archlinux/"),
                String::from("https://mirrors.edge.kernel.org/archlinux/"),
            ],
        }
    }
}

impl Prompt for ArchLinuxMirrorlist {}

impl ArchLinuxMirrorlist {
    /// The mirrors as pacman's `Server` setting has them.
    fn servers(&self) -> impl Iterator<Item = String> {
        self.mirrors.iter().map(|url| match url.contains("$repo") {
            true => url.clone(),
            false => format!("{}/$repo/os/$arch", url.trim_end_matches('/')),
        })
    }
}

/// Fetch the latest installation ISO
#[allow(dead_code)]
fn fetch_latest_iso() -> Result<Iso> {
    let rs = reqwest::blocking::get(
        "http://mirrors.edge.kernel.org/archlinux/iso/latest/sha256sums.txt".to_string(),
    )?;
    if rs.status().is_success() {
        for line in BufReader::new(rs).lines().map_while(Result::ok) {
            if line.ends_with(".iso") {
                let split: Vec<&str> = line.split_whitespace().collect();
                if let [hash, filename] = split[..] {
                    return Ok(Iso {
                        url: format!(
                            "http://mirrors.edge.kernel.org/archlinux/iso/latest/{filename}"
                        )
                        .parse()
                        .unwrap(),
                        checksum: Some(format!("sha256:{hash}")),
                    });
                }
            }
        }
    }
    bail!("Failed to request latest ISO");
}

/// Kernel packages to install (e.g. "linux", "linux-lts", "linux-zen").
#[derive(Clone, Serialize, Deserialize, Debug)]
pub struct ArchLinuxKernels(pub Vec<String>);

impl Default for ArchLinuxKernels {
    fn default() -> Self {
        Self(vec!["linux".to_string()])
    }
}

impl Prompt for ArchLinuxKernels {}

/// Available audio servers.
#[derive(Clone, Serialize, Deserialize, Debug, Default)]
#[serde(rename_all = "snake_case")]
pub enum ArchLinuxAudio {
    #[default]
    Pipewire,
    Pulseaudio,
}

impl Prompt for ArchLinuxAudio {}

/// Desktop environment / window manager profile.
#[derive(Clone, Serialize, Deserialize, Validate, Debug, SmartDefault)]
pub struct ArchLinuxProfile {
    /// Profile name: "minimal", "server", "xorg", or a desktop (e.g. "gnome",
    /// "kde", "sway", "i3", "xfce", or any other by archinstall's name for it)
    pub name: String,
    /// What to install of the "server" profile (e.g. "sshd", "Docker"), or more
    /// desktops
    #[serde(default)]
    pub details: Vec<String>,
    /// Graphics driver to install (e.g. "All open-source",
    /// "Intel (open-source)", "AMD / ATI (open-source)")
    pub gfx_driver: Option<String>,
    /// Display manager / greeter (e.g. "sddm", "gdm", "lightdm-gtk-greeter")
    pub greeter: Option<String>,
}

impl Prompt for ArchLinuxProfile {}

/// Bootloader selection.
#[derive(Clone, Serialize, Deserialize, Debug, Default)]
#[serde(rename_all = "snake_case")]
pub enum ArchLinuxBootloaderKind {
    #[default]
    Grub,
    Systemd,
}

impl Prompt for ArchLinuxBootloaderKind {}

#[derive(Clone, Serialize, Deserialize, Validate, Debug, SmartDefault)]
pub struct ArchLinuxBootloader {
    #[default(ArchLinuxBootloaderKind::Grub)]
    pub kind: ArchLinuxBootloaderKind,
    /// Install as a unified kernel image (UKI)
    #[default(false)]
    pub uki: bool,
    /// Install to removable media path (EFI/BOOT/BOOTX64.EFI).
    /// Defaults to true so images boot on hardware with no pre-existing NVRAM entries.
    #[default(true)]
    pub removable: bool,
}

impl Prompt for ArchLinuxBootloader {}

/// Swap configuration.
#[derive(Clone, Serialize, Deserialize, Validate, Debug, SmartDefault)]
pub struct ArchLinuxSwap {
    #[default(false)]
    pub enabled: bool,
    /// Compression algorithm for zram swap (e.g. "zstd", "lz4")
    #[default("zstd".to_string())]
    pub algorithm: String,
}

impl Prompt for ArchLinuxSwap {}

/// Number of parallel pacman downloads (0 = pacman default).
#[derive(Clone, Serialize, Deserialize, Debug, Default)]
pub struct ArchLinuxParallelDownloads(pub u32);

impl Prompt for ArchLinuxParallelDownloads {}

/// Path to an existing archinstall config JSON to merge with the generated config.
#[derive(Clone, Serialize, Deserialize, Debug)]
pub struct ArchLinuxConfigPath(pub PathBuf);

impl ArchLinuxConfigPath {
    /// Read the config from the directory of the config it's named in.
    fn load(&self, context_dir: &Path) -> Result<serde_json::Value> {
        let read = || -> Result<_> {
            let json = std::fs::read(context_dir.join(&self.0))?;
            Ok(serde_json::from_slice(&json)?)
        };
        read().with_context(|| {
            format!(
                "Failed to read the archinstall config '{}', which has to be in the build \
                 context (its path is relative to the config)",
                self.0.display()
            )
        })
    }
}

impl Prompt for ArchLinuxConfigPath {}
