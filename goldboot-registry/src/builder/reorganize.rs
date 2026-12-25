//! Lays out the disk of a new image like that of the previous one.
//!
//! Two builds of the same config produce nearly the same files, but the
//! guest's filesystem puts them in other places each time, so deploying one
//! image over the other would rewrite nearly every block. Here the new files
//! are synced onto the previous image's filesystem instead, where whatever
//! didn't change keeps its blocks, and the result takes the place of the new
//! filesystem.
//!
//! That takes a Linux that can mount both. It's a small VM (Alpine's netboot
//! kernel and `assets/reorganize/init`), so the registry doesn't need root or
//! the filesystem's tools. The VM is the host's architecture, whatever the
//! image's is, and works on copies of both disks, so nothing is lost when it
//! fails.
//!
//! Only ext4 filesystems at the same place on both disks are reorganized.

use super::{
    ovmf::qemu_arch,
    qemu::{Accel, LineLog, OsCategory, die_with_parent, select_accel, serial_tty},
    resources::VmResources,
    session::BuildSession,
    sources::SourceCache,
};
use anyhow::{Context, Result, bail};
use goldboot::gpt::{PartitionEntry, read_gpt};
use goldboot_image::{HeaderEncryptionType, ImageArch, ImageHandle, qcow::Qcow3};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    fs::File,
    io::{Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, Instant},
};
use tracing::{debug, info};

/// The init of the VM.
const INIT: &[u8] = include_bytes!("../../assets/reorganize/init");

/// What the VM's init writes to the serial console when it succeeded.
const DONE: &str = "goldboot: exit 0";

/// Alpine's branch of the netboot files below, which the VM's packages are
/// from too.
const ALPINE: &str = "https://dl-cdn.alpinelinux.org/alpine/v3.24";
const NETBOOT: &str = "netboot-3.24.4";

/// How long the VM may take. Without KVM, a large image takes a while.
const TIMEOUT: Duration = Duration::from_secs(2 * 60 * 60);

/// The files the VM boots from.
struct Netboot {
    kernel: PathBuf,
    initramfs: PathBuf,
    modloop: PathBuf,
}

impl Netboot {
    /// Download the files unless they're cached.
    fn get(arch: ImageArch, sources: &SourceCache) -> Result<Self> {
        let (name, kernel, initramfs, modloop) = match arch {
            ImageArch::Amd64 => (
                "x86_64",
                "1e8ac7aebfab3f0fcb443eae94ad320efbbda51be91b928c32ca1740b44ebe9d",
                "cf39ceb8bd232584851218bf827668e07818cba82aeea784b1cc03969d01c3a5",
                "eec84cd824a1ca8bce757379f92023b2077039810fabf4a64eb3eb4f9de3a1ef",
            ),
            ImageArch::Arm64 => (
                "aarch64",
                "cd05fed9e617b5df93dc62ece9b78c422fd94e9b432a2f7c092714b139d5eef4",
                "189402937646965374ef2df5d37f76467135179ae168c88175df2fe3e264a0b0",
                "a726889467d1d4fefa4ba1ed710f28b9db1fbd019ca3eba2d4c6c65b33536343",
            ),
            _ => bail!("no VM to reorganize images in on {arch}"),
        };
        let get = |file: &str, sha256: &str| -> Result<PathBuf> {
            let url = format!("{ALPINE}/releases/{name}/{NETBOOT}/{file}");
            Ok(sources.get(url, Some(format!("sha256:{sha256}")))?.into())
        };
        Ok(Self {
            kernel: get("vmlinuz-virt", kernel)?,
            initramfs: get("initramfs-virt", initramfs)?,
            modloop: get("modloop-virt", modloop)?,
        })
    }
}

/// A new image's disk, laid out like the previous image's.
pub struct Reorganized {
    pub disk: Qcow3,
    previous: ImageHandle,
    /// Holds the disk
    _dir: tempfile::TempDir,
}

impl Reorganized {
    /// Log how much of the image at `path`, made from this disk, is the same
    /// as in the previous image.
    pub fn log_unchanged(&self, path: &Path) -> Result<()> {
        let mut image = ImageHandle::open(path)?;
        image.load(None)?;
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
fn unchanged_blocks(image: &ImageHandle, other: &ImageHandle) -> (usize, usize) {
    let blocks = |image: &ImageHandle| -> HashMap<u64, [u8; 32]> {
        let block_size = image.protected_header.as_ref().map_or(0, |h| h.block_size);
        let zeros: [u8; 32] = Sha256::digest(vec![0u8; block_size as usize]).into();
        image
            .digest_table
            .iter()
            .flat_map(|t| &t.digest_table)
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
    mut previous: ImageHandle,
    work_dir: &Path,
    no_accel: bool,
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
    previous.load(None)?;
    previous
        .write(&old_disk, |_, _| {})
        .context("failed to expand the previous image")?;

    let old_partitions = ext4_partitions(&mut File::open(&old_disk)?)?;
    let partitions = common_partitions(&new_partitions, &old_partitions);
    if partitions.is_empty() {
        debug!("The previous image is partitioned differently");
        return Ok(None);
    }

    info!(previous = %previous.primary_header.tag_str(), "Laying out the image like the previous one");
    let new_disk = dir.path().join("new.qcow2");
    std::fs::copy(&disk.path, &new_disk)?;
    let sources = SourceCache::open(work_dir.join("sources"))?;
    run_vm(
        &new_disk,
        &old_disk,
        &partitions,
        &sources,
        dir.path(),
        no_accel,
        session,
    )?;
    std::fs::remove_file(&old_disk)?;

    Ok(Some(Reorganized {
        disk: Qcow3::open(&new_disk)?,
        previous,
        _dir: dir,
    }))
}

/// The partitions of a GPT disk that hold an ext4 filesystem.
fn ext4_partitions(disk: &mut (impl Read + Seek)) -> Result<Vec<PartitionEntry>> {
    let mut partitions = Vec::new();
    for partition in read_gpt(disk)?.into_iter().flat_map(|gpt| gpt.entries) {
        // s_magic of the superblock, which is 1 KiB into the partition. ext2
        // and ext3 have it too; the VM's ext4 driver mounts them all.
        let mut magic = [0u8; 2];
        disk.seek(SeekFrom::Start(partition.first_lba * 512 + 1024 + 56))?;
        disk.read_exact(&mut magic)?;
        if u16::from_le_bytes(magic) == 0xEF53 {
            partitions.push(partition);
        }
    }
    Ok(partitions)
}

/// The numbers of the partitions that are at the same place on both disks.
fn common_partitions(new: &[PartitionEntry], old: &[PartitionEntry]) -> Vec<u32> {
    let place = |p: &PartitionEntry| (p.index, p.first_lba, p.last_lba);
    new.iter()
        .filter(|new| old.iter().any(|old| place(old) == place(new)))
        .map(|new| new.index)
        .collect()
}

/// Add a file to an initramfs, which the kernel unpacks over what's in it.
fn append_to_initramfs(initramfs: &mut Vec<u8>, name: &str, content: &[u8]) {
    // An archive has to start at a multiple of 4 bytes, and so do the parts
    // of its entries
    let pad = |archive: &mut Vec<u8>| archive.resize(archive.len().next_multiple_of(4), 0);
    pad(initramfs);
    for (name, mode, content) in [(name, 0o100755, content), ("TRAILER!!!", 0, b"")] {
        initramfs.extend(b"070701");
        for field in [
            0, // inode
            mode,
            0, // user
            0, // group
            1, // links
            0, // modification time
            content.len(),
            0, // device (major and minor)
            0,
            0, // device a node is for (major and minor)
            0,
            name.len() + 1,
            0, // checksum
        ] {
            initramfs.extend(format!("{field:08X}").as_bytes());
        }
        initramfs.extend(name.as_bytes());
        initramfs.push(0);
        pad(initramfs);
        initramfs.extend(content);
        pad(initramfs);
    }
}

/// Run the VM that syncs the given partitions of the new disk onto the old
/// one, and puts the result on the new one.
fn run_vm(
    new_disk: &Path,
    old_disk: &Path,
    partitions: &[u32],
    sources: &SourceCache,
    dir: &Path,
    no_accel: bool,
    session: &BuildSession,
) -> Result<()> {
    let arch: ImageArch = std::env::consts::ARCH.to_string().try_into()?;
    let accel = select_accel(arch, no_accel)?;
    let netboot = Netboot::get(arch, sources)?;

    let initramfs = dir.join("initramfs");
    let mut content = std::fs::read(&netboot.initramfs)?;
    append_to_initramfs(&mut content, "init", INIT);
    std::fs::write(&initramfs, content)?;

    // Parameters the kernel doesn't know become the init's environment
    let partitions: Vec<String> = partitions.iter().map(u32::to_string).collect();
    let cmdline = format!(
        "console={} panic=-1 quiet goldboot_repository={ALPINE}/main goldboot_partitions={}",
        serial_tty(arch).trim_start_matches("/dev/"),
        partitions.join(","),
    );
    let machine = match arch {
        ImageArch::Arm64 => "virt,gic-version=max",
        _ => "pc",
    };
    let resources = VmResources::default_for(OsCategory::Linux).fit_host();

    let serial = dir.join("serial.log");
    let mut command = Command::new(format!("qemu-system-{}", qemu_arch(arch)?));
    command
        .args(["-nodefaults", "-no-reboot", "-display", "none"])
        .args(["-machine", &format!("{machine},accel={accel}")])
        .args([
            "-cpu",
            match accel {
                Accel::Kvm => "host",
                Accel::Tcg => "max",
            },
        ])
        .args(["-m", &format!("{}M", resources.memory_mib)])
        .args(["-smp", &resources.cpus.to_string()])
        .args(["-serial", &format!("file:{}", serial.display())])
        .arg("-kernel")
        .arg(&netboot.kernel)
        .arg("-initrd")
        .arg(&initramfs)
        .args(["-append", &cmdline])
        .args(["-netdev", "user,id=net"])
        .args(["-device", "virtio-net-pci,netdev=net"]);
    for (id, path, options) in [
        // Discarded blocks have to stay out of the image. Neither disk is
        // worth anything if the host crashes, so don't wait for writes.
        (
            "new",
            new_disk,
            "format=qcow2,discard=unmap,detect-zeroes=unmap,cache=unsafe",
        ),
        (
            "old",
            old_disk,
            "format=raw,discard=unmap,detect-zeroes=unmap,cache=unsafe",
        ),
        ("modloop", &netboot.modloop, "format=raw,read-only=on"),
    ] {
        command
            .args([
                "-drive",
                &format!("file={},if=none,id={id},{options}", path.display()),
            ])
            .args(["-device", &format!("virtio-blk-pci,drive={id},serial={id}")]);
    }
    let errors = dir.join("qemu.log");
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(File::create(&errors)?);
    die_with_parent(&mut command);
    debug!(?command, "Starting the VM that reorganizes the image");
    let mut child = command.spawn().context("failed to start QEMU")?;

    let deadline = Instant::now() + TIMEOUT;
    let stopped = loop {
        if let Some(status) = child.try_wait()? {
            break match status.success() {
                true => Ok(()),
                false => Err(anyhow::anyhow!(
                    "QEMU exited with {status}: {}",
                    std::fs::read_to_string(&errors).unwrap_or_default().trim()
                )),
            };
        }
        let stop = session.check_aborted().and_then(|_| {
            if Instant::now() > deadline {
                bail!("the VM took over {} minutes", TIMEOUT.as_secs() / 60);
            }
            Ok(())
        });
        if stop.is_err() {
            let _ = child.kill();
            let _ = child.wait();
            break stop;
        }
        std::thread::sleep(Duration::from_millis(200));
    };

    let output = std::fs::read(&serial).unwrap_or_default();
    let mut log = LineLog::default();
    log.push(&output);
    log.flush();
    stopped?;
    if !succeeded(&output) {
        bail!("the VM failed; its output is in the build's log");
    }
    Ok(())
}

/// Whether the VM's init got to its end, by what it wrote to the console.
fn succeeded(output: &[u8]) -> bool {
    String::from_utf8_lossy(output)
        .lines()
        .any(|line| line.trim() == DONE)
}

#[cfg(test)]
mod tests {
    use super::*;
    use goldboot::gpt::write_gpt;
    use goldboot_image::test_support::build_synthetic_image;
    use std::io::{Cursor, Write};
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
        assert_eq!(common_partitions(&new, &old), [1]);
    }

    #[test]
    fn unchanged_blocks_are_counted_by_place_and_content() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let image = |name: &str, blocks: &[Vec<u8>]| -> Result<ImageHandle> {
            let path = dir.path().join(name);
            build_synthetic_image(&path, blocks, 4096, None, None)?;
            let mut image = ImageHandle::open(&path)?;
            image.load(None)?;
            Ok(image)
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

    #[test]
    fn initramfs_entries_are_aligned() {
        let mut initramfs = b"compressed".to_vec();
        append_to_initramfs(&mut initramfs, "init", b"#!/bin/sh");
        assert_eq!(&initramfs[..12], b"compressed\0\0");

        let entry = &initramfs[12..];
        assert_eq!(&entry[..6], b"070701");
        assert_eq!(&entry[14..22], b"000081ED", "a regular file with mode 755");
        assert_eq!(&entry[54..62], b"00000009", "size");
        assert_eq!(&entry[94..102], b"00000005", "size of the name");
        assert_eq!(&entry[110..115], b"init\0");
        assert_eq!(&entry[116..125], b"#!/bin/sh");
        assert_eq!(&entry[128..134], b"070701");
        assert!(entry[128..].windows(10).any(|w| w == b"TRAILER!!!"));
        assert_eq!(entry.len() % 4, 0);
    }

    #[test]
    fn init_is_valid_sh() -> Result<()> {
        let init = concat!(env!("CARGO_MANIFEST_DIR"), "/assets/reorganize/init");
        assert!(Command::new("sh").arg("-n").arg(init).status()?.success());
        Ok(())
    }

    #[test]
    fn success_is_a_line_of_its_own() {
        assert!(succeeded(
            b"\x1b[0mbooting\r\ngoldboot: exit 0\r\nreboot: Power down\r\n"
        ));
        assert!(!succeeded(b"goldboot: exit 1\r\n"));
        assert!(!succeeded(b""));
    }
}
