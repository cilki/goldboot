use crate::gpt::PartitionEntry;
use anyhow::{Context, Result, anyhow};
use nix::fcntl::OFlag;
use std::{
    fs::{File, OpenOptions},
    io::{ErrorKind, Read, Seek, SeekFrom},
    os::unix::fs::{FileTypeExt, OpenOptionsExt},
    path::{Path, PathBuf},
    process::{Command, Stdio},
};
use tracing::{info, warn};

/// Resolve the partition device path for `parent` at `index`. Linux's naming
/// convention appends `p` between the parent name and the partition number
/// when the parent name ends in a digit (`/dev/nvme0n1` → `/dev/nvme0n1p2`,
/// `/dev/mmcblk0` → `/dev/mmcblk0p2`, `/dev/loop0` → `/dev/loop0p2`),
/// otherwise just the number (`/dev/sda` → `/dev/sda2`).
pub fn partition_device_path(parent: &Path, index: u32) -> PathBuf {
    let name = parent
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or_default();
    let suffix = if name.chars().last().is_some_and(|c| c.is_ascii_digit()) {
        format!("p{index}")
    } else {
        index.to_string()
    };
    let mut out = parent.as_os_str().to_owned();
    out.push(&suffix);
    PathBuf::from(out)
}

pub fn is_block_device(path: &Path) -> bool {
    std::fs::metadata(path)
        .map(|m| m.file_type().is_block_device())
        .unwrap_or(false)
}

/// Whether the kernel is using a block device or any of its partitions: one is
/// mounted, or it's part of swap, LVM, RAID, or an open encrypted volume. Each
/// of those claims the device, and opening it with `O_EXCL` fails while
/// something else has a claim on it.
pub fn is_in_use(device: &Path) -> std::io::Result<bool> {
    match OpenOptions::new()
        .read(true)
        .custom_flags(OFlag::O_EXCL.bits())
        .open(device)
    {
        Ok(_) => Ok(false),
        Err(e) if e.kind() == ErrorKind::ResourceBusy => Ok(true),
        Err(e) => Err(e),
    }
}

/// A filesystem that [`resize_partition_fs`] knows how to grow.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Filesystem {
    Ext,
    Ntfs,
}

/// Read the first 2 KiB of the partition and check for filesystem magic
/// bytes: the `"NTFS    "` OEM ID at offset 3 of the NTFS boot sector, or the
/// ext2/3/4 superblock magic `0xEF53` at offset `0x438` (offset `0x38` within
/// the superblock, which starts 1024 bytes into the partition).
fn detect_filesystem(partition_path: &Path) -> Result<Option<Filesystem>> {
    let mut f = OpenOptions::new().read(true).open(partition_path)?;
    let mut buf = [0u8; 2048];
    f.read_exact(&mut buf)?;
    if &buf[3..11] == b"NTFS    " {
        Ok(Some(Filesystem::Ntfs))
    } else if buf[0x438] == 0x53 && buf[0x439] == 0xEF {
        Ok(Some(Filesystem::Ext))
    } else {
        Ok(None)
    }
}

/// Refresh the kernel's per-partition size cache after the GPT entry was
/// changed. `partprobe` (BLKRRPART) only works when no partition on the
/// device is open — in our flow that's usually true, but we also run
/// `partx -u` which uses `BLKPG_RESIZE_PARTITION` to update individual
/// partitions even when siblings are held open. Finally, `udevadm settle`
/// blocks until udev finishes processing the resulting change events so the
/// /dev node is up to date by the time the filesystem resize opens it.
fn refresh_partition_table(parent: &Path) {
    let _ = Command::new("partprobe").arg(parent).status();
    match Command::new("partx").arg("-u").arg(parent).status() {
        Ok(s) if !s.success() => warn!(
            target = %parent.display(),
            status = ?s.code(),
            "partx -u returned non-zero status"
        ),
        Err(err) => warn!(
            target = %parent.display(),
            error = ?err,
            "partx not available; kernel partition size may remain stale"
        ),
        _ => {}
    }
    let _ = Command::new("udevadm").arg("settle").status();
}

/// After [`crate::gpt::fit_to_disk`] grew the trailing partition's GPT entry
/// to `extended`, refresh the kernel's view of the partition table and resize
/// the filesystem inside the partition to fill the new space.
///
/// Silently no-op when `parent` is not a block device (e.g. deploying to a
/// regular file): there's no partition device node to address and no kernel
/// state to refresh.
pub fn resize_partition_fs(parent: &Path, extended: &PartitionEntry) -> Result<()> {
    if !is_block_device(parent) {
        info!(
            target = %parent.display(),
            "FS extension skipped: output is not a block device"
        );
        return Ok(());
    }

    refresh_partition_table(parent);

    let partition_path = partition_device_path(parent, extended.index);
    if !partition_path.exists() {
        return Err(anyhow!(
            "Partition device {} does not exist after partx",
            partition_path.display()
        ));
    }

    // Sanity check: confirm the kernel actually picked up the new partition
    // size. Without this guard, a stale kernel size silently turns the resize
    // into a no-op (the filesystem is "already" the partition size as far as
    // the kernel knows), and the disk reboots with the same small FS.
    let expected_size = extended.sectors() * 512;
    let kernel_size = File::open(&partition_path)?.seek(SeekFrom::End(0))?;
    if kernel_size != expected_size {
        return Err(anyhow!(
            "Kernel partition size for {} is {} bytes but GPT says {} bytes; \
             partition table refresh failed",
            partition_path.display(),
            kernel_size,
            expected_size,
        ));
    }

    match detect_filesystem(&partition_path)? {
        Some(fs) => {
            info!(
                partition = %partition_path.display(),
                size_bytes = expected_size,
                filesystem = ?fs,
                "Resizing filesystem to fill partition"
            );
            match fs {
                Filesystem::Ext => resize_ext(&partition_path),
                Filesystem::Ntfs => resize_ntfs(&partition_path),
            }
        }
        None => {
            warn!(
                partition = %partition_path.display(),
                "FS extension skipped: not an ext2/3/4 or NTFS filesystem"
            );
            Ok(())
        }
    }
}

fn resize_ext(partition_path: &Path) -> Result<()> {
    // resize2fs refuses to operate on a filesystem that hasn't been checked
    // recently. `-f -p` forces a check in preen mode (auto-fix safe errors,
    // no prompts). Exit codes 0/1/2 indicate clean or auto-corrected; 4+
    // means uncorrected errors and we shouldn't proceed to resize.
    let fsck = Command::new("e2fsck")
        .arg("-f")
        .arg("-p")
        .arg(partition_path)
        .status()
        .context("Failed to run e2fsck")?;
    let fsck_code = fsck.code().unwrap_or(-1);
    if !matches!(fsck_code, 0..=2) {
        return Err(anyhow!(
            "e2fsck {} exited with status {}; refusing to resize",
            partition_path.display(),
            fsck_code,
        ));
    }

    let status = Command::new("resize2fs")
        .arg(partition_path)
        .status()
        .context("Failed to run resize2fs")?;
    if !status.success() {
        return Err(anyhow!(
            "resize2fs {} exited with status {:?}",
            partition_path.display(),
            status.code()
        ));
    }
    Ok(())
}

fn resize_ntfs(partition_path: &Path) -> Result<()> {
    // Without a size, ntfsresize grows the filesystem to fill the partition.
    // The first --force lets it proceed on a volume marked for a consistency
    // check, the second skips its confirmation prompt. With stdin closed, any
    // other prompt reads EOF and aborts instead of hanging.
    let status = Command::new("ntfsresize")
        .arg("--force")
        .arg("--force")
        .arg("--no-progress-bar")
        .arg(partition_path)
        .stdin(Stdio::null())
        .status()
        .context("Failed to run ntfsresize")?;
    if !status.success() {
        return Err(anyhow!(
            "ntfsresize {} exited with status {:?}",
            partition_path.display(),
            status.code()
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn detect(contents: &[(usize, &[u8])]) -> Option<Filesystem> {
        let mut buf = [0u8; 4096];
        for (offset, bytes) in contents {
            buf[*offset..*offset + bytes.len()].copy_from_slice(bytes);
        }
        let mut file = tempfile::NamedTempFile::new().unwrap();
        file.write_all(&buf).unwrap();
        detect_filesystem(file.path()).unwrap()
    }

    #[test]
    fn detects_filesystems() {
        assert_eq!(detect(&[(3, b"NTFS    ")]), Some(Filesystem::Ntfs));
        assert_eq!(detect(&[(0x438, &[0x53, 0xEF])]), Some(Filesystem::Ext));
        assert_eq!(detect(&[]), None);
    }

    #[test]
    fn partition_device_paths() {
        let path = |parent: &str, index| partition_device_path(Path::new(parent), index);
        assert_eq!(path("/dev/sdb", 1), Path::new("/dev/sdb1"));
        assert_eq!(path("/dev/nvme0n1", 2), Path::new("/dev/nvme0n1p2"));
        assert_eq!(path("/dev/mmcblk0", 3), Path::new("/dev/mmcblk0p3"));
        // A bare device name, as the boot menu labels partitions
        assert_eq!(path("vda", 2), Path::new("vda2"));
    }
}
