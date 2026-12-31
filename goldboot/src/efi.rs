//! The firmware's variables, read and written through efivarfs, and the boot
//! entries among them.

use crate::gpt::PartitionEntry;
use anyhow::{Context, Result, bail};
use std::path::Path;
use uuid::Uuid;

/// Where efivarfs is mounted.
pub const EFIVARS: &str = "/sys/firmware/efi/efivars";

/// Vendor GUID of the variables the UEFI spec defines (`BootOrder`,
/// `Boot####`, ...).
pub const EFI_GLOBAL_VENDOR: &str = "8be4df61-93ca-11d2-aa0d-00e098032b8c";

/// Device path node types and subtypes (UEFI spec §10.3).
const MEDIA_DEVICE_PATH: u8 = 0x04;
const MEDIA_HARD_DRIVE: u8 = 0x01;
const MEDIA_FILE_PATH: u8 = 0x04;
const END_DEVICE_PATH: u8 = 0x7f;
const END_ENTIRE_DEVICE_PATH: u8 = 0xff;
/// HARD_DRIVE signature type of a GPT partition
const SIGNATURE_GUID: u8 = 0x02;
/// HARD_DRIVE partition format of a GPT partition
const FORMAT_GPT: u8 = 0x02;

/// What goldboot reads from a `Boot####` variable, an `EFI_LOAD_OPTION`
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
    pub const ACTIVE: u32 = 0x1;
    pub const HIDDEN: u32 = 0x8;

    /// Parse a load option. Only the first device path instance is read,
    /// and a malformed device path just ends it, since firmware may still
    /// be able to boot the entry. Returns `None` when even the description
    /// is cut short.
    pub fn parse(data: &[u8]) -> Option<Self> {
        let attributes = u32::from_le_bytes(data.get(0..4)?.try_into().ok()?);
        let list_len = u16::from_le_bytes(data.get(4..6)?.try_into().ok()?) as usize;
        let rest = data.get(6..)?;
        let description_len = u16s(rest).position(|c| c == 0)?;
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
    pub fn shown(&self) -> bool {
        self.attributes & Self::ACTIVE != 0 && self.attributes & Self::HIDDEN == 0
    }

    /// Whether it boots `path` on the partition `partition`.
    pub fn points_at(&self, partition: Uuid, path: &str) -> bool {
        self.partition == Some(partition)
            && self.path.as_deref().is_some_and(|p| same_efi_path(p, path))
    }
}

/// The load option of an entry that boots `path` on the GPT partition
/// `partition`. The partition's start and size are in sectors (UEFI spec
/// §10.3.5.1), not bytes.
pub fn disk_load_option(description: &str, partition: &PartitionEntry, path: &str) -> Vec<u8> {
    let drive = [
        &partition.index.to_le_bytes()[..],
        &partition.first_lba.to_le_bytes(),
        &partition.sectors().to_le_bytes(),
        &partition.unique_guid.to_bytes_le(),
        &[FORMAT_GPT, SIGNATURE_GUID],
    ]
    .concat();
    let list = [
        node(MEDIA_DEVICE_PATH, MEDIA_HARD_DRIVE, &drive),
        node(MEDIA_DEVICE_PATH, MEDIA_FILE_PATH, &ucs2(path)),
        node(END_DEVICE_PATH, END_ENTIRE_DEVICE_PATH, &[]),
    ]
    .concat();
    load_option(LoadOption::ACTIVE, description, &list)
}

/// A load option with the given device path list.
fn load_option(attributes: u32, description: &str, list: &[u8]) -> Vec<u8> {
    [
        &attributes.to_le_bytes()[..],
        &(list.len() as u16).to_le_bytes(),
        &ucs2(description),
        list,
    ]
    .concat()
}

fn node(node_type: u8, subtype: u8, data: &[u8]) -> Vec<u8> {
    let [len_lo, len_hi] = (data.len() as u16 + 4).to_le_bytes();
    [&[node_type, subtype, len_lo, len_hi], data].concat()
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

/// Encode a NUL-terminated UCS-2 string.
pub fn ucs2(text: &str) -> Vec<u8> {
    text.encode_utf16()
        .chain([0])
        .flat_map(u16::to_le_bytes)
        .collect()
}

fn u16s(bytes: &[u8]) -> impl Iterator<Item = u16> {
    let (chunks, _) = bytes.as_chunks::<2>();
    chunks.iter().map(|&c| u16::from_le_bytes(c))
}

/// Decode a UCS-2 string, up to its NUL if it has one.
pub fn utf16_string(bytes: &[u8]) -> String {
    let units: Vec<u16> = u16s(bytes).take_while(|&c| c != 0).collect();
    String::from_utf16_lossy(&units)
}

/// The directory of the firmware's variables, unless there are none.
pub fn efivars() -> Result<&'static Path> {
    if !std::fs::read_dir(EFIVARS).is_ok_and(|mut vars| vars.next().is_some()) {
        bail!("This machine wasn't booted with UEFI, or efivarfs isn't mounted at {EFIVARS}");
    }
    Ok(Path::new(EFIVARS))
}

/// Read an EFI variable from efivarfs mounted at `efivars`.
pub fn read_var(efivars: &Path, name: &str, vendor: &str) -> Option<Vec<u8>> {
    let data = std::fs::read(efivars.join(format!("{name}-{vendor}"))).ok()?;
    // efivarfs prefixes the value with a 4-byte attribute header
    Some(data.get(4..)?.to_vec())
}

/// Read a variable holding a list of `u16`s, like `BootOrder`.
pub fn read_u16s(efivars: &Path, name: &str) -> Vec<u16> {
    read_var(efivars, name, EFI_GLOBAL_VENDOR)
        .map(|data| u16s(&data).collect())
        .unwrap_or_default()
}

/// Write a variable of the UEFI spec, which stays when the machine is turned
/// off.
pub fn write_var(efivars: &Path, name: &str, value: &[u8]) -> Result<()> {
    // Non-volatile, and for both boot services and the running system.
    // efivarfs takes the attributes and the value in one write.
    let data = [&7u32.to_le_bytes(), value].concat();
    std::fs::write(efivars.join(format!("{name}-{EFI_GLOBAL_VENDOR}")), data)
        .with_context(|| format!("Failed to write the EFI variable {name}"))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::gpt::ESP_TYPE_GUID;

    const ACTIVE: u32 = LoadOption::ACTIVE;
    const HIDDEN: u32 = LoadOption::HIDDEN;

    /// The load option of a loader on a GPT partition.
    pub(crate) fn disk_option(description: &str, partition: Uuid, path: &str) -> Vec<u8> {
        let partition = PartitionEntry {
            index: 3,
            type_guid: ESP_TYPE_GUID,
            unique_guid: partition,
            first_lba: 2048,
            last_lba: 206847,
            attributes: 0,
            name: "esp".into(),
        };
        disk_load_option(description, &partition, path)
    }

    /// A PXE-like entry: a hardware node, no partition or file.
    pub(crate) fn network_option(attributes: u32, description: &str) -> Vec<u8> {
        let list = [
            node(0x01, 0x01, &[0, 0x1f]),
            node(END_DEVICE_PATH, END_ENTIRE_DEVICE_PATH, &[]),
        ]
        .concat();
        load_option(attributes, description, &list)
    }

    /// Laid out as the UEFI spec has it, which is what the firmware goes by.
    #[test]
    fn disk_entries_are_laid_out_for_firmware() {
        let partition = Uuid::from_u128(0x90364bbd_1000_47fc_8c05_8707e01b4593);
        let expected = [
            // Active, and the length of the device path
            &[1, 0, 0, 0, 0x3e, 0][..],
            b"g\0b\0\0\0",
            // The partition: its number, start, size, GUID, format, and signature type
            &[4, 1, 0x2a, 0, 3, 0, 0, 0],
            &[0, 8, 0, 0, 0, 0, 0, 0],
            &[0, 0x20, 3, 0, 0, 0, 0, 0],
            &[0xbd, 0x4b, 0x36, 0x90, 0, 0x10, 0xfc, 0x47],
            &[0x8c, 0x05, 0x87, 0x07, 0xe0, 0x1b, 0x45, 0x93],
            &[2, 2],
            // The file, and the end
            &[4, 4, 0x10, 0],
            b"\\\0a\0.\0e\0f\0\0\0",
            &[0x7f, 0xff, 4, 0],
        ]
        .concat();
        assert_eq!(disk_option("gb", partition, "\\a.ef"), expected);
    }

    #[test]
    fn parses_disk_entries() {
        let partition = Uuid::new_v4();
        let option = LoadOption::parse(&disk_option(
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
        list.extend(node(END_DEVICE_PATH, END_ENTIRE_DEVICE_PATH, &[]));
        let option = LoadOption::parse(&load_option(ACTIVE, "debian", &list)).unwrap();
        assert_eq!(option.path.as_deref(), Some("\\EFI\\debian\\grubx64.efi"));
    }

    #[test]
    fn tolerates_malformed_entries() {
        let good = disk_option("debian", Uuid::new_v4(), "\\EFI\\debian\\shimx64.efi");

        // Cut off before the description ends
        assert_eq!(LoadOption::parse(&good[..5]), None);
        assert_eq!(LoadOption::parse(&good[..9]), None);
        assert_eq!(LoadOption::parse(&[]), None);

        // A device path cut short, or with a node too short to be one, still
        // leaves the description
        let cut = LoadOption::parse(&good[..good.len() - 30]).unwrap();
        assert_eq!(cut.description, "debian");
        let bad_node = LoadOption::parse(&load_option(ACTIVE, "odd", &[0x04, 0x04, 0, 0])).unwrap();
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
}
