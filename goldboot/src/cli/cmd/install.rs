use crate::boot::{
    DEFAULT_EFI_PATH, UKI_EFI_PATH, add_to_boot_order, describe_boot_entry, goldboot_efi_path,
    register_boot_entry,
};
use crate::gpt::PartitionEntry;
use anyhow::{Context, Result, anyhow, bail};
use dialoguer::Confirm;
use indicatif::BinaryBytes;
use std::{
    io::IsTerminal,
    path::{Path, PathBuf},
    process::ExitCode,
};

use super::registry::{RemoteImage, write_file};

/// The largest file a FAT filesystem can hold.
const FAT_MAX_FILE_SIZE: u64 = u32::MAX as u64;

/// Where a machine mounts the ESP it boots from.
const SYSTEM_ESPS: [&str; 3] = ["/boot", "/boot/efi", "/efi"];

/// Where a file to place on the ESP comes from.
enum Source {
    /// A file on this machine
    File(PathBuf),
    /// An image downloaded from the registry
    Registry(RemoteImage),
}

/// A file to place on the ESP.
struct InstallFile {
    source: Source,
    size: u64,
    dest: PathBuf,
}

impl InstallFile {
    fn local(source: PathBuf, dest: PathBuf) -> Result<Self> {
        let size = std::fs::metadata(&source)
            .with_context(|| format!("Failed to read {}", source.display()))?
            .len();
        Ok(Self {
            source: Source::File(source),
            size,
            dest,
        })
    }

    /// The image `reference` names, to place in `dir`: a file on this
    /// machine, or else an image on the registry.
    fn image(reference: &str, dir: &Path, registry: &super::RegistryArgs) -> Result<Self> {
        let path = Path::new(reference);
        if path.is_file() {
            let dest = dir.join(path.file_name().unwrap());
            return Self::local(path.to_path_buf(), dest);
        }
        let image = RemoteImage::resolve(reference, registry)?;
        Ok(Self {
            size: image.file_size()?,
            dest: dir.join(format!("{}-{}.gb", image.name, image.tag)),
            source: Source::Registry(image),
        })
    }

    fn describe(&self) -> String {
        match &self.source {
            Source::File(path) => path.display().to_string(),
            Source::Registry(image) => format!("{}:{} (registry)", image.name, image.tag),
        }
    }

    /// Whether the file to install is the very one it would replace.
    fn is_in_place(&self) -> bool {
        match (&self.source, self.dest.canonicalize()) {
            (Source::File(path), Ok(dest)) => path.canonicalize().is_ok_and(|path| path == dest),
            _ => false,
        }
    }

    /// The size of the file this one replaces.
    fn replaced_size(&self) -> u64 {
        std::fs::metadata(&self.dest).map_or(0, |m| m.len())
    }

    fn install(&self) -> Result<()> {
        if let Some(parent) = self.dest.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("Failed to create {}", parent.display()))?;
        }
        write_file(&self.dest, |partial| match &self.source {
            Source::File(path) => {
                std::fs::copy(path, partial)?;
                Ok(())
            }
            Source::Registry(image) => image.client.pull_to_file(&image.name, &image.tag, partial),
        })
        .with_context(|| format!("Failed to copy {} to the ESP", self.describe()))
    }
}

/// Check that an ESP with `free` bytes available can hold all of `files`.
fn check_space(files: &[InstallFile], free: u64) -> Result<()> {
    if let Some(file) = files.iter().find(|f| f.size > FAT_MAX_FILE_SIZE) {
        bail!(
            "{} is {}, but an EFI partition can't hold files of 4 GiB or more",
            file.describe(),
            BinaryBytes(file.size)
        );
    }
    let needed: u64 = files.iter().map(|f| f.size).sum();
    let available = free + files.iter().map(InstallFile::replaced_size).sum::<u64>();
    if needed > available {
        bail!(
            "Not enough space on the EFI partition: {} needed, {} available",
            BinaryBytes(needed),
            BinaryBytes(available)
        );
    }
    Ok(())
}

/// Write `files` to an ESP with `free` bytes available. The files they replace
/// stay until each new one is complete, unless there's no space for both.
fn install_files(files: &[InstallFile], free: u64) -> Result<()> {
    if files.iter().map(|f| f.size).sum::<u64>() > free {
        for file in files.iter().filter(|f| f.dest.exists()) {
            std::fs::remove_file(&file.dest)
                .with_context(|| format!("Failed to replace {}", file.dest.display()))?;
        }
    }
    files.iter().try_for_each(InstallFile::install)
}

pub fn run(
    dest: &str,
    include: &[String],
    dryrun: bool,
    takeover: bool,
    registry: &super::RegistryArgs,
) -> Result<ExitCode> {
    let theme = super::init::theme();

    // If we're not root, ask for confirmation and re-invoke with sudo
    if !dryrun && !crate::sudo::is_root() {
        if !Confirm::with_theme(&theme)
            .with_prompt("Root privileges are required. Re-invoke with sudo?")
            .interact()?
        {
            return Ok(ExitCode::FAILURE);
        }

        let status = crate::sudo::reinvoke(std::env::args_os().skip(1), &[])
            .context("Failed to run sudo")?;
        return Ok(ExitCode::from(status.code().unwrap_or(1) as u8));
    }

    // Resolved, so `/boot/` and relative paths are found among the mounts
    let dest = match Path::new(dest).canonicalize() {
        Ok(dest) => dest,
        Err(_) if dryrun => PathBuf::from(dest),
        Err(_) => bail!("Destination path {dest} does not exist"),
    };

    let free = efi_partition_space(&dest);
    if !dryrun && free.is_none() {
        bail!(
            "Destination path {} is not a mounted EFI partition (must be vfat with EFI System Partition type)",
            dest.display()
        );
    }

    let efi_src = goldboot_efi_path();
    if !dryrun && !efi_src.exists() {
        bail!(
            "goldboot.efi not found at {} (set $GOLDBOOT_EFI to override its location)",
            efi_src.display()
        );
    }

    // Firmware boots a disk it has no entry for from the default path. That's
    // the only way to boot a drive that's plugged into another machine; on this
    // machine's own disks (a USB disk can be one) that path may be taken, so
    // goldboot gets an entry.
    let sysfs = mounted_device(&dest);
    let portable = !SYSTEM_ESPS.iter().any(|esp| dest == Path::new(esp))
        && sysfs.as_deref().is_ok_and(is_portable);
    let efi_dest = dest.join(if takeover || portable {
        DEFAULT_EFI_PATH.trim_start_matches('\\').replace('\\', "/")
    } else {
        "goldboot/goldboot.efi".into()
    });
    if portable && !takeover && efi_dest.exists() {
        bail!(
            "{} already exists, and a removable drive only boots from there; pass --takeover to \
             replace it",
            efi_dest.display()
        );
    }
    let gb_dir = dest.join("goldboot");

    // Every file to write: goldboot.efi first, then the images
    let mut files = vec![InstallFile {
        size: std::fs::metadata(&efi_src).map_or(0, |m| m.len()),
        source: Source::File(efi_src),
        dest: efi_dest,
    }];
    for reference in include {
        files.push(
            InstallFile::image(reference, &gb_dir, registry)
                .with_context(|| format!("Failed to find image {reference}"))?,
        );
    }
    files.retain(|file| !file.is_in_place());

    let boot_esp = (!takeover && !portable).then(|| sysfs.and_then(|dir| esp_entry(&dir)));

    if dryrun || std::io::stdout().is_terminal() {
        if dryrun {
            println!("Dry run — no changes will be made.\n");
        }
        println!("Files that would be written:");
        for file in &files {
            let state = if file.dest.exists() {
                "overwrite"
            } else {
                "new"
            };
            println!(
                "  {} -> {}  ({state}, {})",
                file.describe(),
                file.dest.display(),
                BinaryBytes(file.size)
            );
        }
        if let Some(esp) = &boot_esp {
            let description = match esp {
                Ok(esp) => describe_boot_entry(esp, "goldboot", UKI_EFI_PATH, true),
                Err(err) => Err(anyhow!("{err:#}")),
            }
            .map(|entry| format!("{entry}\n  BootOrder: goldboot at the end, unless it's in there"))
            .unwrap_or_else(|err| format!("  (could not determine EFI variable changes: {err})"));
            println!("\nEFI variables that would be changed:\n{description}");
        }
        println!();
    }

    if let Some(free) = free {
        check_space(&files, free)?;
    }
    if dryrun {
        return Ok(ExitCode::SUCCESS);
    }

    if std::io::stdout().is_terminal() {
        if !Confirm::with_theme(&theme)
            .with_prompt("Proceed with installation?")
            .interact()?
        {
            return Ok(ExitCode::FAILURE);
        }
    }

    install_files(&files, free.unwrap_or(0))?;

    if let Some(esp) = boot_esp {
        esp.and_then(|esp| register_boot_entry(&esp, "goldboot", UKI_EFI_PATH, true))
            .and_then(add_to_boot_order)
            .with_context(|| {
                format!(
                    "The files are in {}, but the firmware has no boot entry for goldboot.efi; \
                     create one by hand, or pass --takeover",
                    dest.display()
                )
            })?;
    }

    Ok(ExitCode::SUCCESS)
}

/// The sysfs directory of the block device mounted at `path`.
fn mounted_device(path: &Path) -> Result<PathBuf> {
    use nix::sys::stat::{major, minor};
    use std::os::unix::fs::MetadataExt;

    let dev = std::fs::metadata(path)
        .with_context(|| format!("Failed to read {}", path.display()))?
        .dev();
    std::fs::canonicalize(format!("/sys/dev/block/{}:{}", major(dev), minor(dev)))
        .with_context(|| format!("{} is not on a block device", path.display()))
}

/// The sysfs directory of the disk that the block device at `sysfs` is on. A
/// partition's directory sits in its disk's.
fn disk_of(sysfs: &Path) -> &Path {
    match sysfs.parent() {
        Some(disk) if sysfs.join("partition").exists() => disk,
        _ => sysfs,
    }
}

/// Whether the block device at `sysfs` is on a disk that's meant to boot other
/// machines: removable, on USB (where most disks don't say they're removable),
/// or an image file on a loop device.
fn is_portable(sysfs: &Path) -> bool {
    let disk = disk_of(sysfs);
    std::fs::read_to_string(disk.join("removable")).is_ok_and(|r| r.trim() == "1")
        || disk.join("loop").exists()
        || disk
            .components()
            .any(|c| c.as_os_str().to_string_lossy().starts_with("usb"))
}

/// The partition at `sysfs`, read from its disk's GPT like the ESPs of deployed
/// disks.
fn esp_entry(sysfs: &Path) -> Result<PartitionEntry> {
    let number: u32 = std::fs::read_to_string(sysfs.join("partition"))
        .with_context(|| format!("{} is not a disk partition", sysfs.display()))?
        .trim()
        .parse()?;
    let name = disk_of(sysfs)
        .file_name()
        .context("The partition has no disk")?;
    let disk = Path::new("/dev").join(name);

    let gpt = crate::gpt::read_gpt(&mut std::fs::File::open(&disk)?)?
        .with_context(|| format!("{} has no GPT", disk.display()))?;
    gpt.entries
        .into_iter()
        .find(|e| e.index == number)
        .with_context(|| format!("{} has no partition {number}", disk.display()))
}

/// The available space of the filesystem mounted at `path` if it's `vfat`, the
/// required type for an EFI System Partition.
fn efi_partition_space(path: &Path) -> Option<u64> {
    let disks = sysinfo::Disks::new_with_refreshed_list().ok()?;
    disks
        .iter()
        .find(|d| d.mount_point() == path && d.file_system().eq_ignore_ascii_case("vfat"))
        .map(|d| d.available_space())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A file of `size` bytes to install over one of `replaced` bytes.
    fn file(dir: &Path, name: &str, size: usize, replaced: Option<usize>) -> Result<InstallFile> {
        let (source, dest) = (dir.join(name), dir.join("esp").join(name));
        std::fs::create_dir_all(dir.join("esp"))?;
        std::fs::write(&source, vec![1; size])?;
        if let Some(replaced) = replaced {
            std::fs::write(&dest, vec![0; replaced])?;
        }
        InstallFile::local(source, dest)
    }

    #[test]
    fn space_of_replaced_files_counts() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut files = vec![
            file(dir.path(), "goldboot.efi", 100, None)?,
            file(dir.path(), "image.gb", 100, Some(80))?,
        ];
        assert!(check_space(&files, 120).is_ok());
        assert!(check_space(&files, 119).is_err());

        files[1].size = FAT_MAX_FILE_SIZE;
        assert!(check_space(&files, u64::MAX / 2).is_ok());
        files[1].size += 1;
        let error = check_space(&files, u64::MAX / 2).unwrap_err().to_string();
        assert!(error.contains("4 GiB"), "{error}");
        Ok(())
    }

    #[test]
    fn replaced_file_survives_a_failure_if_both_fit() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let image = file(dir.path(), "image.gb", 100, Some(80))?;
        std::fs::remove_file(dir.path().join("image.gb"))?;
        let files = [image];

        assert!(install_files(&files, 100).is_err());
        assert_eq!(files[0].replaced_size(), 80);

        // Without space for both, the old one has to go first
        assert!(install_files(&files, 99).is_err());
        assert_eq!(std::fs::read_dir(dir.path().join("esp"))?.count(), 0);
        Ok(())
    }

    #[test]
    fn drives_for_other_machines_are_portable() -> Result<()> {
        let dir = tempfile::tempdir()?;
        // A disk with one partition, whose directory is returned
        let disk = |path: &str, removable: &str| -> Result<PathBuf> {
            let disk = dir.path().join(path);
            let partition = disk.join("part1");
            std::fs::create_dir_all(&partition)?;
            std::fs::write(disk.join("removable"), removable)?;
            std::fs::write(partition.join("partition"), "1\n")?;
            Ok(partition)
        };
        assert!(!is_portable(&disk("pci0/nvme/nvme0/nvme0n1", "0\n")?));
        assert!(is_portable(&disk("pci0/ata1/block/sdb", "1\n")?));
        assert!(is_portable(&disk("pci0/usb2/2-1/block/sdc", "0\n")?));

        let image = disk("virtual/block/loop0", "0\n")?;
        std::fs::create_dir(disk_of(&image).join("loop"))?;
        assert!(is_portable(&image));

        // Formatted without a partition table
        assert!(is_portable(&dir.path().join("pci0/ata1/block/sdb")));
        Ok(())
    }

    #[test]
    fn a_file_already_in_place_is_recognized() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut image = file(dir.path(), "image.gb", 100, Some(80))?;
        assert!(!image.is_in_place());
        image.source = Source::File(dir.path().join("esp/../esp/image.gb"));
        assert!(image.is_in_place());
        Ok(())
    }
}
