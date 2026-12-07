use crate::boot::{
    EspInfo, UKI_EFI_PATH, describe_boot_entry, goldboot_efi_path, register_boot_entry,
};
use anyhow::{Context, Result, bail};
use console::Style;
use dialoguer::{Confirm, theme::ColorfulTheme};
use std::{
    io::IsTerminal,
    path::{Path, PathBuf},
    process::ExitCode,
};
use tracing::warn;

use super::registry::RemoteImage;

/// An image to place on the ESP next to goldboot.efi.
enum Included {
    /// A `.gb` file on this machine
    File(PathBuf),
    /// An image downloaded from the registry
    Registry(RemoteImage),
}

impl Included {
    fn file_name(&self) -> String {
        match self {
            Included::File(path) => path.file_name().unwrap().to_string_lossy().to_string(),
            Included::Registry(image) => format!("{}-{}.gb", image.name, image.tag),
        }
    }

    fn describe(&self) -> String {
        match self {
            Included::File(path) => path.display().to_string(),
            Included::Registry(image) => format!("{}:{} (registry)", image.name, image.tag),
        }
    }

    fn install(&self, dest: &Path) -> Result<()> {
        match self {
            Included::File(path) => {
                std::fs::copy(path, dest)?;
            }
            Included::Registry(image) => {
                image.client.pull_to_file(&image.name, &image.tag, dest)?;
            }
        }
        Ok(())
    }
}

pub fn run(
    dest: &str,
    include: &[String],
    dryrun: bool,
    takeover: bool,
    registry: &super::RegistryArgs,
) -> Result<ExitCode> {
    let theme = ColorfulTheme {
        values_style: Style::new().yellow().dim(),
        ..ColorfulTheme::default()
    };

    // If we're not root, ask for confirmation and re-invoke with sudo
    if !dryrun && !whoami::username().map(|u| u == "root").unwrap_or(false) {
        if !Confirm::with_theme(&theme)
            .with_prompt("Root privileges are required. Re-invoke with sudo?")
            .interact()?
        {
            return Ok(ExitCode::FAILURE);
        }

        let status = crate::sudo::reinvoke().context("Failed to run sudo")?;
        return Ok(ExitCode::from(status.code().unwrap_or(1) as u8));
    }

    if !dryrun && !Path::new(dest).exists() {
        bail!("Destination path {dest} does not exist");
    }

    if !dryrun && !is_efi_partition(dest) {
        bail!(
            "Destination path {dest} is not a mounted EFI partition (must be vfat with EFI System Partition type)"
        );
    }

    // Gather all requested images
    let mut images: Vec<Included> = Vec::new();

    let efi_src = goldboot_efi_path();
    if !dryrun && !efi_src.exists() {
        bail!(
            "goldboot.efi not found at {} (set $GOLDBOOT_EFI to override its location)",
            efi_src.display()
        );
    }

    // Find any explicitly requested images: files on this machine,
    // or references to images on the registry.
    for reference in include {
        if Path::new(reference).is_file() {
            images.push(Included::File(PathBuf::from(reference)));
            continue;
        }
        images.push(Included::Registry(
            RemoteImage::resolve(reference, registry)
                .with_context(|| format!("Failed to find image {reference}"))?,
        ));
    }

    let gb_dir = Path::new(dest).join("goldboot");
    let efi_dest = if takeover {
        #[cfg(target_arch = "aarch64")]
        let name = "BOOTAA64.EFI";
        #[cfg(not(target_arch = "aarch64"))]
        let name = "BOOTX64.EFI";
        Path::new(dest).join("EFI/BOOT").join(name)
    } else {
        gb_dir.join("goldboot.efi")
    };

    // Build a plan description shared by --dryrun and the TTY confirmation prompt.
    let mut plan_lines: Vec<String> = Vec::new();
    plan_lines.push("Files that would be written:".to_owned());
    plan_lines.push(format!(
        "  {} -> {}  ({})",
        efi_src.display(),
        efi_dest.display(),
        if efi_dest.exists() {
            "overwrite"
        } else {
            "new"
        }
    ));
    for image in &images {
        let dest_path = gb_dir.join(image.file_name());
        plan_lines.push(format!(
            "  {} -> {}  ({})",
            image.describe(),
            dest_path.display(),
            if dest_path.exists() {
                "overwrite"
            } else {
                "new"
            }
        ));
    }
    if dest == "/boot" {
        plan_lines.push(String::new());
        plan_lines.push("EFI variables that would be changed:".to_owned());
        let description = match esp_from_boot_mount() {
            Ok(esp) => {
                describe_boot_entry(&esp, "goldboot", UKI_EFI_PATH, true).unwrap_or_else(|err| {
                    format!("  (could not determine EFI variable changes: {err})")
                })
            }
            Err(err) => {
                format!("  (could not determine EFI variable changes: {err})")
            }
        };
        plan_lines.push(description);
    }

    if dryrun {
        println!("Dry run — no changes will be made.\n");
        for line in &plan_lines {
            println!("{line}");
        }
        return Ok(ExitCode::SUCCESS);
    }

    if std::io::stdout().is_terminal() {
        for line in &plan_lines {
            println!("{line}");
        }
        println!();
        if !Confirm::with_theme(&theme)
            .with_prompt("Proceed with installation?")
            .interact()?
        {
            return Ok(ExitCode::FAILURE);
        }
    }

    // Create directories
    std::fs::create_dir_all(&gb_dir).context("Failed to create goldboot directory")?;
    if takeover {
        std::fs::create_dir_all(Path::new(dest).join("EFI/BOOT"))
            .context("Failed to create EFI/BOOT directory")?;
    }

    // Copy goldboot.efi to the EFI boot location
    std::fs::copy(&efi_src, &efi_dest)
        .with_context(|| format!("Failed to copy EFI binary to {}", efi_dest.display()))?;

    // Copy .gb image files to goldboot directory
    for image in &images {
        let dest_path = gb_dir.join(image.file_name());
        image
            .install(&dest_path)
            .with_context(|| format!("Failed to copy image to {}", dest_path.display()))?;
    }

    // When installing to /boot (non-takeover), set BootNext so the firmware boots
    // goldboot.efi on the next reboot. Takeover mode doesn't need this because
    // EFI/BOOT/BOOTX64.EFI is already the firmware's default fallback path.
    if !takeover && dest == "/boot" {
        match esp_from_boot_mount() {
            Ok(esp) => {
                if let Err(err) = register_boot_entry(&esp, "goldboot", UKI_EFI_PATH, true) {
                    warn!(error = ?err, "Failed to set BootNext EFI variable; boot entry must be created manually");
                }
            }
            Err(err) => {
                warn!(error = ?err, "Failed to discover ESP from /boot mount; BootNext not set");
            }
        }
    }

    Ok(ExitCode::SUCCESS)
}

/// Build an [`EspInfo`] for the partition currently mounted at `/boot`. Used
/// by the `install` command, which writes goldboot.efi onto the running
/// system's ESP rather than a freshly-deployed disk. The partition is found
/// through sysfs and read from its disk's GPT, like the ESPs of deployed disks.
fn esp_from_boot_mount() -> Result<EspInfo> {
    use std::os::unix::fs::MetadataExt;

    let dev = std::fs::metadata("/boot")?.dev();
    if dev == std::fs::metadata("/")?.dev() {
        bail!("/boot is not a separate mount point");
    }

    // A partition's sysfs directory sits in its disk's
    let part = std::fs::canonicalize(format!(
        "/sys/dev/block/{}:{}",
        libc::major(dev),
        libc::minor(dev)
    ))
    .context("/boot is not on a block device")?;
    let number: u32 = std::fs::read_to_string(part.join("partition"))
        .context("/boot is not on a disk partition")?
        .trim()
        .parse()?;
    let disk = Path::new("/dev").join(
        part.parent()
            .and_then(Path::file_name)
            .context("/boot's partition has no disk")?,
    );

    let gpt = crate::gpt::read_gpt(&mut std::fs::File::open(&disk)?)?
        .with_context(|| format!("{} has no GPT", disk.display()))?;
    let entry = gpt
        .entries
        .iter()
        .find(|e| e.index == number)
        .with_context(|| format!("{} has no partition {number}", disk.display()))?;
    Ok(entry.into())
}

/// Return true if `path` is a mount point whose filesystem type is `vfat`.
///
/// Uses [`sysinfo::Disks`] to enumerate active mounts and checks that the
/// entry whose mount point matches `path` reports a `vfat` filesystem — the
/// required type for an EFI System Partition.
fn is_efi_partition(path: &str) -> bool {
    use sysinfo::Disks;

    let target = Path::new(path);
    Disks::new_with_refreshed_list().is_ok_and(|disks| {
        disks
            .iter()
            .any(|d| d.mount_point() == target && d.file_system().eq_ignore_ascii_case("vfat"))
    })
}
