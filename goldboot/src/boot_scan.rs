//! Builds the boot menu shown when the system was booted from goldboot.efi.
//!
//! The menu lists the firmware's boot entries in `BootOrder` order, like a
//! firmware boot menu, followed by bootloaders found by scanning the EFI
//! system partitions of attached disks that no listed entry already points
//! at. The scan is what makes multiboot images work on hardware whose NVRAM
//! has no entries for them yet.
//!
//! Choosing an entry sets `BootNext` to it; choosing a scanned loader
//! registers a `Boot####` entry for it and sets `BootNext` to that (see
//! [`chain_load`]). Either way the machine reboots into it once without the
//! permanent boot order changing.
//!
//! Left alone, the menu boots the first target that's on an attached disk
//! ([`default_target`]). Firmware often lists the network or its own shell
//! before that, and neither gets an unattended machine anywhere: goldboot
//! would be back as soon as they gave up.
//!
//! goldboot itself is left out: the entry this boot came from
//! (`BootCurrent`), any entry pointing at the image systemd-stub says it
//! loaded, and goldboot's own ESP in the scan. That ESP is identified by the
//! `LoaderDevicePartUUID` EFI variable that systemd-stub sets, or — when that
//! variable is missing — by the GPT partition name written at merge time
//! ([`GOLDBOOT_ESP_NAME`]). If all of these miss, the worst case is goldboot
//! appearing in its own menu, which merely re-enters the menu when chosen.

use crate::boot::open_esp;
use crate::fs::partition_device_path;
use crate::gpt::{ESP_TYPE_GUID, GOLDBOOT_ESP_NAME, Gpt, PartitionEntry};
use anyhow::Result;
use std::{
    collections::HashSet,
    io::{Read, Seek, Write},
    path::Path,
};
use tracing::debug;
use uuid::Uuid;

/// Where efivarfs is mounted.
const EFIVARS: &str = "/sys/firmware/efi/efivars";

/// Vendor GUID of the variables the UEFI spec defines (`BootOrder`,
/// `Boot####`, ...).
const EFI_GLOBAL_VENDOR: &str = "8be4df61-93ca-11d2-aa0d-00e098032b8c";

/// Vendor GUID of the variables systemd-stub sets.
const SYSTEMD_VENDOR: &str = "4a67b082-0a4c-41cf-b6c7-440b29bb8c4f";

/// Device path node types and subtypes (UEFI spec §10.3).
const MEDIA_DEVICE_PATH: u8 = 0x04;
const MEDIA_HARD_DRIVE: u8 = 0x01;
const MEDIA_FILE_PATH: u8 = 0x04;
const END_DEVICE_PATH: u8 = 0x7f;
/// HARD_DRIVE signature type of a GPT partition
const SIGNATURE_GUID: u8 = 0x02;

/// Something the boot menu offers.
#[derive(Debug, Clone)]
pub enum BootTarget {
    /// A `Boot####` entry from `BootOrder`
    Entry {
        id: u16,
        option: LoadOption,
        /// Whether the partition it boots from is attached, as far as the
        /// disk scan can tell
        available: bool,
    },
    /// A loader found on an ESP that no listed entry points at
    Loader(DiskLoader),
}

impl BootTarget {
    /// Menu title, e.g. "debian" or "alpine (vda2)".
    pub fn label(&self) -> String {
        match self {
            BootTarget::Entry { id, option, .. } if option.description.trim().is_empty() => {
                format!("Boot{id:04X}")
            }
            BootTarget::Entry { option, .. } => option.description.clone(),
            BootTarget::Loader(loader) => loader.label.clone(),
        }
    }

    /// Menu subtitle, e.g. "Boot0003 · \EFI\debian\shimx64.efi".
    pub fn detail(&self) -> String {
        match self {
            BootTarget::Entry {
                id,
                option,
                available,
            } => {
                let mut detail = format!("Boot{id:04X}");
                if let Some(path) = &option.path {
                    detail.push_str(" · ");
                    detail.push_str(path);
                }
                if !available {
                    detail.push_str(" · disk not found");
                }
                detail
            }
            BootTarget::Loader(loader) => loader.efi_path.clone(),
        }
    }

    /// Whether it can be booted.
    pub fn available(&self) -> bool {
        !matches!(
            self,
            BootTarget::Entry {
                available: false,
                ..
            }
        )
    }

    /// Whether it boots from a partition of an attached disk.
    fn on_disk(&self) -> bool {
        match self {
            BootTarget::Entry {
                option, available, ..
            } => *available && option.partition.is_some(),
            BootTarget::Loader(_) => true,
        }
    }
}

/// The index of the target to boot when nobody chooses one. There's none if
/// nothing in the menu is known to be on a disk.
pub fn default_target(targets: &[BootTarget]) -> Option<usize> {
    targets.iter().position(BootTarget::on_disk)
}

/// A bootloader found on some ESP that goldboot can chain-load.
#[derive(Debug, Clone)]
pub struct DiskLoader {
    /// The ESP holding the loader, ready for `register_boot_entry`
    pub esp: PartitionEntry,
    /// Loader path in EFI notation, e.g. "\\EFI\\alpine\\grubx64.efi"
    pub efi_path: String,
    /// Human-readable menu label, e.g. "alpine (vda2)"
    pub label: String,
}

/// What the menu needs from a `Boot####` variable, an `EFI_LOAD_OPTION`
/// (UEFI spec §3.1.3).
#[derive(Debug, Clone, PartialEq)]
pub struct LoadOption {
    pub attributes: u32,
    pub description: String,
    /// PARTUUID of the GPT partition holding the loader, for disk entries
    pub partition: Option<Uuid>,
    /// Loader path in EFI notation, for entries that name a file
    pub path: Option<String>,
}

impl LoadOption {
    const ACTIVE: u32 = 0x1;
    const HIDDEN: u32 = 0x8;

    /// Parse a load option. Only the first device path instance is read,
    /// and a malformed device path just ends it, since firmware may still
    /// be able to boot the entry. Returns `None` when even the description
    /// is cut short.
    pub fn parse(data: &[u8]) -> Option<Self> {
        let attributes = u32::from_le_bytes(data.get(0..4)?.try_into().ok()?);
        let list_len = u16::from_le_bytes(data.get(4..6)?.try_into().ok()?) as usize;
        let rest = data.get(6..)?;
        let description_len = rest.as_chunks::<2>().0.iter().position(|c| *c == [0, 0])?;
        let description = utf16_string(&rest[..description_len * 2]);
        let after = &rest[(description_len + 1) * 2..];
        let mut list = &after[..list_len.min(after.len())];

        let mut option = LoadOption {
            attributes,
            description,
            partition: None,
            path: None,
        };
        while let [node_type, subtype, len_lo, len_hi, ..] = *list {
            let len = u16::from_le_bytes([len_lo, len_hi]) as usize;
            if len < 4 || len > list.len() {
                break;
            }
            let node = &list[4..len];
            list = &list[len..];
            match (node_type, subtype) {
                (END_DEVICE_PATH, _) => break,
                (MEDIA_DEVICE_PATH, MEDIA_HARD_DRIVE)
                    if node.len() >= 38 && node[37] == SIGNATURE_GUID =>
                {
                    option.partition = Some(Uuid::from_bytes_le(node[20..36].try_into().ok()?));
                }
                // A path may be split across several nodes
                (MEDIA_DEVICE_PATH, MEDIA_FILE_PATH) => {
                    let part = utf16_string(node);
                    option.path = Some(match option.path.take() {
                        Some(dir) if !dir.ends_with('\\') && !part.starts_with('\\') => {
                            format!("{dir}\\{part}")
                        }
                        Some(dir) => dir + &part,
                        None => part,
                    });
                }
                _ => {}
            }
        }
        Some(option)
    }

    /// Whether firmware would offer it: active and not hidden.
    fn shown(&self) -> bool {
        self.attributes & Self::ACTIVE != 0 && self.attributes & Self::HIDDEN == 0
    }

    /// Whether it boots `path` on the partition `partition`.
    fn points_at(&self, partition: Uuid, path: &str) -> bool {
        self.partition == Some(partition)
            && self.path.as_deref().is_some_and(|p| same_efi_path(p, path))
    }
}

/// Compare EFI paths the way FAT would: ignoring case, separator style, and
/// a leading separator.
fn same_efi_path(a: &str, b: &str) -> bool {
    let normalize = |p: &str| {
        p.replace('/', "\\")
            .trim_start_matches('\\')
            .to_ascii_lowercase()
    };
    normalize(a) == normalize(b)
}

/// Decode a UCS-2 string, up to its NUL if it has one.
fn utf16_string(bytes: &[u8]) -> String {
    let units: Vec<u16> = bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|&c| u16::from_le_bytes(c))
        .take_while(|&c| c != 0)
        .collect();
    String::from_utf16_lossy(&units)
}

/// Read an EFI variable from efivarfs mounted at `efivars`. Reads the file
/// directly instead of using `efivar::system()`, which panics when no EFI
/// variable store exists.
fn read_var(efivars: &Path, name: &str, vendor: &str) -> Option<Vec<u8>> {
    let mut data = std::fs::read(efivars.join(format!("{name}-{vendor}"))).ok()?;
    // efivarfs prefixes the value with a 4-byte attribute header
    if data.len() < 4 {
        return None;
    }
    data.drain(..4);
    Some(data)
}

/// Read a variable holding a list of `u16`s, like `BootOrder`.
fn read_u16s(efivars: &Path, name: &str) -> Vec<u16> {
    read_var(efivars, name, EFI_GLOBAL_VENDOR)
        .map(|data| {
            data.as_chunks::<2>()
                .0
                .iter()
                .map(|&c| u16::from_le_bytes(c))
                .collect()
        })
        .unwrap_or_default()
}

/// Read a string variable set by systemd-stub.
fn read_stub_string(efivars: &Path, name: &str) -> Option<String> {
    let text = utf16_string(&read_var(efivars, name, SYSTEMD_VENDOR)?);
    let text = text.trim();
    (!text.is_empty()).then(|| text.to_string())
}

fn read_stub_uuid(efivars: &Path, name: &str) -> Option<Uuid> {
    Uuid::parse_str(&read_stub_string(efivars, name)?).ok()
}

/// Read the PARTUUID of the ESP goldboot.efi was loaded from, as recorded
/// by systemd-stub. Returns `None` on BIOS boots or when the variable is
/// missing.
pub fn own_esp_partuuid() -> Option<Uuid> {
    read_stub_uuid(Path::new(EFIVARS), "LoaderDevicePartUUID")
}

/// Where the running goldboot.efi was loaded from, as recorded by
/// systemd-stub.
#[derive(Debug, Clone, Default)]
struct OwnImage {
    partition: Option<Uuid>,
    /// Its path on that partition, e.g. "\EFI\BOOT\BOOTX64.EFI"
    path: Option<String>,
}

impl OwnImage {
    /// The `Stub*` variables name the UKI even when a boot loader started
    /// it; older stubs only set the `Loader*` ones.
    fn read(efivars: &Path) -> Self {
        Self {
            partition: read_stub_uuid(efivars, "StubDevicePartUUID")
                .or_else(|| read_stub_uuid(efivars, "LoaderDevicePartUUID")),
            path: read_stub_string(efivars, "StubImageIdentifier")
                .or_else(|| read_stub_string(efivars, "LoaderImageIdentifier")),
        }
    }

    /// Whether `option` boots this goldboot.efi. Without a recorded path,
    /// the place `goldboot install` puts it is assumed.
    fn is(&self, option: &LoadOption) -> bool {
        self.partition.is_some_and(|partition| {
            option.points_at(
                partition,
                self.path.as_deref().unwrap_or(crate::boot::UKI_EFI_PATH),
            )
        })
    }
}

/// The boot entries in `BootOrder`, in order and without repeats, and the
/// entry this boot came from (`BootCurrent`). Entries that are missing or
/// can't be parsed are left out.
fn read_boot_entries(efivars: &Path) -> (Vec<(u16, LoadOption)>, Option<u16>) {
    let current = read_u16s(efivars, "BootCurrent").first().copied();
    let mut seen = HashSet::new();
    let entries = read_u16s(efivars, "BootOrder")
        .into_iter()
        .filter(|id| seen.insert(*id))
        .filter_map(|id| {
            let name = format!("Boot{id:04X}");
            let Some(data) = read_var(efivars, &name, EFI_GLOBAL_VENDOR) else {
                debug!(name, "Boot entry in BootOrder is missing");
                return None;
            };
            let option = LoadOption::parse(&data);
            if option.is_none() {
                debug!(name, "Skipping malformed boot entry");
            }
            Some((id, option?))
        })
        .collect();
    (entries, current)
}

/// Put the menu together: the shown entries in `BootOrder` order, except
/// goldboot's own, then the `loaders` that none of them point at. Entries on
/// a partition not in `partitions` are marked unavailable, unless no
/// partitions were found at all, which says more about the scan than about
/// the entries.
fn build_menu(
    entries: Vec<(u16, LoadOption)>,
    current: Option<u16>,
    own: &OwnImage,
    partitions: &HashSet<Uuid>,
    loaders: Vec<DiskLoader>,
) -> Vec<BootTarget> {
    let listed: Vec<(u16, LoadOption)> = entries
        .into_iter()
        .filter(|(id, option)| option.shown() && Some(*id) != current && !own.is(option))
        .collect();

    let loaders: Vec<DiskLoader> = loaders
        .into_iter()
        .filter(|loader| {
            !listed
                .iter()
                .any(|(_, option)| option.points_at(loader.esp.unique_guid, &loader.efi_path))
        })
        .collect();

    listed
        .into_iter()
        .map(|(id, option)| BootTarget::Entry {
            available: partitions.is_empty()
                || option.partition.is_none_or(|p| partitions.contains(&p)),
            id,
            option,
        })
        .chain(loaders.into_iter().map(BootTarget::Loader))
        .collect()
}

/// Build the boot menu from the firmware's boot entries and the loaders on
/// attached disks.
#[cfg(feature = "uki")]
pub fn scan_boot_targets() -> Vec<BootTarget> {
    let efivars = Path::new(EFIVARS);
    let own_esp = own_esp_partuuid();
    debug!(own_esp = ?own_esp, "Scanning for boot targets");

    let mut devices = crate::gui::state::scan_block_devices();
    devices.sort_by(|a, b| a.name.cmp(&b.name));

    let mut partitions = HashSet::new();
    let mut loaders = Vec::new();
    for device in devices {
        let path = format!("/dev/{}", device.name);
        let mut disk = match std::fs::File::options().read(true).open(&path) {
            Ok(f) => f,
            Err(e) => {
                debug!(device = %path, error = %e, "Cannot open disk for scanning");
                continue;
            }
        };
        match crate::gpt::read_gpt(&mut disk) {
            Ok(Some(gpt)) => {
                partitions.extend(gpt.entries.iter().map(|e| e.unique_guid));
                loaders.extend(scan_disk(&mut disk, &gpt, &device.name, own_esp));
            }
            Ok(None) => {}
            Err(e) => debug!(device = %path, error = %e, "Failed to read partition table"),
        }
    }

    let (entries, current) = read_boot_entries(efivars);
    let targets = build_menu(
        entries,
        current,
        &OwnImage::read(efivars),
        &partitions,
        loaders,
    );
    debug!(count = targets.len(), "Boot target scan complete");
    targets
}

/// Boot `target` on the next power cycle: set `BootNext` to its entry,
/// registering one first for a scanned loader. The caller is expected to
/// reboot afterwards; firmware then boots it once without altering the
/// permanent boot order.
pub fn chain_load(target: &BootTarget) -> Result<u16> {
    match target {
        BootTarget::Entry { id, .. } => {
            crate::boot::set_boot_next(*id)?;
            Ok(*id)
        }
        BootTarget::Loader(loader) => crate::boot::register_boot_entry(
            &loader.esp,
            &format!("goldboot: {}", loader.label),
            &loader.efi_path,
            true,
        ),
    }
}

/// Find the bootloaders on the ESPs of the disk named `disk_name` (e.g.
/// "vda"), whose partition table is `gpt`. The ESP with the PARTUUID
/// `own_esp` is skipped; when it is `None`, ESPs named [`GOLDBOOT_ESP_NAME`]
/// are skipped instead.
///
/// The `Write` bound comes from `fatfs`; nothing is ever written.
pub fn scan_disk<S: Read + Write + Seek>(
    disk: &mut S,
    gpt: &Gpt,
    disk_name: &str,
    own_esp: Option<Uuid>,
) -> Vec<DiskLoader> {
    let mut loaders = Vec::new();
    for entry in gpt.entries.iter().filter(|e| e.type_guid == ESP_TYPE_GUID) {
        let own = match own_esp {
            Some(uuid) => entry.unique_guid == uuid,
            None => entry.name == GOLDBOOT_ESP_NAME,
        };
        if own {
            debug!(partition = entry.index, "Skipping goldboot's own ESP");
            continue;
        }

        // For display, e.g. "vda2" or "nvme0n1p2"
        let part_dev = partition_device_path(Path::new(disk_name), entry.index)
            .display()
            .to_string();
        let fs = match open_esp(&mut *disk, entry) {
            Ok(fs) => fs,
            Err(e) => {
                debug!(partition = %part_dev, error = %e, "Skipping unreadable ESP");
                continue;
            }
        };
        for (loader_dir, file_name) in scan_esp_loaders(&fs) {
            loaders.push(DiskLoader {
                esp: entry.clone(),
                efi_path: format!("\\EFI\\{loader_dir}\\{file_name}"),
                label: if loader_dir.eq_ignore_ascii_case("BOOT") {
                    format!("fallback ({part_dev})")
                } else {
                    format!("{loader_dir} ({part_dev})")
                },
            });
        }
    }
    loaders
}

/// Collect `EFI/*/*.efi` loaders from an ESP filesystem, vendor directories
/// before the `BOOT` fallback, alphabetical within each group. Names keep
/// their on-disk case.
fn scan_esp_loaders<T: fatfs::ReadWriteSeek>(fs: &fatfs::FileSystem<T>) -> Vec<(String, String)> {
    let mut loaders = Vec::new();

    let root = fs.root_dir();
    let Some(efi_dir) = root.iter().flatten().find(|e| {
        e.is_dir() && e.file_name().eq_ignore_ascii_case("EFI")
    }) else {
        return loaders;
    };

    for subdir in efi_dir.to_dir().iter().flatten() {
        let dir_name = subdir.file_name();
        if !subdir.is_dir() || dir_name == "." || dir_name == ".." {
            continue;
        }
        for file in subdir.to_dir().iter().flatten() {
            let file_name = file.file_name();
            if !file.is_dir() && file_name.to_ascii_lowercase().ends_with(".efi") {
                loaders.push((dir_name.clone(), file_name));
            }
        }
    }

    loaders.sort_by(|a, b| {
        let a_boot = a.0.eq_ignore_ascii_case("BOOT");
        let b_boot = b.0.eq_ignore_ascii_case("BOOT");
        a_boot
            .cmp(&b_boot)
            .then_with(|| a.0.to_ascii_lowercase().cmp(&b.0.to_ascii_lowercase()))
            .then_with(|| a.1.to_ascii_lowercase().cmp(&b.1.to_ascii_lowercase()))
    });
    loaders
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gpt::{read_gpt, write_gpt};
    use std::io::{Cursor, SeekFrom};

    const SECTOR: u64 = 512;
    const MIB: u64 = 1024 * 1024;

    /// One synthetic ESP: partition name, optional PARTUUID, and its files as
    /// `(path, content)` pairs.
    type EspSpec<'a> = (&'a str, Option<Uuid>, &'a [(&'a str, &'a [u8])]);

    /// Build a synthetic GPT disk with FAT-formatted ESPs at consecutive
    /// 2 MiB partitions, each populated with the given files.
    fn synthetic_disk(esps: &[EspSpec]) -> Result<Cursor<Vec<u8>>> {
        let disk_size = 4 * MIB + esps.len() as u64 * 2 * MIB;
        let mut entries = Vec::new();
        for (i, (name, uuid, _)) in esps.iter().enumerate() {
            let first_lba = 2048 + i as u64 * 4096;
            entries.push(PartitionEntry {
                index: i as u32 + 1,
                type_guid: ESP_TYPE_GUID,
                unique_guid: uuid.unwrap_or_else(Uuid::new_v4),
                first_lba,
                last_lba: first_lba + 4095,
                attributes: 0,
                name: name.to_string(),
            });
        }

        let mut disk = Cursor::new(vec![0u8; disk_size as usize]);
        write_gpt(&mut disk, disk_size, &entries)?;

        for (entry, (_, _, files)) in entries.iter().zip(esps.iter()) {
            let mut slice = fscommon::StreamSlice::new(
                &mut disk,
                entry.first_lba * SECTOR,
                (entry.last_lba + 1) * SECTOR,
            )?;
            fatfs::format_volume(&mut slice, fatfs::FormatVolumeOptions::new())?;
            let fs = fatfs::FileSystem::new(&mut slice, fatfs::FsOptions::new())?;
            {
                let root = fs.root_dir();
                for (path, content) in files.iter() {
                    let components: Vec<&str> = path.split('/').collect();
                    let mut dir = root.clone();
                    for component in &components[..components.len() - 1] {
                        dir = dir.create_dir(component)?;
                    }
                    let mut file = dir.create_file(components.last().unwrap())?;
                    file.write_all(content)?;
                }
            }
            fs.unmount()?;
        }

        disk.seek(SeekFrom::Start(0))?;
        Ok(disk)
    }

    /// Scan a synthetic disk, which has a GPT.
    fn scan(
        disk: &mut Cursor<Vec<u8>>,
        disk_name: &str,
        own_esp: Option<Uuid>,
    ) -> Result<Vec<DiskLoader>> {
        let gpt = read_gpt(disk)?.expect("the disk has a GPT");
        Ok(scan_disk(disk, &gpt, disk_name, own_esp))
    }

    #[test]
    fn scan_finds_loaders_and_orders_vendor_dirs_first() -> Result<()> {
        let mut disk = synthetic_disk(&[(
            "esp",
            None,
            &[
                ("EFI/BOOT/BOOTX64.EFI", b"fallback".as_slice()),
                ("EFI/alpine/grubx64.efi", b"grub".as_slice()),
                ("EFI/alpine/README.txt", b"not a loader".as_slice()),
            ],
        )])?;

        let targets = scan(&mut disk, "vda", None)?;
        assert_eq!(targets.len(), 2);
        assert_eq!(targets[0].efi_path, "\\EFI\\alpine\\grubx64.efi");
        assert_eq!(targets[0].label, "alpine (vda1)");
        assert_eq!(targets[1].efi_path, "\\EFI\\BOOT\\BOOTX64.EFI");
        assert_eq!(targets[1].label, "fallback (vda1)");
        assert_eq!(targets[0].esp.index, 1);
        Ok(())
    }

    #[test]
    fn scan_matches_efi_names_case_insensitively() -> Result<()> {
        let mut disk = synthetic_disk(&[(
            "esp",
            None,
            &[("efi/debian/shimx64.EFI", b"shim".as_slice())],
        )])?;

        let targets = scan(&mut disk, "nvme0n1", None)?;
        assert_eq!(targets.len(), 1);
        // On-disk case is preserved in the loader path
        assert_eq!(targets[0].efi_path, "\\EFI\\debian\\shimx64.EFI");
        assert_eq!(targets[0].label, "debian (nvme0n1p1)");
        Ok(())
    }

    #[test]
    fn scan_excludes_own_esp_by_partuuid_or_name() -> Result<()> {
        let own_uuid = Uuid::new_v4();
        let esps: &[EspSpec] = &[
            (
                GOLDBOOT_ESP_NAME,
                Some(own_uuid),
                &[("EFI/BOOT/BOOTX64.EFI", b"goldboot".as_slice())],
            ),
            (
                "esp",
                None,
                &[("EFI/alpine/grubx64.efi", b"grub".as_slice())],
            ),
        ];

        // Excluded by PARTUUID
        let mut disk = synthetic_disk(esps)?;
        let targets = scan(&mut disk, "vda", Some(own_uuid))?;
        assert_eq!(targets.len(), 1);
        assert_eq!(targets[0].label, "alpine (vda2)");

        // Excluded by GPT name when no PARTUUID is known
        let mut disk = synthetic_disk(esps)?;
        let targets = scan(&mut disk, "vda", None)?;
        assert_eq!(targets.len(), 1);
        assert_eq!(targets[0].label, "alpine (vda2)");

        // Not excluded when neither matches
        let mut disk = synthetic_disk(esps)?;
        let targets = scan(&mut disk, "vda", Some(Uuid::new_v4()))?;
        assert_eq!(targets.len(), 2);
        Ok(())
    }

    #[test]
    fn scan_skips_unformatted_esp() -> Result<()> {
        // GPT with an ESP entry but no FAT filesystem inside
        let disk_size = 8 * MIB;
        let mut disk = Cursor::new(vec![0u8; disk_size as usize]);
        write_gpt(
            &mut disk,
            disk_size,
            &[PartitionEntry {
                index: 1,
                type_guid: ESP_TYPE_GUID,
                unique_guid: Uuid::new_v4(),
                first_lba: 2048,
                last_lba: 6143,
                attributes: 0,
                name: "esp".to_string(),
            }],
        )?;
        disk.seek(SeekFrom::Start(0))?;

        let targets = scan(&mut disk, "vda", None)?;
        assert!(targets.is_empty());
        Ok(())
    }

    const ACTIVE: u32 = LoadOption::ACTIVE;
    const HIDDEN: u32 = LoadOption::HIDDEN;

    /// NUL-terminated UCS-2.
    fn ucs2(text: &str) -> Vec<u8> {
        text.encode_utf16()
            .chain([0])
            .flat_map(|c| c.to_le_bytes())
            .collect()
    }

    fn node(node_type: u8, subtype: u8, data: &[u8]) -> Vec<u8> {
        let mut bytes = vec![node_type, subtype];
        bytes.extend_from_slice(&(data.len() as u16 + 4).to_le_bytes());
        bytes.extend_from_slice(data);
        bytes
    }

    fn end_node() -> Vec<u8> {
        node(END_DEVICE_PATH, 0xff, &[])
    }

    /// A load option with a hand-made device path list.
    fn raw_option(attributes: u32, description: &str, list: &[u8]) -> Vec<u8> {
        let mut bytes = attributes.to_le_bytes().to_vec();
        bytes.extend_from_slice(&(list.len() as u16).to_le_bytes());
        bytes.extend(ucs2(description));
        bytes.extend_from_slice(list);
        bytes
    }

    /// A load option for a loader on a GPT partition, as goldboot writes them.
    fn disk_option(attributes: u32, description: &str, partition: Uuid, path: &str) -> Vec<u8> {
        use efivar::boot::{BootEntry, BootEntryAttributes, EFIHardDrive, EFIHardDriveType};
        use efivar::boot::{FilePath, FilePathList};
        BootEntry {
            attributes: BootEntryAttributes::from_bits_retain(attributes),
            description: description.into(),
            file_path_list: Some(FilePathList {
                file_path: FilePath { path: path.into() },
                hard_drive: EFIHardDrive {
                    partition_number: 1,
                    partition_start: 2048,
                    partition_size: 4096,
                    partition_sig: partition,
                    format: 0x02,
                    sig_type: EFIHardDriveType::Gpt,
                },
            }),
            optional_data: vec![1, 2, 3],
        }
        .to_bytes()
    }

    /// A PXE-like entry: a hardware node, no partition or file.
    fn network_option(attributes: u32, description: &str) -> Vec<u8> {
        let mut list = node(0x01, 0x01, &[0, 0x1f]);
        list.extend(end_node());
        raw_option(attributes, description, &list)
    }

    fn loader(partition: Uuid, dir: &str, file: &str) -> DiskLoader {
        DiskLoader {
            esp: PartitionEntry {
                index: 2,
                type_guid: ESP_TYPE_GUID,
                unique_guid: partition,
                first_lba: 2048,
                last_lba: 6143,
                attributes: 0,
                name: "esp".into(),
            },
            efi_path: format!("\\EFI\\{dir}\\{file}"),
            label: format!("{dir} (vda2)"),
        }
    }

    /// Write a variable the way efivarfs presents it.
    fn write_var(efivars: &Path, name: &str, vendor: &str, data: &[u8]) {
        let mut bytes = vec![0x07, 0, 0, 0];
        bytes.extend_from_slice(data);
        std::fs::write(efivars.join(format!("{name}-{vendor}")), bytes).unwrap();
    }

    fn write_u16s(efivars: &Path, name: &str, ids: &[u16]) {
        let data: Vec<u8> = ids.iter().flat_map(|id| id.to_le_bytes()).collect();
        write_var(efivars, name, EFI_GLOBAL_VENDOR, &data);
    }

    fn write_entry(efivars: &Path, id: u16, data: &[u8]) {
        write_var(efivars, &format!("Boot{id:04X}"), EFI_GLOBAL_VENDOR, data);
    }

    fn summary(menu: &[BootTarget]) -> Vec<(String, String, bool)> {
        menu.iter()
            .map(|t| (t.label(), t.detail(), t.available()))
            .collect()
    }

    #[test]
    fn parses_disk_entries() {
        let partition = Uuid::new_v4();
        let option = LoadOption::parse(&disk_option(
            ACTIVE,
            "debian",
            partition,
            "\\EFI\\debian\\shimx64.efi",
        ))
        .unwrap();
        assert_eq!(
            option,
            LoadOption {
                attributes: ACTIVE,
                description: "debian".into(),
                partition: Some(partition),
                path: Some("\\EFI\\debian\\shimx64.efi".into()),
            }
        );
        assert!(option.shown());
        assert!(option.points_at(partition, "efi/DEBIAN/shimx64.EFI"));
        assert!(!option.points_at(Uuid::new_v4(), "\\EFI\\debian\\shimx64.efi"));
    }

    #[test]
    fn parses_entries_without_a_disk() {
        let option = LoadOption::parse(&network_option(ACTIVE | HIDDEN, "UEFI PXEv4")).unwrap();
        assert_eq!(option.description, "UEFI PXEv4");
        assert_eq!(option.partition, None);
        assert_eq!(option.path, None);
        assert!(!option.shown());
    }

    #[test]
    fn joins_paths_split_across_nodes() {
        let mut list = node(MEDIA_DEVICE_PATH, MEDIA_FILE_PATH, &ucs2("\\EFI\\debian"));
        list.extend(node(
            MEDIA_DEVICE_PATH,
            MEDIA_FILE_PATH,
            &ucs2("grubx64.efi"),
        ));
        list.extend(end_node());
        let option = LoadOption::parse(&raw_option(ACTIVE, "debian", &list)).unwrap();
        assert_eq!(option.path.as_deref(), Some("\\EFI\\debian\\grubx64.efi"));
    }

    #[test]
    fn tolerates_malformed_entries() {
        let good = disk_option(
            ACTIVE,
            "debian",
            Uuid::new_v4(),
            "\\EFI\\debian\\shimx64.efi",
        );

        // Cut off before the description ends
        assert_eq!(LoadOption::parse(&good[..5]), None);
        assert_eq!(LoadOption::parse(&good[..9]), None);
        assert_eq!(LoadOption::parse(&[]), None);

        // A device path cut short, or with a node too short to be one, still
        // leaves the description
        let cut = LoadOption::parse(&good[..good.len() - 30]).unwrap();
        assert_eq!(cut.description, "debian");
        let bad_node = LoadOption::parse(&raw_option(ACTIVE, "odd", &[0x04, 0x04, 0, 0])).unwrap();
        assert_eq!(bad_node.description, "odd");
        assert_eq!(bad_node.path, None);

        // Unknown attribute bits don't matter
        let category = LoadOption::parse(&network_option(ACTIVE | 0x100, "Shell")).unwrap();
        assert!(category.shown());

        // Arbitrary bytes never panic
        for len in 0..good.len() {
            let mut noise = good.clone();
            noise[len] ^= 0xa5;
            let _ = LoadOption::parse(&noise);
        }
    }

    #[test]
    fn menu_follows_boot_order() {
        let dir = tempfile::tempdir().unwrap();
        let efivars = dir.path();
        let own = Uuid::new_v4();
        let debian = Uuid::new_v4();
        let gone = Uuid::new_v4();

        write_var(
            efivars,
            "StubDevicePartUUID",
            SYSTEMD_VENDOR,
            &ucs2(&own.to_string()),
        );
        write_var(
            efivars,
            "StubImageIdentifier",
            SYSTEMD_VENDOR,
            &ucs2("\\EFI\\BOOT\\BOOTX64.EFI"),
        );
        write_u16s(efivars, "BootCurrent", &[0x9]);
        write_u16s(
            efivars,
            "BootOrder",
            &[0x3, 0x1, 0x3, 0x5, 0x2, 0x4, 0x6, 0x7, 0x9, 0xa],
        );
        // goldboot itself
        write_entry(
            efivars,
            0x1,
            &disk_option(ACTIVE, "goldboot", own, "\\efi\\boot\\bootx64.efi"),
        );
        write_entry(efivars, 0x2, &network_option(ACTIVE, "UEFI PXEv4"));
        write_entry(
            efivars,
            0x3,
            &disk_option(ACTIVE, "debian", debian, "\\EFI\\debian\\shimx64.efi"),
        );
        write_entry(efivars, 0x4, &network_option(ACTIVE | HIDDEN, "UiApp"));
        // 0x5 is missing
        write_entry(efivars, 0x6, &network_option(0, "inactive"));
        write_entry(
            efivars,
            0x7,
            &disk_option(ACTIVE, "", gone, "\\EFI\\old\\grubx64.efi"),
        );
        // Where this boot came from, by another name
        write_entry(efivars, 0x9, &network_option(ACTIVE, "UEFI QEMU HARDDISK"));
        write_entry(efivars, 0xa, &[1, 0, 0]);

        let (entries, current) = read_boot_entries(efivars);
        assert_eq!(current, Some(0x9));
        let menu = build_menu(
            entries,
            current,
            &OwnImage::read(efivars),
            &HashSet::from([own, debian]),
            vec![
                // Already listed as Boot0003
                loader(debian, "Debian", "SHIMX64.EFI"),
                loader(debian, "alpine", "grubx64.efi"),
            ],
        );

        assert_eq!(
            summary(&menu),
            vec![
                (
                    "debian".into(),
                    "Boot0003 · \\EFI\\debian\\shimx64.efi".into(),
                    true
                ),
                ("UEFI PXEv4".into(), "Boot0002".into(), true),
                (
                    "Boot0007".into(),
                    "Boot0007 · \\EFI\\old\\grubx64.efi · disk not found".into(),
                    false
                ),
                (
                    "alpine (vda2)".into(),
                    "\\EFI\\alpine\\grubx64.efi".into(),
                    true
                ),
            ]
        );
    }

    /// A freshly deployed multiboot disk: the firmware only knows the disk
    /// itself, which goldboot was booted from, and what isn't on a disk.
    #[test]
    fn default_target_is_on_a_disk() {
        let (own, disk, gone) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
        let entry = |id, bytes: Vec<u8>| (id, LoadOption::parse(&bytes).unwrap());
        let default = |extra: Vec<(u16, LoadOption)>, loaders| {
            let mut entries = vec![
                entry(1, network_option(ACTIVE, "UEFI Misc Device")),
                entry(2, network_option(ACTIVE, "UEFI PXEv4")),
                entry(
                    3,
                    disk_option(ACTIVE, "old", gone, "\\EFI\\old\\grubx64.efi"),
                ),
            ];
            entries.extend(extra);
            let partitions = HashSet::from([own, disk]);
            let menu = build_menu(entries, Some(1), &OwnImage::default(), &partitions, loaders);
            default_target(&menu).map(|i| menu[i].label())
        };
        let loaders = || vec![loader(disk, "alpine", "grubx64.efi")];

        assert_eq!(default(vec![], loaders()).as_deref(), Some("alpine (vda2)"));
        // The firmware's own entry for an OS comes before what the scan found
        let debian = disk_option(ACTIVE, "debian", disk, "\\EFI\\debian\\shimx64.efi");
        assert_eq!(
            default(vec![entry(4, debian)], loaders()).as_deref(),
            Some("debian")
        );
        assert_eq!(default(vec![], vec![]), None);
    }

    #[test]
    fn menu_without_stub_image_path() {
        let dir = tempfile::tempdir().unwrap();
        let efivars = dir.path();
        let own = Uuid::new_v4();

        write_var(
            efivars,
            "LoaderDevicePartUUID",
            SYSTEMD_VENDOR,
            &ucs2(&own.to_string()),
        );
        write_u16s(efivars, "BootOrder", &[0x1, 0x2]);
        write_entry(
            efivars,
            0x1,
            &disk_option(ACTIVE, "goldboot", own, crate::boot::UKI_EFI_PATH),
        );
        write_entry(
            efivars,
            0x2,
            &disk_option(ACTIVE, "debian", own, "\\EFI\\debian\\shimx64.efi"),
        );

        let (entries, current) = read_boot_entries(efivars);
        assert_eq!(current, None);
        // No disks could be read, so nothing is marked missing
        let menu = build_menu(
            entries,
            current,
            &OwnImage::read(efivars),
            &HashSet::new(),
            vec![],
        );
        assert_eq!(
            summary(&menu),
            vec![(
                "debian".into(),
                "Boot0002 · \\EFI\\debian\\shimx64.efi".into(),
                true
            )]
        );
    }

    #[test]
    fn menu_without_efi_variables() {
        let dir = tempfile::tempdir().unwrap();
        let (entries, current) = read_boot_entries(&dir.path().join("missing"));
        assert!(entries.is_empty());
        assert_eq!(current, None);
    }
}
