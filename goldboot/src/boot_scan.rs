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
use crate::efi::{EFI_GLOBAL_VENDOR, EFIVARS, LoadOption, read_u16s, read_var, utf16_string};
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

/// Vendor GUID of the variables systemd-stub sets.
const SYSTEMD_VENDOR: &str = "4a67b082-0a4c-41cf-b6c7-440b29bb8c4f";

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

/// The attached disks that have a GPT, ordered by name (e.g. "vda").
#[cfg(feature = "uki")]
pub(crate) fn gpt_disks() -> impl Iterator<Item = (String, std::fs::File, Gpt)> {
    let mut devices = crate::gui::state::scan_block_devices();
    devices.sort_by(|a, b| a.name.cmp(&b.name));
    devices.into_iter().filter_map(|device| {
        let read = || -> Result<_> {
            let mut disk = std::fs::File::open(format!("/dev/{}", device.name))?;
            let gpt = crate::gpt::read_gpt(&mut disk)?;
            Ok(gpt.map(|gpt| (disk, gpt)))
        };
        match read() {
            Ok(found) => found.map(|(disk, gpt)| (device.name, disk, gpt)),
            Err(e) => {
                debug!(device = %device.name, error = %e, "Cannot read the partition table");
                None
            }
        }
    })
}

/// Build the boot menu from the firmware's boot entries and the loaders on
/// attached disks.
#[cfg(feature = "uki")]
pub fn scan_boot_targets() -> Vec<BootTarget> {
    let efivars = Path::new(EFIVARS);
    let own_esp = own_esp_partuuid();
    debug!(own_esp = ?own_esp, "Scanning for boot targets");

    let mut partitions = HashSet::new();
    let mut loaders = Vec::new();
    for (name, mut disk, gpt) in gpt_disks() {
        partitions.extend(gpt.entries.iter().map(|e| e.unique_guid));
        loaders.extend(scan_disk(&mut disk, &gpt, &name, own_esp));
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
    let Some(efi_dir) = root
        .iter()
        .flatten()
        .find(|e| e.is_dir() && e.file_name().eq_ignore_ascii_case("EFI"))
    else {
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
    use crate::boot::{format_esp, write_to_esp};
    use crate::efi::{
        tests::{disk_option, network_option},
        ucs2,
    };
    use crate::gpt::{read_gpt, write_gpt};
    use std::io::Cursor;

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
            format_esp(&mut disk, entry, *b"ESP        ")?;
            for (path, content) in files.iter() {
                write_to_esp(&mut disk, entry, path, content)?;
            }
        }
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

        let targets = scan(&mut disk, "vda", None)?;
        assert!(targets.is_empty());
        Ok(())
    }

    const ACTIVE: u32 = LoadOption::ACTIVE;
    const HIDDEN: u32 = LoadOption::HIDDEN;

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
            &disk_option("goldboot", own, "\\efi\\boot\\bootx64.efi"),
        );
        write_entry(efivars, 0x2, &network_option(ACTIVE, "UEFI PXEv4"));
        write_entry(
            efivars,
            0x3,
            &disk_option("debian", debian, "\\EFI\\debian\\shimx64.efi"),
        );
        write_entry(efivars, 0x4, &network_option(ACTIVE | HIDDEN, "UiApp"));
        // 0x5 is missing
        write_entry(efivars, 0x6, &network_option(0, "inactive"));
        write_entry(
            efivars,
            0x7,
            &disk_option("", gone, "\\EFI\\old\\grubx64.efi"),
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
                entry(3, disk_option("old", gone, "\\EFI\\old\\grubx64.efi")),
            ];
            entries.extend(extra);
            let partitions = HashSet::from([own, disk]);
            let menu = build_menu(entries, Some(1), &OwnImage::default(), &partitions, loaders);
            default_target(&menu).map(|i| menu[i].label())
        };
        let loaders = || vec![loader(disk, "alpine", "grubx64.efi")];

        assert_eq!(default(vec![], loaders()).as_deref(), Some("alpine (vda2)"));
        // The firmware's own entry for an OS comes before what the scan found
        let debian = disk_option("debian", disk, "\\EFI\\debian\\shimx64.efi");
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
            &disk_option("goldboot", own, crate::boot::UKI_EFI_PATH),
        );
        write_entry(
            efivars,
            0x2,
            &disk_option("debian", own, "\\EFI\\debian\\shimx64.efi"),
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
