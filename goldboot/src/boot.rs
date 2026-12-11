use anyhow::{Result, anyhow};
use efivar::{
    boot::{
        BootEntry, BootEntryAttributes, EFIHardDrive, EFIHardDriveType, FilePath, FilePathList,
    },
    efi::{Variable, VariableFlags},
};
use std::path::{Path, PathBuf};
use tracing::{info, warn};
use uuid::Uuid;

use crate::gpt::{PartitionEntry, find_esp};

/// Default EFI binary path (the removable-media fallback) for the current
/// architecture. Every properly-built bootable image populates this path on
/// the ESP, so it's a safe target for a freshly-deployed disk without having
/// to mount the ESP to discover what's actually inside.
#[cfg(target_arch = "aarch64")]
pub const DEFAULT_EFI_PATH: &str = "\\EFI\\BOOT\\BOOTAA64.EFI";
#[cfg(not(target_arch = "aarch64"))]
pub const DEFAULT_EFI_PATH: &str = "\\EFI\\BOOT\\BOOTX64.EFI";

/// Where goldboot.efi goes on an ESP, next to the images it boots.
pub const UKI_EFI_PATH: &str = "\\goldboot\\goldboot.efi";

/// Everything the firmware needs to address a single GPT partition (the ESP)
/// via an EFI_DEVICE_PATH HARD_DRIVE node.
///
/// `partition_start_lba` and `partition_size_lba` are both in logical blocks
/// (UEFI spec §10.3.5.1), not bytes.
#[derive(Clone, Debug)]
pub struct EspInfo {
    pub partition_number: u32,
    pub partition_start_lba: u64,
    pub partition_size_lba: u64,
    pub partition_guid: Uuid,
}

impl From<&PartitionEntry> for EspInfo {
    fn from(entry: &PartitionEntry) -> Self {
        Self {
            partition_number: entry.index,
            partition_start_lba: entry.first_lba,
            partition_size_lba: entry.last_lba - entry.first_lba + 1,
            partition_guid: entry.unique_guid,
        }
    }
}

fn build_file_path_list(esp: &EspInfo, efi_path: &str) -> FilePathList {
    FilePathList {
        file_path: FilePath {
            path: efi_path.to_owned(),
        },
        hard_drive: EFIHardDrive {
            partition_number: esp.partition_number,
            partition_start: esp.partition_start_lba,
            partition_size: esp.partition_size_lba,
            partition_sig: esp.partition_guid,
            format: 0x02,
            sig_type: EFIHardDriveType::Gpt,
        },
    }
}

/// `efivar::system()` panics when there's no EFI variable store, so check
/// for one first.
fn efi_vars() -> Result<Box<dyn efivar::VarManager>> {
    if !Path::new("/sys/firmware/efi/efivars").exists() {
        return Err(anyhow!("This machine wasn't booted with UEFI"));
    }
    Ok(efivar::system())
}

/// Find an existing Boot#### entry whose description matches `description` and
/// return its ID, or pick a free slot starting at 0x0100. Every `Boot####`
/// variable counts, not only those in `BootOrder`.
fn pick_boot_id(manager: &dyn efivar::VarManager, description: &str) -> Result<(u16, bool)> {
    let mut used: std::collections::HashSet<u16> = manager
        .get_boot_order()
        .unwrap_or_default()
        .into_iter()
        .collect();
    if let Ok(vars) = manager.get_all_vars() {
        used.extend(
            vars.filter(|var| var.vendor().is_efi())
                .filter_map(|var| var.boot_var_id()),
        );
    }

    let mut ids: Vec<u16> = used.iter().copied().collect();
    ids.sort_unstable();
    for id in ids {
        let var = Variable::new(&format!("Boot{:04X}", id));
        if let Ok((data, _)) = manager.read(&var)
            && let Ok(entry) = BootEntry::parse(data)
            && entry.description == description
        {
            return Ok((id, true));
        }
    }

    let new_id = (0x0100u16..=0xFFFF)
        .find(|id| !used.contains(id))
        .ok_or_else(|| anyhow!("No free boot entry slots"))?;
    Ok((new_id, false))
}

/// Create or overwrite the `Boot####` entry described by `description` to
/// point at `efi_path` on `esp`. With `boot_next`, also set `BootNext` to it
/// so the firmware boots it on the next power cycle.
///
/// Returns the boot entry ID that was written.
pub fn register_boot_entry(
    esp: &EspInfo,
    description: &str,
    efi_path: &str,
    boot_next: bool,
) -> Result<u16> {
    let file_path_list = build_file_path_list(esp, efi_path);
    let entry = BootEntry {
        attributes: BootEntryAttributes::LOAD_OPTION_ACTIVE,
        description: description.to_owned(),
        file_path_list: Some(file_path_list),
        optional_data: vec![],
    };

    let mut manager = efi_vars()?;
    let (boot_id, _existing) = pick_boot_id(&*manager, description)?;
    manager.add_boot_entry(boot_id, entry)?;

    if boot_next {
        write_boot_next(&mut *manager, boot_id)?;
    }

    info!(
        boot_id = format!("Boot{:04X}", boot_id),
        path = efi_path,
        boot_next,
        "Registered EFI boot entry"
    );

    Ok(boot_id)
}

fn write_boot_next(manager: &mut dyn efivar::VarManager, boot_id: u16) -> Result<()> {
    manager.write(
        &Variable::new("BootNext"),
        VariableFlags::NON_VOLATILE
            | VariableFlags::BOOTSERVICE_ACCESS
            | VariableFlags::RUNTIME_ACCESS,
        &boot_id.to_le_bytes(),
    )?;
    Ok(())
}

/// Set `BootNext` so the firmware boots the existing `Boot####` entry
/// `boot_id` on the next power cycle, without changing `BootOrder`.
pub fn set_boot_next(boot_id: u16) -> Result<()> {
    write_boot_next(&mut *efi_vars()?, boot_id)?;
    info!(boot_id = format!("Boot{:04X}", boot_id), "Set BootNext");
    Ok(())
}

/// Add a boot entry to the end of `BootOrder`, if it isn't there yet, so
/// firmware menus list it without it becoming the default.
pub fn add_to_boot_order(boot_id: u16) -> Result<()> {
    let mut manager = efi_vars()?;
    let mut order = manager.get_boot_order().unwrap_or_default();
    if !order.contains(&boot_id) {
        order.push(boot_id);
        manager.set_boot_order(order)?;
    }
    Ok(())
}

/// Point a `goldboot` boot entry at [`DEFAULT_EFI_PATH`] on the ESP of the
/// freshly-deployed disk at `device`, and set `BootNext` to it. Failures are
/// logged rather than returned: the image is already written, and the entry
/// can be created by hand.
pub fn register_deployed_boot_entry(device: &Path) {
    match find_esp(device) {
        Ok(Some(esp)) => {
            if let Err(err) =
                register_boot_entry(&(&esp).into(), "goldboot", DEFAULT_EFI_PATH, true)
            {
                warn!(error = ?err, "Failed to register EFI boot entry");
            }
        }
        Ok(None) => info!("Skipping boot entry: no ESP found in GPT"),
        Err(err) => warn!(error = ?err, "Failed to read GPT for ESP discovery"),
    }
}

/// Describe what [`register_boot_entry`] would do, without writing anything.
pub fn describe_boot_entry(
    esp: &EspInfo,
    description: &str,
    efi_path: &str,
    boot_next: bool,
) -> Result<String> {
    let file_path_list = build_file_path_list(esp, efi_path);
    let manager = efi_vars()?;
    let (boot_id, existing) = pick_boot_id(&*manager, description)?;
    let action = if existing {
        "overwrite existing"
    } else {
        "create new"
    };
    let mut text = format!("  Boot{boot_id:04X}  ({action})  {description}  {file_path_list}");
    if boot_next {
        text.push_str(&format!("\n  BootNext = Boot{boot_id:04X}"));
    }
    Ok(text)
}

/// Where goldboot.efi is installed on this machine, whether or not it's
/// there.
pub fn goldboot_efi_path() -> PathBuf {
    match std::env::var("GOLDBOOT_EFI") {
        Ok(path) => PathBuf::from(path),
        Err(_) => PathBuf::from("/var/lib/goldboot/goldboot.efi"),
    }
}

/// The ESP of the disk at `device`, which must have one.
fn esp_of(device: &Path) -> Result<PartitionEntry> {
    find_esp(device)?.ok_or_else(|| anyhow!("{} has no EFI system partition", device.display()))
}

/// Add a boot entry named `description` for [`DEFAULT_EFI_PATH`] on the ESP
/// of the disk at `device` to the end of `BootOrder`, leaving `BootNext`
/// alone.
pub fn install_boot_entry(device: &Path, description: &str) -> Result<u16> {
    let esp = esp_of(device)?;
    let boot_id = register_boot_entry(&(&esp).into(), description, DEFAULT_EFI_PATH, false)?;
    add_to_boot_order(boot_id)?;
    Ok(boot_id)
}

/// A goldboot.efi to copy onto a disk.
#[cfg(any(feature = "ui", test))]
#[derive(Debug, Clone)]
pub enum UkiSource {
    /// A file on this machine
    File(PathBuf),
    /// A file on an ESP, where this goldboot.efi was booted from
    #[cfg(feature = "uki")]
    Esp {
        disk: PathBuf,
        partition: PartitionEntry,
        path: String,
    },
}

#[cfg(any(feature = "ui", test))]
impl UkiSource {
    fn read(&self) -> Result<Vec<u8>> {
        match self {
            UkiSource::File(path) => Ok(std::fs::read(path)?),
            #[cfg(feature = "uki")]
            UkiSource::Esp {
                disk,
                partition,
                path,
            } => {
                let mut disk = std::fs::File::open(disk)?;
                read_from_esp(&mut disk, partition, path)
            }
        }
    }
}

/// Find a goldboot.efi to install: the one at [`goldboot_efi_path`], or in
/// UKI mode the one this machine booted.
#[cfg(feature = "ui")]
pub fn find_goldboot_efi() -> Option<UkiSource> {
    let path = goldboot_efi_path();
    if path.is_file() {
        return Some(UkiSource::File(path));
    }
    #[cfg(feature = "uki")]
    if let Some(source) = find_booted_uki() {
        return Some(source);
    }
    None
}

/// Find the goldboot.efi this machine booted, at the places `goldboot install`
/// puts it on the ESP systemd-stub says it was loaded from.
#[cfg(feature = "uki")]
fn find_booted_uki() -> Option<UkiSource> {
    let partuuid = crate::boot_scan::own_esp_partuuid()?;
    for device in crate::gui::state::scan_block_devices() {
        let disk = PathBuf::from(format!("/dev/{}", device.name));
        let Ok(mut file) = std::fs::File::open(&disk) else {
            continue;
        };
        let Ok(Some(gpt)) = crate::gpt::read_gpt(&mut file) else {
            continue;
        };
        let Some(partition) = gpt.entries.into_iter().find(|e| e.unique_guid == partuuid) else {
            continue;
        };
        for path in [UKI_EFI_PATH, DEFAULT_EFI_PATH] {
            if read_from_esp(&mut file, &partition, path).is_ok() {
                return Some(UkiSource::Esp {
                    disk,
                    partition,
                    path: path.to_string(),
                });
            }
        }
        return None;
    }
    None
}

/// Copy goldboot.efi onto the ESP of the disk at `device`, add a `goldboot`
/// boot entry for it to the end of `BootOrder`, and set `BootNext` to it.
#[cfg(feature = "ui")]
pub fn install_uki(device: &Path, source: &UkiSource) -> Result<u16> {
    let esp = esp_of(device)?;
    let data = source.read()?;
    let mut disk = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(device)?;
    write_to_esp(&mut disk, &esp, UKI_EFI_PATH, &data)?;
    disk.sync_all()?;
    drop(disk);
    let boot_id = register_boot_entry(&(&esp).into(), "goldboot", UKI_EFI_PATH, true)?;
    add_to_boot_order(boot_id)?;
    Ok(boot_id)
}

/// The path components of an EFI path like `\goldboot\goldboot.efi`.
#[cfg(any(feature = "ui", test))]
fn efi_path_components(path: &str) -> Vec<&str> {
    path.split('\\').filter(|c| !c.is_empty()).collect()
}

/// Open the FAT filesystem in `esp`.
#[cfg(any(feature = "ui", test))]
pub(crate) fn open_esp<S: std::io::Read + std::io::Write + std::io::Seek>(
    disk: S,
    esp: &PartitionEntry,
) -> Result<fatfs::FileSystem<fscommon::BufStream<fscommon::StreamSlice<S>>>> {
    let slice = fscommon::StreamSlice::new(disk, esp.first_lba * 512, (esp.last_lba + 1) * 512)?;
    fatfs::FileSystem::new(fscommon::BufStream::new(slice), fatfs::FsOptions::new())
        .map_err(|e| anyhow!("Failed to open the EFI system partition: {e}"))
}

/// Read a file from the FAT filesystem in `esp`. The `Write` bound comes from
/// `fatfs`; nothing is written.
#[cfg(any(feature = "uki", test))]
fn read_from_esp<S: std::io::Read + std::io::Write + std::io::Seek>(
    disk: &mut S,
    esp: &PartitionEntry,
    path: &str,
) -> Result<Vec<u8>> {
    use std::io::Read;

    let fs = open_esp(disk, esp)?;
    let mut data = Vec::new();
    fs.root_dir()
        .open_file(&efi_path_components(path).join("/"))?
        .read_to_end(&mut data)?;
    Ok(data)
}

/// Write `data` to `path` in the FAT filesystem in `esp`, creating its
/// directories and replacing the file if it's already there.
#[cfg(any(feature = "ui", test))]
fn write_to_esp<S: std::io::Read + std::io::Write + std::io::Seek>(
    disk: &mut S,
    esp: &PartitionEntry,
    path: &str,
    data: &[u8],
) -> Result<()> {
    use std::io::{Seek, SeekFrom, Write};

    let components = efi_path_components(path);
    let (file_name, dirs) = components
        .split_last()
        .ok_or_else(|| anyhow!("Empty EFI path"))?;

    let fs = open_esp(disk, esp)?;
    {
        let mut dir = fs.root_dir();
        for component in dirs {
            dir = dir.create_dir(component)?;
        }

        // Make sure it fits, counting the space of the file it replaces
        let stats = fs.stats()?;
        let cluster = stats.cluster_size() as u64;
        let existing = match dir.open_file(file_name) {
            Ok(mut file) => file.seek(SeekFrom::End(0))?,
            Err(_) => 0,
        };
        let available =
            stats.free_clusters() as u64 * cluster + existing.div_ceil(cluster) * cluster;
        let needed = (data.len() as u64).div_ceil(cluster) * cluster;
        if needed > available {
            return Err(anyhow!(
                "Not enough space on the EFI system partition for {path}: {needed} bytes needed, {available} available"
            ));
        }

        let mut file = dir.create_file(file_name)?;
        file.truncate()?;
        file.write_all(data)?;
        file.flush()?;
    }
    fs.unmount()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gpt::{ESP_TYPE_GUID, write_gpt};
    use std::io::Cursor;

    const MIB: u64 = 1024 * 1024;

    fn disk_with_esp() -> Result<(Cursor<Vec<u8>>, PartitionEntry)> {
        let disk_size = 8 * MIB;
        let esp = PartitionEntry {
            index: 1,
            type_guid: ESP_TYPE_GUID,
            unique_guid: Uuid::new_v4(),
            first_lba: 2048,
            last_lba: 2048 + 4 * MIB / 512 - 1,
            attributes: 0,
            name: "esp".into(),
        };
        let mut disk = Cursor::new(vec![0u8; disk_size as usize]);
        write_gpt(&mut disk, disk_size, std::slice::from_ref(&esp))?;
        {
            let mut slice = fscommon::StreamSlice::new(
                &mut disk,
                esp.first_lba * 512,
                (esp.last_lba + 1) * 512,
            )?;
            fatfs::format_volume(&mut slice, fatfs::FormatVolumeOptions::new())?;
        }
        Ok((disk, esp))
    }

    #[test]
    fn writes_and_replaces_files_on_an_esp() -> Result<()> {
        let (mut disk, esp) = disk_with_esp()?;

        write_to_esp(&mut disk, &esp, UKI_EFI_PATH, b"first version")?;
        assert_eq!(
            read_from_esp(&mut disk, &esp, UKI_EFI_PATH)?,
            b"first version"
        );

        write_to_esp(&mut disk, &esp, UKI_EFI_PATH, b"second")?;
        assert_eq!(read_from_esp(&mut disk, &esp, UKI_EFI_PATH)?, b"second");
        // FAT names are case-insensitive
        assert_eq!(
            read_from_esp(&mut disk, &esp, "\\GOLDBOOT\\GOLDBOOT.EFI")?,
            b"second"
        );
        Ok(())
    }

    #[test]
    fn refuses_files_that_dont_fit() -> Result<()> {
        let (mut disk, esp) = disk_with_esp()?;
        let too_big = vec![0u8; 5 * MIB as usize];
        assert!(write_to_esp(&mut disk, &esp, UKI_EFI_PATH, &too_big).is_err());
        Ok(())
    }

    #[test]
    fn reads_uki_sources() -> Result<()> {
        let file = tempfile::NamedTempFile::new()?;
        std::fs::write(file.path(), b"uki")?;
        assert_eq!(UkiSource::File(file.path().into()).read()?, b"uki");
        Ok(())
    }
}
