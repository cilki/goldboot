//! Lays out the disk of a new image like that of the previous one.
//!
//! Two builds of the same config produce nearly the same files, but the
//! guest's filesystem puts them in other places each time, so deploying one
//! image over the other would rewrite nearly every block. Here the new files
//! are synced onto the previous image's filesystem instead, where whatever
//! didn't change keeps its blocks, and the result takes the place of the new
//! filesystem.
//!
//! Everything happens on raw copies of both disks, in plain files, so it takes
//! no root and nothing is lost when it fails. Every file is compared with the
//! new image's before the result is used.
//!
//! Only unencrypted ext4 filesystems at the same place on both disks are
//! reorganized.

use super::{
    alloy::{SECTOR, copy_range},
    ext4,
    qemu::create_qcow2,
    session::BuildSession,
};
use anyhow::{Context, Result, bail, ensure};
use goldboot::gpt::{PartitionEntry, read_gpt};
use goldboot_image::{
    HeaderEncryptionType, ImageHandle, Manifest,
    qcow::{Qcow3, qemu_img},
};
use nix::fcntl::{FallocateFlags, fallocate};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    ffi::OsString,
    fs::File,
    io::{Read, Seek, SeekFrom},
    ops::Range,
    path::Path,
    process::Command,
};
use tracing::{debug, info};
use uuid::Uuid;

/// A new image's disk, laid out like the previous image's.
pub struct Reorganized {
    pub disk: Qcow3,
    previous: Manifest,
    /// Holds the disk
    _dir: tempfile::TempDir,
}

impl Reorganized {
    /// Log how much of the image at `path`, made from this disk, is the same
    /// as in the previous image.
    pub fn log_unchanged(&self, path: &Path) -> Result<()> {
        let image = ImageHandle::open(path)?.load(None)?;
        let (unchanged, total) = unchanged_blocks(&image, &self.previous);
        info!(
            previous = %self.previous.primary_header.tag_str(),
            "{unchanged} of {total} blocks are the same as in the previous image"
        );
        Ok(())
    }
}

/// How many blocks of an image are in the same place in another one, and how
/// many it has. Free space that was wiped doesn't count: images have blocks of
/// zeros for it, which would make any two look alike.
fn unchanged_blocks(image: &Manifest, other: &Manifest) -> (usize, usize) {
    let blocks = |image: &Manifest| -> HashMap<u64, [u8; 32]> {
        let block_size = image.protected_header.block_size;
        let zeros: [u8; 32] = Sha256::digest(vec![0u8; block_size as usize]).into();
        let entries = &image.digest_table.digest_table;
        entries
            .iter()
            .filter(|entry| entry.digest != zeros)
            .map(|entry| (entry.block_offset, entry.digest))
            .collect()
    };
    let (image, other) = (blocks(image), blocks(other));
    let unchanged = image
        .iter()
        .filter(|(offset, digest)| other.get(offset) == Some(digest))
        .count();
    (unchanged, image.len())
}

/// Lay out a copy of `disk` like the previous image. Returns nothing if the
/// two have no filesystem in common that can be.
pub fn reorganize(
    disk: &Qcow3,
    previous: ImageHandle,
    work_dir: &Path,
    session: &BuildSession,
) -> Result<Option<Reorganized>> {
    let header = &previous.primary_header;
    let new_partitions = ext4_partitions(&mut disk.reader()?)?;
    if new_partitions.is_empty()
        || header.size != disk.header.size
        || header.encryption_type != HeaderEncryptionType::None
    {
        debug!("The previous image is no use to lay this one out");
        return Ok(None);
    }

    // On the filesystem of the other disks, since these can be as large
    let parent = work_dir.join("reorganize");
    std::fs::create_dir_all(&parent)?;
    let dir = tempfile::tempdir_in(&parent)?;
    let old_disk = dir.path().join("old.raw");
    let manifest = previous.load(None)?;
    manifest
        .write_from(&previous.path, &old_disk, |_, _| {})
        .context("failed to expand the previous image")?;

    let old_partitions = ext4_partitions(&mut File::open(&old_disk)?)?;
    let partitions = common_partitions(&new_partitions, &old_partitions);
    if partitions.is_empty() {
        debug!("The previous image is partitioned differently");
        return Ok(None);
    }

    info!(previous = %previous.primary_header.tag_str(), "Laying out the image like the previous one");
    let new_disk = dir.path().join("new.raw");
    qemu_img(&[&"convert", &"-O", &"raw", &disk.path, &new_disk])?;
    let mut reorganized = false;
    for partition in partitions {
        session.check_aborted()?;
        reorganized |= reorganize_partition(&new_disk, &old_disk, &partition, session)
            .with_context(|| format!("partition {}", partition.index))?;
    }
    if !reorganized {
        return Ok(None);
    }
    std::fs::remove_file(&old_disk)?;

    // Images are made from qcow2 disks
    let result = dir.path().join("new.qcow2");
    create_qcow2(&new_disk, &result)?;
    std::fs::remove_file(&new_disk)?;
    Ok(Some(Reorganized {
        disk: Qcow3::open(&result)?,
        previous: manifest,
        _dir: dir,
    }))
}

/// Sync the files of a partition's filesystem from the new disk onto the old
/// one, and put the result on the new one. Returns whether it could be done.
fn reorganize_partition(
    new_disk: &Path,
    old_disk: &Path,
    partition: &PartitionEntry,
    session: &BuildSession,
) -> Result<bool> {
    let range = partition.first_lba * SECTOR..(partition.last_lba + 1) * SECTOR;

    // Neither may need its journal replayed
    check(new_disk, &range, &["-p"], true)?;
    check(old_disk, &range, &["-p"], true)?;

    let new = ext4::open(new_disk, range.clone(), false)?;
    // Only to be read at first: one that can't be edited doesn't open otherwise
    if !ext4::same_options(&new, &ext4::open(old_disk, range.clone(), false)?) {
        info!(
            partition = partition.index,
            "Leaving a filesystem as it is, because it was made with other options than before"
        );
        return Ok(false);
    }
    if let Some(features) = ext4::uneditable_features(&new) {
        info!(
            partition = partition.index,
            %features,
            "Leaving a filesystem as it is, because one with these features can't be edited"
        );
        return Ok(false);
    }
    let old = ext4::open(old_disk, range.clone(), true)?;
    ext4::sync(&new, &old, session)?;
    old.finish()?;

    // Wipes free blocks too, so no contents of deleted files get into the image
    check(old_disk, &range, &["-p", "-E", "discard"], false)?;
    // Bootloaders and fstab go by these
    run(Command::new("tune2fs")
        .args(["-U", &Uuid::from_bytes(new.sb.uuid).to_string()])
        .args(["-L", &new.sb.volume_name])
        .arg(at_offset(old_disk, &range)))?;
    check(old_disk, &range, &["-n"], false)?;

    // Trust nothing: read everything back
    let old = ext4::open(old_disk, range.clone(), false)?;
    ext4::compare(&new, &old, session)?;

    let mut disk = File::options().read(true).write(true).open(new_disk)?;
    clear(&disk, &range)?;
    copy_range(
        &mut File::open(old_disk)?,
        &mut disk,
        range.start,
        range.start,
        range.end - range.start,
    )?;
    Ok(true)
}

/// How e2fsprogs takes a filesystem that isn't at the start of a file.
fn at_offset(disk: &Path, range: &Range<u64>) -> OsString {
    let mut name = disk.as_os_str().to_owned();
    name.push(format!("?offset={}", range.start));
    name
}

/// Run e2fsck on a filesystem. Fails if it finds an error, unless that's one it
/// corrected and `may_correct`.
fn check(disk: &Path, range: &Range<u64>, args: &[&str], may_correct: bool) -> Result<()> {
    let output = Command::new("e2fsck")
        .arg("-f")
        .args(args)
        .arg(at_offset(disk, range))
        .output()
        .context("failed to run e2fsck")?;
    match output.status.code() {
        Some(0) => Ok(()),
        Some(1) if may_correct => Ok(()),
        _ => bail!(
            "e2fsck found errors ({}): {}",
            output.status,
            String::from_utf8_lossy(&output.stdout).trim()
        ),
    }
}

/// Run a command, failing with what it wrote to stderr.
fn run(command: &mut Command) -> Result<()> {
    let program = command.get_program().to_string_lossy().into_owned();
    let output = command
        .output()
        .with_context(|| format!("failed to run {program}"))?;
    ensure!(
        output.status.success(),
        "{program} failed ({}): {}",
        output.status,
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(())
}

/// Make a range of a file read as zeros, without taking up space.
fn clear(file: &File, range: &Range<u64>) -> Result<()> {
    fallocate(
        file,
        FallocateFlags::FALLOC_FL_PUNCH_HOLE | FallocateFlags::FALLOC_FL_KEEP_SIZE,
        range.start as i64,
        (range.end - range.start) as i64,
    )
    .context("failed to clear the filesystem")
}

/// The partitions of a GPT disk that hold an ext4 filesystem.
fn ext4_partitions(disk: &mut (impl Read + Seek)) -> Result<Vec<PartitionEntry>> {
    let mut partitions = Vec::new();
    for partition in read_gpt(disk)?.into_iter().flat_map(|gpt| gpt.entries) {
        // s_magic of the superblock, which is 1 KiB into the partition. ext2
        // and ext3 have it too.
        let mut magic = [0u8; 2];
        disk.seek(SeekFrom::Start(partition.first_lba * SECTOR + 1024 + 56))?;
        disk.read_exact(&mut magic)?;
        if u16::from_le_bytes(magic) == 0xEF53 {
            partitions.push(partition);
        }
    }
    Ok(partitions)
}

/// The partitions that are at the same place on both disks.
fn common_partitions(new: &[PartitionEntry], old: &[PartitionEntry]) -> Vec<PartitionEntry> {
    let place = |p: &PartitionEntry| (p.index, p.first_lba, p.last_lba);
    new.iter()
        .filter(|new| old.iter().any(|old| place(old) == place(new)))
        .cloned()
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use goldboot::gpt::write_gpt;
    use goldboot_image::test_support::build_synthetic_image;
    use std::{
        io::{Cursor, Write},
        path::PathBuf,
    };
    use uuid::Uuid;

    const LINUX_FS_GUID: Uuid = Uuid::from_u128(0x0FC63DAF_8483_4772_8E79_3D69D8477DE4);

    fn partition(index: u32, first_lba: u64, last_lba: u64) -> PartitionEntry {
        PartitionEntry {
            index,
            type_guid: LINUX_FS_GUID,
            unique_guid: Uuid::new_v4(),
            first_lba,
            last_lba,
            attributes: 0,
            name: String::new(),
        }
    }

    #[test]
    fn ext4_partitions_are_found_by_their_superblock() -> Result<()> {
        let size = 8 << 20;
        let mut disk = Cursor::new(vec![0u8; size]);
        assert!(ext4_partitions(&mut disk)?.is_empty());

        let entries = [partition(1, 2048, 4095), partition(2, 4096, 8191)];
        write_gpt(&mut disk, size as u64, &entries)?;
        assert!(ext4_partitions(&mut disk)?.is_empty());

        disk.seek(SeekFrom::Start(4096 * 512 + 1024 + 56))?;
        disk.write_all(&[0x53, 0xEF])?;
        let found = ext4_partitions(&mut disk)?;
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].index, 2);
        Ok(())
    }

    #[test]
    fn only_partitions_at_the_same_place_are_common() {
        let new = [
            partition(1, 2048, 4095),
            partition(2, 4096, 8191),
            partition(3, 8192, 9999),
        ];
        let old = [
            partition(1, 2048, 4095),
            partition(2, 4096, 6143),
            partition(4, 8192, 9999),
        ];
        let common = common_partitions(&new, &old);
        assert_eq!(common.len(), 1);
        assert_eq!(common[0].index, 1);
    }

    #[test]
    fn unchanged_blocks_are_counted_by_place_and_content() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let image = |name: &str, blocks: &[Vec<u8>]| -> Result<Manifest> {
            let path = dir.path().join(name);
            build_synthetic_image(&path, blocks, 4096, None, None)?;
            ImageHandle::open(&path)?.load(None)
        };
        let block = |byte| vec![byte; 4096];
        let old = image("old.gb", &[block(1), block(2), block(3), block(0)])?;
        // The second block changed, and the last one is where none was
        let new = image(
            "new.gb",
            &[block(1), block(3), block(3), block(0), block(1)],
        )?;
        assert_eq!(unchanged_blocks(&new, &old), (2, 4));
        Ok(())
    }

    /// Where the filesystem is on the disks of these tests
    fn root() -> PartitionEntry {
        partition(1, 2048, 2048 + 64 * 2048 - 1)
    }

    /// Make a disk with a filesystem of the files that `fill` puts in a
    /// directory.
    fn disk(
        dir: &Path,
        name: &str,
        options: &[&str],
        fill: impl Fn(&Path) -> Result<()>,
    ) -> Result<PathBuf> {
        let files = dir.join(format!("{name}-files"));
        std::fs::create_dir(&files)?;
        fill(&files)?;
        let disk = dir.join(format!("{name}.raw"));
        File::create(&disk)?.set_len(66 << 20)?;
        run(Command::new("mke2fs")
            .args(["-q", "-t", "ext4", "-b", "4096", "-L", name])
            .args(options)
            .args(["-E", "offset=1048576", "-d"])
            .arg(&files)
            .arg(&disk)
            .arg("64M"))?;
        Ok(disk)
    }

    /// Change the filesystem of a disk with debugfs commands.
    fn debugfs(disk: &Path, commands: &str, dir: &Path) -> Result<()> {
        let file = dir.join("commands");
        std::fs::write(&file, commands)?;
        let output = Command::new("debugfs")
            .arg("-w")
            .arg("-f")
            .arg(&file)
            .arg(at_offset(disk, &(root().first_lba * SECTOR..0)))
            .output()?;
        // It succeeds whatever happens, and says its version first
        let errors = String::from_utf8_lossy(&output.stderr);
        ensure!(errors.lines().count() <= 1, "debugfs failed: {errors}");
        Ok(())
    }

    fn files_are_same(a: &Path, b: &Path) -> Result<()> {
        let range = root().first_lba * SECTOR..(root().last_lba + 1) * SECTOR;
        let (a, b) = (
            ext4::open(a, range.clone(), false)?,
            ext4::open(b, range, false)?,
        );
        ext4::compare(&a, &b, &BuildSession::new(false))
    }

    /// Bytes that aren't the same in any two blocks
    fn noise(seed: u8, len: usize) -> Vec<u8> {
        (0u32..)
            .flat_map(|i| -> [u8; 32] {
                Sha256::digest([&[seed], &i.to_le_bytes()[..]].concat()).into()
            })
            .take(len)
            .collect()
    }

    #[test]
    fn filesystems_are_laid_out_like_the_previous_one() -> Result<()> {
        use std::{
            fs::{create_dir, hard_link, write},
            os::unix::fs::symlink,
        };

        let dir = tempfile::tempdir()?;
        let secret = noise(9, 32);
        let old = disk(dir.path(), "old", &[], |files| {
            write(files.join("0-gone"), secret.repeat(50_000))?;
            write(files.join("same"), noise(1, 20 << 20))?;
            write(files.join("changed"), noise(2, 3 << 20))?;
            let shorter = [noise(3, 50_001), secret.repeat(1000)].concat();
            write(files.join("shorter"), shorter)?;
            write(files.join("becomes a directory"), "file")?;
            create_dir(files.join("becomes a file"))?;
            write(files.join("becomes a file/child"), "child")?;
            symlink("old target", files.join("symlink"))?;
            // a and b are one file, and so are c and d
            for (file, link) in [("a", "b"), ("c", "d")] {
                write(files.join(file), "linked")?;
                hard_link(files.join(file), files.join(link))?;
            }
            Ok(())
        })?;
        let new = disk(dir.path(), "new", &[], |files| {
            write(files.join("0-added"), noise(4, 1 << 20))?;
            write(files.join("same"), noise(1, 20 << 20))?;
            let mut changed = noise(2, 3 << 20);
            changed[1 << 20] ^= 1;
            changed.extend([0; 10_000]);
            write(files.join("changed"), changed)?;
            write(files.join("shorter"), noise(3, 50_001))?;
            create_dir(files.join("becomes a directory"))?;
            write(files.join("becomes a directory/new\nline \\"), "")?;
            write(files.join("becomes a file"), "file")?;
            symlink("new target", files.join("symlink"))?;
            // Now it's a and c, and the others are on their own
            for file in ["a", "b", "d"] {
                write(files.join(file), "linked")?;
            }
            hard_link(files.join("a"), files.join("c"))?;
            Ok(())
        })?;
        // Not with chmod, which a Nix sandbox refuses for setuid bits
        debugfs(
            &new,
            "set_inode_field \"/becomes a file\" mode 0104711",
            dir.path(),
        )?;
        let as_built = dir.path().join("as-built.raw");
        std::fs::copy(&new, &as_built)?;
        let previous = std::fs::read(&old)?;
        assert!(files_are_same(&new, &old).is_err());

        let session = BuildSession::new(false);
        assert!(reorganize_partition(&new, &old, &root(), &session)?);
        files_are_same(&new, &as_built)?;

        let result = std::fs::read(&new)?;
        assert!(previous.windows(32).any(|w| w == secret));
        assert!(!result.windows(32).any(|w| w == secret));
        let rewritten = |disk: &[u8]| {
            disk.chunks(4096)
                .zip(previous.chunks(4096))
                .filter(|(new, old)| new != old && new.iter().any(|b| *b != 0))
                .count()
        };
        // 1 MiB was added, about 22 MiB are the same, and the journal has what
        // was written
        let (as_built, result) = (rewritten(&std::fs::read(&as_built)?), rewritten(&result));
        assert!(as_built > 5000, "{as_built} blocks differed before");
        assert!(result < 1000, "{result} blocks differ");
        Ok(())
    }

    #[test]
    fn filesystems_with_other_options_are_left_alone() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let fill = |files: &Path| Ok(std::fs::write(files.join("file"), "content")?);
        let old = disk(dir.path(), "old", &["-O", "^metadata_csum"], fill)?;
        let new = disk(dir.path(), "new", &[], fill)?;
        let as_built = dir.path().join("as-built.raw");
        std::fs::copy(&new, &as_built)?;
        let session = BuildSession::new(false);
        assert!(!reorganize_partition(&new, &old, &root(), &session)?);
        files_are_same(&new, &as_built)?;
        Ok(())
    }

    #[test]
    fn filesystems_that_cant_be_edited_are_left_alone() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let fill = |content: &'static str| {
            move |files: &Path| Ok(std::fs::write(files.join("file"), content)?)
        };
        let old = disk(dir.path(), "old", &["-O", "casefold"], fill("old"))?;
        let new = disk(dir.path(), "new", &["-O", "casefold"], fill("new"))?;
        let as_built = dir.path().join("as-built.raw");
        std::fs::copy(&new, &as_built)?;
        let session = BuildSession::new(false);
        assert!(!reorganize_partition(&new, &old, &root(), &session)?);
        files_are_same(&new, &as_built)?;
        Ok(())
    }

    #[test]
    fn differing_files_are_noticed() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let original = disk(dir.path(), "original", &[], |files| {
            std::fs::write(files.join("file"), noise(1, 10_000))?;
            std::fs::hard_link(files.join("file"), files.join("link"))?;
            std::fs::write(files.join("other"), "other")?;
            Ok(())
        })?;
        let content = dir.path().join("content");
        std::fs::write(&content, noise(2, 10_000))?;
        let copy = dir.path().join("copy.raw");
        std::fs::copy(&original, &copy)?;
        files_are_same(&original, &copy)?;

        for change in [
            "set_inode_field /file mode 0100600",
            "set_inode_field /file uid 1234",
            "set_inode_field /file mtime 1",
            "set_inode_field /file flags 0x80010",
            "ea_set /file user.test value",
            "rm /link",
            "ln /other /another",
            "symlink /new target",
            &format!("rm /other\nwrite {} other", content.display()),
        ] {
            std::fs::copy(&original, &copy)?;
            debugfs(&copy, change, dir.path())?;
            assert!(files_are_same(&original, &copy).is_err(), "{change}");
        }
        Ok(())
    }
}
