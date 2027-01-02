use anyhow::Result;
use binrw::{BinRead, BinWrite, binrw};
use std::{
    fs::{File, OpenOptions},
    io::{Cursor, Read, Seek, SeekFrom, Write},
    path::Path,
};
use tracing::{debug, info, trace};
use uuid::Uuid;

/// EFI System Partition type GUID.
pub const ESP_TYPE_GUID: Uuid = Uuid::from_u128(0xC12A7328_F81F_11D2_BA4B_00A0C93EC93B);

/// GPT partition name of the ESP created for goldboot.efi on multiboot
/// (alloy) disks.
pub const GOLDBOOT_ESP_NAME: &str = "goldboot-esp";

/// The size of the fields of a header, and of an entry; both can be larger.
const HEADER_SIZE: u32 = 92;
const ENTRY_SIZE: u32 = 128;

/// A GPT header, as it is on disk: it takes up a whole sector.
#[binrw]
#[brw(little, magic = b"EFI PART")]
#[derive(Clone)]
pub struct GptHeader {
    revision: u32,
    /// How many bytes of the sector `header_crc` covers
    pub header_size: u32,
    header_crc: u32,
    reserved: u32,
    pub my_lba: u64,
    pub alternate_lba: u64,
    pub first_usable_lba: u64,
    pub last_usable_lba: u64,
    #[br(map = Uuid::from_bytes_le)]
    #[bw(map = Uuid::to_bytes_le)]
    disk_guid: Uuid,
    pub part_entry_lba: u64,
    pub num_entries: u32,
    pub entry_size: u32,
    entries_crc: u32,
    /// The rest of the sector, kept as it was read
    rest: [u8; 420],
}

impl GptHeader {
    fn to_sector(&self) -> Result<Vec<u8>> {
        let mut sector = Cursor::new(Vec::with_capacity(512));
        self.write(&mut sector)?;
        Ok(sector.into_inner())
    }
}

/// A GPT partition entry, as it is on disk except for `index`.
///
/// GUIDs are stored in mixed-endian form (first three fields little-endian,
/// last two big-endian), which is `Uuid`'s `_le` byte order.
#[binrw]
#[brw(little)]
#[br(import(partition: u32))]
#[derive(Clone, Debug)]
pub struct PartitionEntry {
    /// 1-based partition number (index in the entries array + 1).
    #[br(calc = partition)]
    #[bw(ignore)]
    pub index: u32,
    #[br(map = Uuid::from_bytes_le)]
    #[bw(map = Uuid::to_bytes_le)]
    pub type_guid: Uuid,
    #[br(map = Uuid::from_bytes_le)]
    #[bw(map = Uuid::to_bytes_le)]
    pub unique_guid: Uuid,
    pub first_lba: u64,
    pub last_lba: u64,
    pub attributes: u64,
    /// Truncated to 36 UTF-16 code units on disk.
    #[br(map = |raw: [u16; 36]| {
        String::from_utf16_lossy(raw.split(|&c| c == 0).next().unwrap_or_default())
    })]
    #[bw(map = |name| {
        let mut units = name.encode_utf16();
        [(); 36].map(|_| units.next().unwrap_or(0))
    })]
    pub name: String,
}

impl PartitionEntry {
    pub fn is_used(&self) -> bool {
        self.type_guid != Uuid::nil()
    }

    /// Its size in sectors.
    pub fn sectors(&self) -> u64 {
        self.last_lba - self.first_lba + 1
    }
}

/// Parsed GPT: primary header, entries (only used ones), and the raw entries blob.
pub struct Gpt {
    pub header: GptHeader,
    pub entries: Vec<PartitionEntry>,
    /// Raw entries region (num_entries * entry_size bytes) — preserved so callers
    /// can mutate one entry and re-CRC the whole region.
    pub entries_raw: Vec<u8>,
}

/// Read and parse the primary GPT from `dest`. Returns `Ok(None)` if the GPT
/// signature is missing or the header fails basic sanity checks.
pub fn read_gpt<D: Read + Seek>(dest: &mut D) -> Result<Option<Gpt>> {
    dest.seek(SeekFrom::Start(512))?;
    let mut sector = [0u8; 512];
    dest.read_exact(&mut sector)?;
    let Ok(header) = GptHeader::read(&mut Cursor::new(sector)) else {
        trace!("No GPT signature found");
        return Ok(None);
    };

    if header.my_lba != 1
        || header.alternate_lba == 0
        || !(HEADER_SIZE..=512).contains(&header.header_size)
        || header.entry_size < ENTRY_SIZE
        || header.num_entries == 0
    {
        trace!(
            header.my_lba,
            header.alternate_lba, header.header_size, "GPT header looks invalid"
        );
        return Ok(None);
    }

    dest.seek(SeekFrom::Start(header.part_entry_lba * 512))?;
    let entry_size = header.entry_size as usize;
    let mut entries_raw = vec![0u8; header.num_entries as usize * entry_size];
    dest.read_exact(&mut entries_raw)?;

    let mut entries = Vec::new();
    for (index, raw) in (1..).zip(entries_raw.chunks_exact(entry_size)) {
        let entry = PartitionEntry::read_args(&mut Cursor::new(raw), (index,))?;
        if entry.is_used() {
            entries.push(entry);
        }
    }

    Ok(Some(Gpt {
        header,
        entries,
        entries_raw,
    }))
}

/// Write `entries_raw` and the GPT header `primary` where its `my_lba` and
/// `part_entry_lba` say, then the backup copies of both at the end of the disk:
/// the backup header at the primary's `alternate_lba` and the entries just
/// before it. Both headers get their CRCs recomputed; every other field is the
/// caller's to set.
fn write_gpt_headers<D: Write + Seek>(
    dest: &mut D,
    mut primary: GptHeader,
    entries_raw: &[u8],
) -> Result<()> {
    primary.entries_crc = crc32fast::hash(entries_raw);
    let backup = GptHeader {
        my_lba: primary.alternate_lba,
        alternate_lba: primary.my_lba,
        part_entry_lba: primary.alternate_lba - entries_raw.len().div_ceil(512) as u64,
        ..primary.clone()
    };

    for mut header in [primary, backup] {
        header.header_crc = 0;
        header.header_crc = crc32fast::hash(&header.to_sector()?[..header.header_size as usize]);

        dest.seek(SeekFrom::Start(header.part_entry_lba * 512))?;
        dest.write_all(entries_raw)?;
        dest.seek(SeekFrom::Start(header.my_lba * 512))?;
        dest.write_all(&header.to_sector()?)?;
    }
    Ok(())
}

/// Write a complete GPT onto a blank disk of `disk_size` bytes: protective MBR
/// at LBA 0, primary header + entries at LBA 1-33, and backup entries + header
/// at the end of the disk. A random disk GUID is generated.
///
/// `entries` occupy consecutive slots starting at partition 1; their `index`
/// fields are ignored.
pub fn write_gpt<D: Write + Seek>(
    dest: &mut D,
    disk_size: u64,
    entries: &[PartitionEntry],
) -> Result<()> {
    const NUM_ENTRIES: u32 = 128;

    let disk_last_lba = disk_size / 512 - 1;
    let entry_sectors = (NUM_ENTRIES * ENTRY_SIZE) as u64 / 512;
    let first_usable_lba = 2 + entry_sectors;
    let last_usable_lba = disk_last_lba - 1 - entry_sectors;

    if entries.len() > NUM_ENTRIES as usize {
        anyhow::bail!("Too many partitions: {}", entries.len());
    }
    for entry in entries {
        if entry.first_lba < first_usable_lba || entry.last_lba > last_usable_lba {
            anyhow::bail!(
                "Partition '{}' ({}-{}) outside usable range {}-{}",
                entry.name,
                entry.first_lba,
                entry.last_lba,
                first_usable_lba,
                last_usable_lba
            );
        }
    }

    let mut entries_raw = Cursor::new(vec![0u8; (NUM_ENTRIES * ENTRY_SIZE) as usize]);
    for entry in entries {
        entry.write(&mut entries_raw)?;
    }

    // Protective MBR: one 0xEE entry covering LBA 1 to the end of the disk.
    let mut mbr = [0u8; 512];
    mbr[446 + 1..446 + 4].copy_from_slice(&[0x00, 0x02, 0x00]);
    mbr[446 + 4] = 0xEE;
    mbr[446 + 5..446 + 8].copy_from_slice(&[0xFF, 0xFF, 0xFF]);
    mbr[446 + 8..446 + 12].copy_from_slice(&1u32.to_le_bytes());
    mbr[446 + 12..446 + 16].copy_from_slice(&(disk_last_lba.min(0xFFFF_FFFF) as u32).to_le_bytes());
    mbr[510] = 0x55;
    mbr[511] = 0xAA;
    dest.seek(SeekFrom::Start(0))?;
    dest.write_all(&mbr)?;

    let primary = GptHeader {
        revision: 0x0001_0000,
        header_size: HEADER_SIZE,
        header_crc: 0,
        reserved: 0,
        my_lba: 1,
        alternate_lba: disk_last_lba,
        first_usable_lba,
        last_usable_lba,
        disk_guid: Uuid::new_v4(),
        part_entry_lba: 2,
        num_entries: NUM_ENTRIES,
        entry_size: ENTRY_SIZE,
        entries_crc: 0,
        rest: [0; 420],
    };
    write_gpt_headers(dest, primary, entries_raw.get_ref())?;

    debug!(disk_size, partitions = entries.len(), "Wrote fresh GPT");
    Ok(())
}

/// Fit the GPT of the disk at `path` to the disk's real size, after an image
/// built for a smaller disk was written to it:
///
/// - the primary header's `AlternateLBA` and `LastUsableLBA` are set for the
///   disk's real last LBA,
/// - the backup header and its copy of the partition entries are written at
///   the end of the disk (the image has them where its own disk ended),
/// - the protective MBR is made to cover the whole disk, and
/// - with `extend`, the trailing partition (the one with the highest
///   `first_lba`) is grown up to `LastUsableLBA`.
///
/// Returns the trailing partition as it is now, if it was grown, for
/// [`crate::fs::resize_partition_fs`]. It's left alone when it already ends
/// within 1 MiB of `LastUsableLBA`. A disk without a GPT is left alone too.
pub fn fit_to_disk(path: &Path, extend: bool) -> Result<Option<PartitionEntry>> {
    let mut dest = OpenOptions::new().read(true).write(true).open(path)?;
    let Some(mut gpt) = read_gpt(&mut dest)? else {
        trace!("No GPT to fit to the disk");
        return Ok(None);
    };

    // A block device's metadata has no length, but seeking finds its end
    let disk_last_lba = dest.seek(SeekFrom::End(0))? / 512 - 1;
    // The backup header takes the last LBA, and its entries the ones before it
    let last_usable_lba = disk_last_lba - 1 - gpt.entries_raw.len().div_ceil(512) as u64;

    let mut extended = None;
    if extend && let Some(last) = gpt.entries.iter().max_by_key(|e| e.first_lba) {
        if last.last_lba + 2048 >= last_usable_lba {
            info!(
                partition = last.index,
                last_lba = last.last_lba,
                last_usable_lba,
                "Skipping partition extension: already at end of disk"
            );
        } else {
            info!(
                partition = last.index,
                first_lba = last.first_lba,
                last_lba = last_usable_lba,
                "Extended trailing partition to end of disk"
            );
            let grown = PartitionEntry {
                last_lba: last_usable_lba,
                ..last.clone()
            };
            let offset = (last.index as usize - 1) * gpt.header.entry_size as usize;
            grown.write(&mut Cursor::new(&mut gpt.entries_raw[offset..]))?;
            extended = Some(grown);
        }
    }

    fix_protective_mbr(&mut dest, disk_last_lba)?;

    gpt.header.alternate_lba = disk_last_lba;
    gpt.header.last_usable_lba = last_usable_lba;
    write_gpt_headers(&mut dest, gpt.header, &gpt.entries_raw)?;
    debug!(disk_last_lba, "Moved the backup GPT to the end of the disk");

    // The kernel is asked to re-read the partition table next, and would
    // read a stale GPT if this hadn't reached the disk
    dest.sync_all()?;
    Ok(extended)
}

/// Update the Protective MBR's sector-count field at LBA 0 to reflect the
/// actual disk size. Cosmetic only — the kernel uses the GPT directly — but
/// silences `fdisk` / `parted` warnings like
/// "GPT PMBR size mismatch (X != Y) will be corrected by write".
fn fix_protective_mbr(dest: &mut File, disk_last_lba: u64) -> Result<()> {
    dest.seek(SeekFrom::Start(0))?;
    let mut mbr = [0u8; 512];
    dest.read_exact(&mut mbr)?;
    // Require boot signature and a protective-type entry at the first slot.
    if mbr[510] != 0x55 || mbr[511] != 0xAA || mbr[446 + 4] != 0xEE {
        trace!("LBA 0 is not a recognizable Protective MBR; leaving it alone");
        return Ok(());
    }
    // Sector count is capped at 0xFFFFFFFF for disks larger than 2 TiB.
    let count = disk_last_lba.min(0xFFFF_FFFF) as u32;
    mbr[446 + 12..446 + 16].copy_from_slice(&count.to_le_bytes());
    dest.seek(SeekFrom::Start(0))?;
    dest.write_all(&mbr)?;
    Ok(())
}

/// Open `path`, parse its GPT, and return the first partition entry whose
/// type GUID is the EFI System Partition GUID.
///
/// Multiboot (alloy) disks carry several ESPs and rely on the goldboot ESP
/// being partition 1, so "first ESP" resolves to the chain-loader.
pub fn find_esp(path: &Path) -> Result<Option<PartitionEntry>> {
    let mut f = OpenOptions::new().read(true).open(path)?;
    let Some(gpt) = read_gpt(&mut f)? else {
        return Ok(None);
    };
    Ok(gpt
        .entries
        .into_iter()
        .find(|e| e.type_guid == ESP_TYPE_GUID))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_entries() -> Vec<PartitionEntry> {
        vec![
            PartitionEntry {
                index: 1,
                type_guid: ESP_TYPE_GUID,
                unique_guid: Uuid::new_v4(),
                first_lba: 2048,
                last_lba: 4095,
                attributes: 0,
                name: "EFI system partition".into(),
            },
            PartitionEntry {
                index: 2,
                type_guid: Uuid::from_u128(0x0FC63DAF_8483_4772_8E79_3D69D8477DE4),
                unique_guid: Uuid::new_v4(),
                first_lba: 4096,
                last_lba: 8191,
                attributes: 1 << 62,
                name: "root".into(),
            },
        ]
    }

    #[test]
    fn write_gpt_read_gpt_round_trip() -> Result<()> {
        let disk_size: u64 = 16 * 1024 * 1024;
        let mut disk = Cursor::new(vec![0u8; disk_size as usize]);
        let entries = test_entries();
        write_gpt(&mut disk, disk_size, &entries)?;

        let gpt = read_gpt(&mut disk)?.expect("GPT not found after write");
        assert_eq!(gpt.entries.len(), entries.len());
        for (parsed, original) in gpt.entries.iter().zip(entries.iter()) {
            assert_eq!(parsed.type_guid, original.type_guid);
            assert_eq!(parsed.unique_guid, original.unique_guid);
            assert_eq!(parsed.first_lba, original.first_lba);
            assert_eq!(parsed.last_lba, original.last_lba);
            assert_eq!(parsed.attributes, original.attributes);
            assert_eq!(parsed.name, original.name);
        }

        let disk_last_lba = disk_size / 512 - 1;
        assert_eq!(gpt.header.my_lba, 1);
        assert_eq!(gpt.header.alternate_lba, disk_last_lba);
        assert_eq!(gpt.header.first_usable_lba, 34);
        assert_eq!(gpt.header.last_usable_lba, disk_last_lba - 33);
        Ok(())
    }

    #[test]
    fn write_gpt_backup_matches_primary_entries() -> Result<()> {
        let disk_size: u64 = 16 * 1024 * 1024;
        let mut disk = Cursor::new(vec![0u8; disk_size as usize]);
        write_gpt(&mut disk, disk_size, &test_entries())?;

        let disk_last_lba = disk_size / 512 - 1;
        let buf = disk.into_inner();
        let primary_entries = &buf[2 * 512..(2 + 32) * 512];
        let backup_entries =
            &buf[(disk_last_lba - 32) as usize * 512..disk_last_lba as usize * 512];
        assert_eq!(primary_entries, backup_entries);

        // Backup header signature present at the last LBA
        assert_eq!(
            &buf[disk_last_lba as usize * 512..disk_last_lba as usize * 512 + 8],
            b"EFI PART"
        );
        Ok(())
    }

    /// A disk of `disk_size` bytes holding an image of a 16 MiB disk, whose
    /// trailing partition ends at `last_lba`.
    fn deployed_disk(last_lba: u64, disk_size: u64) -> Result<tempfile::NamedTempFile> {
        let image_size: u64 = 16 * 1024 * 1024;
        let mut entries = test_entries();
        entries[1].last_lba = last_lba;
        let mut image = Cursor::new(vec![0u8; image_size as usize]);
        write_gpt(&mut image, image_size, &entries)?;

        let mut disk = tempfile::NamedTempFile::new()?;
        disk.write_all(image.get_ref())?;
        disk.as_file().set_len(disk_size)?;
        Ok(disk)
    }

    /// Check that the primary and backup GPT of `disk` are where a disk of
    /// its size has them, agree, and carry valid checksums. Returns the
    /// primary.
    fn check_fitted(disk: &Path) -> Result<Gpt> {
        let buf = std::fs::read(disk)?;
        let disk_last_lba = buf.len() as u64 / 512 - 1;
        let gpt = read_gpt(&mut Cursor::new(&buf))?.expect("no GPT");
        assert_eq!(gpt.header.alternate_lba, disk_last_lba);
        assert_eq!(gpt.header.last_usable_lba, disk_last_lba - 33);

        let field =
            |sector: &[u8], at: usize| u64::from_le_bytes(sector[at..at + 8].try_into().unwrap());
        let backup = &buf[disk_last_lba as usize * 512..][..512];
        assert_eq!(&backup[0..8], b"EFI PART");
        assert_eq!(field(backup, 24), disk_last_lba, "MyLBA");
        assert_eq!(field(backup, 32), 1, "AlternateLBA");
        assert_eq!(field(backup, 48), disk_last_lba - 33, "LastUsableLBA");
        assert_eq!(field(backup, 72), disk_last_lba - 32, "PartitionEntryLBA");
        let backup_entries = &buf[(disk_last_lba - 32) as usize * 512..][..32 * 512];
        assert_eq!(backup_entries, gpt.entries_raw);

        for sector in [&buf[512..1024], backup] {
            let mut header = sector[..gpt.header.header_size as usize].to_vec();
            let stored = u32::from_le_bytes(header[16..20].try_into().unwrap());
            header[16..20].fill(0);
            assert_eq!(crc32fast::hash(&header), stored, "header CRC");
            let entries_crc = u32::from_le_bytes(header[88..92].try_into().unwrap());
            assert_eq!(
                crc32fast::hash(&gpt.entries_raw),
                entries_crc,
                "entries CRC"
            );
        }

        // The protective MBR covers the disk
        let sectors = u32::from_le_bytes(buf[446 + 12..446 + 16].try_into().unwrap());
        assert_eq!(sectors as u64, disk_last_lba);
        Ok(gpt)
    }

    #[test]
    fn fit_to_disk_moves_the_backup_gpt() -> Result<()> {
        let disk = deployed_disk(8191, 64 * 1024 * 1024)?;
        assert!(fit_to_disk(disk.path(), false)?.is_none());

        let gpt = check_fitted(disk.path())?;
        assert_eq!(gpt.entries[1].last_lba, 8191);
        Ok(())
    }

    #[test]
    fn fit_to_disk_extends_the_trailing_partition() -> Result<()> {
        let disk_size: u64 = 64 * 1024 * 1024;
        let last_usable_lba = disk_size / 512 - 34;
        let disk = deployed_disk(8191, disk_size)?;
        let extended = fit_to_disk(disk.path(), true)?.expect("nothing was extended");
        assert_eq!(
            (extended.index, extended.first_lba, extended.last_lba),
            (2, 4096, last_usable_lba)
        );

        let gpt = check_fitted(disk.path())?;
        assert_eq!(gpt.entries[0].last_lba, 4095);
        assert_eq!(gpt.entries[1].last_lba, last_usable_lba);
        assert_eq!(gpt.entries[1].name, "root");
        Ok(())
    }

    #[test]
    fn fit_to_disk_leaves_a_partition_at_the_end_alone() -> Result<()> {
        // The trailing partition fills the image's disk, and the disk it was
        // written to is less than 1 MiB larger
        let last_lba = 16 * 1024 * 1024 / 512 - 34;
        let disk = deployed_disk(last_lba, 16 * 1024 * 1024 + 512 * 1024)?;
        assert!(fit_to_disk(disk.path(), true)?.is_none());

        // The backup GPT still moves
        let gpt = check_fitted(disk.path())?;
        assert_eq!(gpt.entries[1].last_lba, last_lba);
        Ok(())
    }

    #[test]
    fn fit_to_disk_leaves_a_disk_without_a_gpt_alone() -> Result<()> {
        let mut disk = tempfile::NamedTempFile::new()?;
        disk.write_all(&[7u8; 1024 * 1024])?;
        assert!(fit_to_disk(disk.path(), true)?.is_none());
        assert!(std::fs::read(disk.path())? == [7u8; 1024 * 1024]);
        Ok(())
    }

    #[test]
    fn write_gpt_rejects_out_of_range_partition() {
        let disk_size: u64 = 16 * 1024 * 1024;
        let mut disk = Cursor::new(vec![0u8; disk_size as usize]);
        let mut entries = test_entries();
        entries[1].last_lba = disk_size / 512; // beyond the disk
        assert!(write_gpt(&mut disk, disk_size, &entries).is_err());
    }
}
