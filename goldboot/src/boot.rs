use anyhow::{Result, anyhow};
use fscommon::{BufStream, StreamSlice};
use std::{
    collections::BTreeSet,
    io::{Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
};
use tracing::info;

use crate::efi::{
    EFI_GLOBAL_VENDOR, LoadOption, disk_load_option, efivars, read_u16s, read_var, write_var,
};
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

/// Find an existing Boot#### entry whose description matches `description` and
/// return its ID, or pick a free slot starting at 0x0100. Every `Boot####`
/// variable counts, not only those in `BootOrder`.
fn pick_boot_id(efivars: &Path, description: &str) -> Result<(u16, bool)> {
    let mut used: BTreeSet<u16> = read_u16s(efivars, "BootOrder").into_iter().collect();
    for file in std::fs::read_dir(efivars)? {
        let name = file?.file_name();
        used.extend(
            name.to_str()
                .and_then(|name| name.strip_suffix(EFI_GLOBAL_VENDOR)?.strip_prefix("Boot"))
                .and_then(|id| u16::from_str_radix(id.strip_suffix('-')?, 16).ok()),
        );
    }

    for &id in &used {
        let entry = read_var(efivars, &format!("Boot{id:04X}"), EFI_GLOBAL_VENDOR)
            .and_then(|data| LoadOption::parse(&data));
        if entry.is_some_and(|entry| entry.description == description) {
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
    esp: &PartitionEntry,
    description: &str,
    efi_path: &str,
    boot_next: bool,
) -> Result<u16> {
    let efivars = efivars()?;
    let (boot_id, _existing) = pick_boot_id(efivars, description)?;
    let entry = disk_load_option(description, esp, efi_path);
    write_var(efivars, &format!("Boot{boot_id:04X}"), &entry)?;

    if boot_next {
        write_var(efivars, "BootNext", &boot_id.to_le_bytes())?;
    }

    info!(
        boot_id = format!("Boot{:04X}", boot_id),
        path = efi_path,
        boot_next,
        "Registered EFI boot entry"
    );

    Ok(boot_id)
}

/// Set `BootNext` so the firmware boots the existing `Boot####` entry
/// `boot_id` on the next power cycle, without changing `BootOrder`.
pub fn set_boot_next(boot_id: u16) -> Result<()> {
    write_var(efivars()?, "BootNext", &boot_id.to_le_bytes())?;
    info!(boot_id = format!("Boot{:04X}", boot_id), "Set BootNext");
    Ok(())
}

/// Add a boot entry to the end of `BootOrder`, if it isn't there yet, so
/// firmware menus list it without it becoming the default.
pub fn add_to_boot_order(boot_id: u16) -> Result<()> {
    let efivars = efivars()?;
    let mut order = read_u16s(efivars, "BootOrder");
    if !order.contains(&boot_id) {
        order.push(boot_id);
        let order: Vec<u8> = order.into_iter().flat_map(u16::to_le_bytes).collect();
        write_var(efivars, "BootOrder", &order)?;
    }
    Ok(())
}

/// Point a `goldboot` boot entry at [`DEFAULT_EFI_PATH`] on the ESP of the
/// freshly-deployed disk at `device`, and set `BootNext` to it.
pub fn register_deployed_boot_entry(device: &Path) -> Result<u16> {
    register_boot_entry(&esp_of(device)?, "goldboot", DEFAULT_EFI_PATH, true)
}

/// Describe what [`register_boot_entry`] would do, without writing anything.
pub fn describe_boot_entry(
    esp: &PartitionEntry,
    description: &str,
    efi_path: &str,
    boot_next: bool,
) -> Result<String> {
    let (boot_id, existing) = pick_boot_id(efivars()?, description)?;
    let action = if existing {
        "overwrite existing"
    } else {
        "create new"
    };
    let mut text = format!(
        "  Boot{boot_id:04X}  ({action})  {description}  HD({},GPT,{})/File({efi_path})",
        esp.index, esp.unique_guid
    );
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
    let boot_id = register_boot_entry(&esp, description, DEFAULT_EFI_PATH, false)?;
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
    let (name, mut disk, partition) =
        crate::boot_scan::gpt_disks().find_map(|(name, disk, gpt)| {
            let partition = gpt
                .entries
                .into_iter()
                .find(|e| e.unique_guid == partuuid)?;
            Some((name, disk, partition))
        })?;
    let path = [UKI_EFI_PATH, DEFAULT_EFI_PATH]
        .into_iter()
        .find(|path| read_from_esp(&mut disk, &partition, path).is_ok())?;
    Some(UkiSource::Esp {
        disk: PathBuf::from(format!("/dev/{name}")),
        partition,
        path: path.to_string(),
    })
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
    let boot_id = register_boot_entry(&esp, "goldboot", UKI_EFI_PATH, true)?;
    add_to_boot_order(boot_id)?;
    Ok(boot_id)
}

/// The path components of an EFI path like `\goldboot\goldboot.efi`.
fn efi_path_components(path: &str) -> Vec<&str> {
    path.split(['\\', '/']).filter(|c| !c.is_empty()).collect()
}

/// The part of `disk` that `esp` takes up.
fn esp_stream<S: Read + Write + Seek>(
    disk: S,
    esp: &PartitionEntry,
) -> Result<BufStream<StreamSlice<S>>> {
    let slice = StreamSlice::new(disk, esp.first_lba * 512, (esp.last_lba + 1) * 512)?;
    Ok(BufStream::new(slice))
}

/// Make an empty FAT filesystem in `esp`, whose sectors must be zeros.
pub fn format_esp<S: Read + Write + Seek>(
    disk: &mut S,
    esp: &PartitionEntry,
    label: [u8; 11],
) -> Result<()> {
    let mut stream = esp_stream(disk, esp)?;
    // Let fatfs pick the FAT type; forcing FAT32 fails on small volumes.
    let options = fatfs::FormatVolumeOptions::new().volume_label(label);
    fatfs::format_volume(&mut stream, options)?;
    // Dropping the stream would hide a write error
    stream.flush()?;
    Ok(())
}

/// Open the FAT filesystem in `esp`.
pub(crate) fn open_esp<S: Read + Write + Seek>(
    disk: S,
    esp: &PartitionEntry,
) -> Result<fatfs::FileSystem<BufStream<StreamSlice<S>>>> {
    fatfs::FileSystem::new(esp_stream(disk, esp)?, fatfs::FsOptions::new())
        .map_err(|e| anyhow!("Failed to open the EFI system partition: {e}"))
}

/// Read a file from the FAT filesystem in `esp`. The `Write` bound comes from
/// `fatfs`; nothing is written.
pub fn read_from_esp<S: Read + Write + Seek>(
    disk: &mut S,
    esp: &PartitionEntry,
    path: &str,
) -> Result<Vec<u8>> {
    let fs = open_esp(disk, esp)?;
    let mut data = Vec::new();
    fs.root_dir()
        .open_file(&efi_path_components(path).join("/"))?
        .read_to_end(&mut data)?;
    Ok(data)
}

/// Write `data` to `path` in the FAT filesystem in `esp`, creating its
/// directories and replacing the file if it's already there.
pub fn write_to_esp<S: Read + Write + Seek>(
    disk: &mut S,
    esp: &PartitionEntry,
    path: &str,
    data: &[u8],
) -> Result<()> {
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
    use uuid::Uuid;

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
        format_esp(&mut disk, &esp, *b"ESP        ")?;
        Ok((disk, esp))
    }

    /// Entries that firmware left in a state goldboot can't make sense of
    /// don't keep it from registering its own.
    #[test]
    fn boot_ids_are_reused_by_description() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let efivars = dir.path();
        let esp = disk_with_esp()?.1;
        // A load option whose device path has a node shorter than its header
        let odd = [1, 0, 0, 0, 4, 0, b'o', 0, 0, 0, 4, 4, 0, 0];
        write_var(efivars, "Boot0001", &odd)?;
        write_var(efivars, "BootOrder", &[1, 0, 2])?;
        assert_eq!(pick_boot_id(efivars, "goldboot")?, (0x100, false));

        // Counts although it isn't in BootOrder
        let entry = disk_load_option("debian", &esp, DEFAULT_EFI_PATH);
        write_var(efivars, "Boot0100", &entry)?;
        assert_eq!(pick_boot_id(efivars, "debian")?, (0x100, true));
        assert_eq!(pick_boot_id(efivars, "goldboot")?, (0x101, false));
        Ok(())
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
