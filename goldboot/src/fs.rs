use crate::gpt::PartitionEntry;
use anyhow::{Context, Result, anyhow, bail};
use nix::{
    fcntl::OFlag,
    mount::{MsFlags, mount, umount},
};
use std::{
    fs::{File, OpenOptions},
    io::{ErrorKind, Read, Seek, SeekFrom},
    os::{
        fd::AsRawFd,
        unix::fs::{FileTypeExt, OpenOptionsExt},
    },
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
    Btrfs,
    Xfs,
    F2fs,
}

/// The magic bytes that tell filesystems apart, and where in the partition they
/// are: the OEM ID in the boot sector of NTFS, and in the superblock of the
/// others. Btrfs comes last because its superblock is the furthest in, where
/// making another filesystem over it can leave it behind.
const MAGIC: [(Filesystem, usize, &[u8]); 5] = [
    (Filesystem::Ntfs, 3, b"NTFS    "),
    (Filesystem::Xfs, 0, b"XFSB"),
    (Filesystem::F2fs, 0x400, &0xF2F5_2010u32.to_le_bytes()),
    (Filesystem::Ext, 0x438, &0xEF53u16.to_le_bytes()),
    (Filesystem::Btrfs, 0x10040, b"_BHRfS_M"),
];

fn detect_filesystem(partition_path: &Path) -> Result<Option<Filesystem>> {
    let mut start = Vec::new();
    File::open(partition_path)?
        .take(0x10048)
        .read_to_end(&mut start)?;
    Ok(MAGIC
        .iter()
        .find(|(_, offset, magic)| start.get(*offset..offset + magic.len()) == Some(magic))
        .map(|(fs, ..)| *fs))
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
                Filesystem::Btrfs => resize_btrfs(&partition_path),
                Filesystem::Xfs => resize_xfs(&partition_path, expected_size),
                Filesystem::F2fs => resize_f2fs(&partition_path),
            }
        }
        None => {
            warn!(
                partition = %partition_path.display(),
                "FS extension skipped: not an ext2/3/4, Btrfs, XFS, F2FS or NTFS filesystem"
            );
            Ok(())
        }
    }
}

fn resize_ext(partition: &Path) -> Result<()> {
    // resize2fs refuses to operate on a filesystem that hasn't been checked
    // recently. `-f -p` forces a check in preen mode (auto-fix safe errors,
    // no prompts). Exit codes 0/1/2 indicate clean or auto-corrected; 4+
    // means uncorrected errors and we shouldn't proceed to resize.
    run(Command::new("e2fsck").args(["-f", "-p"]).arg(partition), 2)?;
    run(Command::new("resize2fs").arg(partition), 0)
}

fn resize_ntfs(partition: &Path) -> Result<()> {
    // Without a size, ntfsresize grows the filesystem to fill the partition.
    // The first --force lets it proceed on a volume marked for a consistency
    // check, the second skips its confirmation prompt.
    run(
        Command::new("ntfsresize")
            .args(["--force", "--force", "--no-progress-bar"])
            .arg(partition),
        0,
    )
}

fn resize_f2fs(partition: &Path) -> Result<()> {
    // The kernel can only shrink a mounted one
    run(Command::new("resize.f2fs").arg(partition), 0)
}

/// Run a program that fails with an exit code above `max_code`. With stdin
/// closed, a prompt reads EOF and aborts instead of hanging.
fn run(command: &mut Command, max_code: i32) -> Result<()> {
    let program = command.get_program().to_string_lossy().into_owned();
    let status = command
        .stdin(Stdio::null())
        .status()
        .with_context(|| format!("Failed to run {program}"))?;
    if status.code().is_none_or(|code| code > max_code) {
        bail!("{program} failed ({status})");
    }
    Ok(())
}

/// Btrfs and XFS are grown by the kernel, while they're mounted. The ioctls are
/// what `btrfs filesystem resize` and `xfs_growfs` come down to, and xfsprogs
/// would bring Python, ICU and systemd into the UKI.
mod ioctl {
    /// `struct btrfs_ioctl_vol_args`
    #[repr(C)]
    pub struct BtrfsVolArgs {
        pub fd: i64,
        pub name: [u8; 4088],
    }

    /// `struct xfs_fsop_geom_v1`
    #[repr(C)]
    #[derive(Default)]
    pub struct XfsGeometry {
        pub block_size: u32,
        unused: [u32; 6],
        pub max_inode_percent: u32,
        rest: [u64; 10],
    }

    /// `struct xfs_growfs_data`
    #[repr(C)]
    pub struct XfsGrowData {
        pub new_blocks: u64,
        pub max_inode_percent: u32,
    }

    nix::ioctl_write_ptr!(btrfs_resize, 0x94, 3, BtrfsVolArgs);
    nix::ioctl_read!(xfs_geometry, b'X', 100, XfsGeometry);
    nix::ioctl_write_ptr!(xfs_grow_data, b'X', 110, XfsGrowData);
}

fn resize_btrfs(partition: &Path) -> Result<()> {
    let mut args = ioctl::BtrfsVolArgs {
        fd: 0,
        name: [0; 4088],
    };
    args.name[..3].copy_from_slice(b"max");
    while_mounted(partition, "btrfs", None, |root| {
        // SAFETY: the kernel only reads `args`, which has the layout it expects
        let code = unsafe { ioctl::btrfs_resize(root.as_raw_fd(), &args) }?;
        // One of `enum btrfs_err_code`, e.g. for a balance that mounting resumed
        if code != 0 {
            bail!("Btrfs is busy with something else (code {code})");
        }
        Ok(())
    })
}

fn resize_xfs(partition: &Path, size: u64) -> Result<()> {
    // The kernel won't mount two with the same UUID otherwise, and this machine
    // may be running from the same image
    while_mounted(partition, "xfs", Some("nouuid"), |root| {
        let mut geometry = ioctl::XfsGeometry::default();
        // SAFETY: the kernel writes a struct with the layout of `geometry`
        unsafe { ioctl::xfs_geometry(root.as_raw_fd(), &mut geometry) }?;
        let grown = ioctl::XfsGrowData {
            new_blocks: size / u64::from(geometry.block_size),
            max_inode_percent: geometry.max_inode_percent,
        };
        // SAFETY: the kernel only reads `grown`, which has the layout it expects
        unsafe { ioctl::xfs_grow_data(root.as_raw_fd(), &grown) }?;
        Ok(())
    })
}

/// Mount a partition somewhere private for as long as `grow` takes, which is
/// given the filesystem's root directory.
fn while_mounted(
    partition: &Path,
    fs_type: &str,
    options: Option<&str>,
    grow: impl FnOnce(&File) -> Result<()>,
) -> Result<()> {
    // Not left to `TempDir` to delete: if unmounting failed, that would delete
    // the files of the filesystem
    let dir = tempfile::tempdir()?.keep();
    let result = mount(
        Some(partition),
        &dir,
        Some(fs_type),
        MsFlags::empty(),
        options,
    )
    .with_context(|| format!("Failed to mount {}", partition.display()))
    .and_then(|()| {
        let grown = File::open(&dir)
            .map_err(Into::into)
            .and_then(|root| grow(&root))
            .with_context(|| format!("Failed to grow {}", partition.display()));
        let unmounted =
            umount(&dir).with_context(|| format!("Failed to unmount {}", dir.display()));
        grown.and(unmounted)
    });
    let _ = std::fs::remove_dir(&dir);
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn detect(contents: &[(usize, &[u8])]) -> Option<Filesystem> {
        let mut buf = vec![0u8; 0x11000];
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
        assert_eq!(detect(&[(0, b"XFSB")]), Some(Filesystem::Xfs));
        let f2fs: (usize, &[u8]) = (0x400, &[0x10, 0x20, 0xF5, 0xF2]);
        assert_eq!(detect(&[f2fs]), Some(Filesystem::F2fs));
        let btrfs: (usize, &[u8]) = (0x10040, b"_BHRfS_M");
        assert_eq!(detect(&[btrfs]), Some(Filesystem::Btrfs));
        assert_eq!(detect(&[]), None);

        // What's left of a Btrfs that ext4 was made over
        assert_eq!(
            detect(&[(0x438, &[0x53, 0xEF]), btrfs]),
            Some(Filesystem::Ext)
        );
    }

    #[test]
    fn a_partition_smaller_than_the_superblocks_has_no_filesystem() {
        let mut file = tempfile::NamedTempFile::new().unwrap();
        file.write_all(&[0; 512]).unwrap();
        assert_eq!(detect_filesystem(file.path()).unwrap(), None);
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
