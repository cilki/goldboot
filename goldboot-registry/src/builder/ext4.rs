//! Edits an ext4 filesystem in a disk image until it holds the same files as
//! another one, changing as little of it as possible (like `rsync` would, but
//! without having to mount either).

use super::session::BuildSession;
use anyhow::{Context, Result, bail, ensure};
use fs_ext4::{
    Error, Filesystem,
    block_io::BlockDevice,
    features::{self, Incompat, RoCompat},
    inode::{Inode, InodeFlags, USER_MODIFIABLE_FLAGS},
    superblock::Superblock,
    xattr::{self, XattrEntry},
};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fs::File,
    ops::Range,
    os::unix::fs::FileExt,
    path::Path,
    sync::Arc,
};

const ROOT_INODE: u32 = 2;

/// How much of a file is compared at a time
const CHUNK: usize = 1 << 20;

/// What of a file is compared, and written if it differs
const BLOCK: usize = 4096;

/// Where an inode has its mode, owner, group and times
const METADATA: [Range<usize>; 5] = [0..4, 0x08..0x14, 0x18..0x1A, 0x78..0x7C, 0x84..0x98];

/// The flags that have to be the same for a file to be: those `chattr` sets,
/// and fs-verity's, which can't be set here
const COMPARED_FLAGS: u32 = USER_MODIFIABLE_FLAGS | InodeFlags::ENCRYPT.bits() | 0x0010_0000;

/// A filesystem's place in a disk image.
struct Volume {
    disk: File,
    range: Range<u64>,
    writable: bool,
}

impl Volume {
    fn position(&self, offset: u64, len: usize) -> fs_ext4::Result<u64> {
        match self.range.start.checked_add(offset) {
            Some(start) if start + len as u64 <= self.range.end => Ok(start),
            _ => Err(Error::OutOfBounds),
        }
    }
}

impl BlockDevice for Volume {
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> fs_ext4::Result<()> {
        let position = self.position(offset, buf.len())?;
        Ok(self.disk.read_exact_at(buf, position)?)
    }

    fn size_bytes(&self) -> u64 {
        self.range.end - self.range.start
    }

    fn write_at(&self, offset: u64, buf: &[u8]) -> fs_ext4::Result<()> {
        if !self.writable {
            return Err(Error::ReadOnly);
        }
        let position = self.position(offset, buf.len())?;
        Ok(self.disk.write_all_at(buf, position)?)
    }

    fn is_writable(&self) -> bool {
        self.writable
    }
}

/// Open the filesystem at `range` (in bytes) of a raw disk image.
pub fn open(disk: &Path, range: Range<u64>, writable: bool) -> Result<Filesystem> {
    let volume = Volume {
        disk: File::options().read(true).write(writable).open(disk)?,
        range,
        writable,
    };
    Filesystem::mount(Arc::new(volume))
        .with_context(|| format!("failed to open an ext4 filesystem of {}", disk.display()))
}

/// Whether two filesystems were made with the same options, so one can take
/// the place of the other. A bootloader may not support every feature.
pub fn same_options(a: &Filesystem, b: &Filesystem) -> bool {
    let options = |sb: &Superblock| {
        (
            [sb.feature_compat, sb.feature_incompat, sb.feature_ro_compat],
            [sb.blocks_count, sb.r_blocks_count],
            [sb.log_block_size, sb.blocks_per_group, sb.inodes_per_group],
            sb.inode_size,
            // s_default_mount_opts
            sb.raw[0x100..0x104].to_vec(),
        )
    };
    options(&a.sb) == options(&b.sb)
}

/// The features of a filesystem that keep it from being edited, by the names
/// mke2fs has for them (e.g. `casefold`). One with any of them can only be
/// opened to be read.
pub fn uneditable_features(fs: &Filesystem) -> Option<String> {
    let incompat = features::write_breaking_incompat(fs.sb.feature_incompat);
    let ro_compat = features::unmaintained_ro_compat(fs.sb.feature_ro_compat);
    if incompat == 0 && ro_compat == 0 {
        return None;
    }
    let (incompat_names, ro_compat_names) = (
        Incompat::from_bits_retain(incompat).iter_names(),
        RoCompat::from_bits_retain(ro_compat).iter_names(),
    );
    let names: Vec<String> = incompat_names
        .map(|(name, _)| name)
        .chain(ro_compat_names.map(|(name, _)| name))
        .map(str::to_lowercase)
        .collect();
    Some(if names.is_empty() {
        format!("incompat {incompat:#x}, ro_compat {ro_compat:#x}")
    } else {
        names.join(", ")
    })
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Kind {
    Directory,
    File,
    Symlink,
    /// A device node, FIFO or socket
    Special,
}

impl Kind {
    fn of(inode: &Inode) -> Self {
        match inode.mode & 0xF000 {
            0x4000 => Self::Directory,
            0x8000 => Self::File,
            0xA000 => Self::Symlink,
            _ => Self::Special,
        }
    }
}

/// The inodes in a directory by name.
fn list(fs: &Filesystem, dir: u32) -> Result<BTreeMap<Vec<u8>, u32>> {
    Ok(fs
        .read_dir_ino(dir)?
        .into_iter()
        .filter(|entry| entry.inode != 0 && entry.name != b"." && entry.name != b"..")
        .map(|entry| (entry.name, entry.inode))
        .collect())
}

/// Whether two files are of the same type and, unless that's a regular file or
/// a directory, are the same but for their metadata.
fn same_type(a: (&Filesystem, u32), b: (&Filesystem, u32)) -> Result<bool> {
    let (a_inode, b_inode) = (a.0.stat_ino(a.1)?, b.0.stat_ino(b.1)?);
    if a_inode.mode & 0xF000 != b_inode.mode & 0xF000 {
        return Ok(false);
    }
    Ok(match Kind::of(&a_inode) {
        Kind::Directory | Kind::File => true,
        Kind::Symlink => a.0.read_link_ino(a.1)? == b.0.read_link_ino(b.1)?,
        // The device's numbers, in either of two formats
        Kind::Special => a_inode.block[..8] == b_inode.block[..8],
    })
}

/// Call `changed` with the offset and the new content of each part of a file
/// that differs from another one, which is taken to go on with zeros.
fn differences(
    new: (&Filesystem, u32),
    old: (&Filesystem, u32),
    mut changed: impl FnMut(u64, &[u8]) -> Result<()>,
) -> Result<()> {
    let size = new.0.stat_ino(new.1)?.size;
    let old_size = old.0.stat_ino(old.1)?.size;
    let (mut new_chunk, mut old_chunk) = (vec![0; CHUNK], vec![0; CHUNK]);
    for offset in (0..size).step_by(CHUNK) {
        let len = CHUNK.min((size - offset) as usize);
        let (new_chunk, old_chunk) = (&mut new_chunk[..len], &mut old_chunk[..len]);
        ensure!(
            new.0.read_ino(new.1, offset, new_chunk)? == len,
            "short read"
        );
        old_chunk.fill(0);
        if offset < old_size {
            old.0.read_ino(old.1, offset, old_chunk)?;
        }

        // Write neighboring blocks at once, so they're allocated together
        let mut run = 0..0;
        for (new, old) in new_chunk.chunks(BLOCK).zip(old_chunk.chunks(BLOCK)) {
            if new != old {
                run.end += new.len();
                continue;
            }
            if !run.is_empty() {
                changed(offset + run.start as u64, &new_chunk[run.clone()])?;
            }
            run = run.end + new.len()..run.end + new.len();
        }
        if !run.is_empty() {
            changed(offset + run.start as u64, &new_chunk[run])?;
        }
    }
    Ok(())
}

fn xattrs(fs: &Filesystem, ino: u32) -> Result<Vec<XattrEntry>> {
    let (inode, raw) = fs.read_inode_verified(ino)?;
    Ok(xattr::read_all_resolved(fs, &inode, &raw)?)
}

/// Whether a list has an extended attribute with the same value.
fn has_xattr(xattrs: &[XattrEntry], wanted: &XattrEntry) -> bool {
    xattrs
        .iter()
        .any(|x| x.raw_name == wanted.raw_name && x.value == wanted.value)
}

/// Make the filesystem `old` hold the files of `new`. What's the same in both
/// stays where it is.
pub fn sync(new: &Filesystem, old: &Filesystem, session: &BuildSession) -> Result<()> {
    let mut sync = Sync {
        new,
        old,
        session,
        synced: HashMap::new(),
        taken: HashSet::new(),
    };
    sync.directory(ROOT_INODE, ROOT_INODE, &mut Vec::new())
}

struct Sync<'a> {
    new: &'a Filesystem,
    old: &'a Filesystem,
    session: &'a BuildSession,

    /// The inode in `old` of each file in `new` that has one, by its inode
    /// there. A file with several links is found here from the second on.
    synced: HashMap<u32, u32>,

    /// The inodes in `synced` that are from `old`
    taken: HashSet<u32>,
}

impl Sync<'_> {
    /// Sync a directory and everything in it. `path` is its path, without a
    /// slash at the end.
    fn directory(&mut self, new_dir: u32, old_dir: u32, path: &mut Vec<u8>) -> Result<()> {
        self.session.check_aborted()?;
        let files = list(self.new, new_dir)?;

        // Remove first, for the space
        for (name, old) in list(self.old, old_dir)? {
            let keep = match files.get(&name) {
                Some(new) => self.fits(*new, old)?,
                None => false,
            };
            if keep {
                self.assign(files[&name], old);
            } else {
                self.remove(old_dir, &name, old)?;
            }
        }

        let existing = list(self.old, old_dir)?;
        for (name, new) in files {
            let parent_len = path.len();
            path.push(b'/');
            path.extend(&name);

            let old = match existing.get(&name) {
                Some(old) => *old,
                None => self.create(new, old_dir, &name)?,
            };
            self.assign(new, old);
            match Kind::of(&self.new.stat_ino(new)?) {
                Kind::Directory => self.directory(new, old, path)?,
                Kind::File => {
                    self.contents(new, old)?;
                    self.metadata(new, old, path)?;
                }
                _ => self.metadata(new, old, path)?,
            }
            path.truncate(parent_len);
        }
        // Last, because the changes above set its times
        self.metadata(new_dir, old_dir, if path.is_empty() { b"/" } else { path })
    }

    fn assign(&mut self, new: u32, old: u32) {
        self.synced.insert(new, old);
        self.taken.insert(old);
    }

    /// Whether a file can become one of `new` by changing its contents and
    /// metadata. If either has other links, they have to be links of the same
    /// file in both.
    fn fits(&self, new: u32, old: u32) -> Result<bool> {
        match self.synced.get(&new) {
            Some(synced) => Ok(*synced == old),
            None => Ok(!self.taken.contains(&old) && same_type((self.new, new), (self.old, old))?),
        }
    }

    fn remove(&self, dir: u32, name: &[u8], ino: u32) -> Result<()> {
        if Kind::of(&self.old.stat_ino(ino)?) == Kind::Directory {
            for (name, child) in list(self.old, ino)? {
                self.remove(ino, &name, child)?;
            }
            self.old.apply_rmdir_at(dir, name)?;
        } else {
            self.old.apply_unlink_at(dir, name)?;
        }
        Ok(())
    }

    /// Create a file without its contents and metadata, or link it if it's
    /// there under another name. Returns its inode.
    fn create(&self, new: u32, dir: u32, name: &[u8]) -> Result<u32> {
        if let Some(old) = self.synced.get(&new) {
            self.old.apply_link_at(*old, dir, name)?;
            return Ok(*old);
        }
        let inode = self.new.stat_ino(new)?;
        let permissions = inode.mode & 0xFFF;
        Ok(match Kind::of(&inode) {
            Kind::Directory => self.old.apply_mkdir_at(dir, name, permissions)?,
            Kind::File => self.old.apply_create_at(dir, name, permissions)?,
            Kind::Symlink => {
                let target = self.new.read_link_ino(new)?;
                self.old.apply_symlink_at(dir, name, &target)?
            }
            Kind::Special => {
                let (major, minor) = device_number(&inode);
                self.old
                    .apply_mknod_at(dir, name, inode.mode, major, minor)?
            }
        })
    }

    fn contents(&self, new: u32, old: u32) -> Result<()> {
        let size = self.new.stat_ino(new)?.size;
        // Before writing, so what's cut off doesn't show up again
        if self.old.stat_ino(old)?.size > size {
            self.old.apply_truncate_ino(old, size)?;
        }
        differences((self.new, new), (self.old, old), |offset, content| {
            self.old.apply_pwrite_ino(old, offset, content)?;
            Ok(())
        })?;
        // A file that ends in zeros
        if self.old.stat_ino(old)?.size != size {
            self.old.apply_truncate_ino(old, size)?;
        }
        Ok(())
    }

    fn metadata(&self, new: u32, old: u32, path: &[u8]) -> Result<()> {
        let (wanted, existing) = (xattrs(self.new, new)?, xattrs(self.old, old)?);
        for x in &existing {
            if !wanted.iter().any(|w| w.raw_name == x.raw_name) {
                let path = str::from_utf8(path).context("the path isn't UTF-8")?;
                self.old.apply_removexattr(path, &x.name)?;
            }
        }
        for x in wanted.iter().filter(|x| !has_xattr(&existing, x)) {
            self.old.apply_setxattr_bytes(path, &x.raw_name, &x.value)?;
        }

        // The rest in one write
        let (new_inode, new_raw) = self.new.read_inode_verified(new)?;
        let (old_inode, old_raw) = self.old.read_inode_verified(old)?;
        let mut raw = old_raw.clone();
        for range in METADATA {
            // Inodes of 128 bytes lack the last one
            if range.end <= raw.len() {
                raw[range.clone()].copy_from_slice(&new_raw[range]);
            }
        }
        let flags =
            (old_inode.flags & !USER_MODIFIABLE_FLAGS) | (new_inode.flags & USER_MODIFIABLE_FLAGS);
        raw[0x20..0x24].copy_from_slice(&flags.to_le_bytes());
        if raw != old_raw {
            let checksum = self
                .old
                .csum
                .compute_inode_checksum(old, old_inode.generation, &raw);
            if let Some((low, high)) = checksum {
                raw[0x7C..0x7E].copy_from_slice(&low.to_le_bytes());
                if raw.len() > 128 {
                    raw[0x82..0x84].copy_from_slice(&high.to_le_bytes());
                }
            }
            self.old.write_inode_raw(old, &raw)?;
        }
        Ok(())
    }
}

/// The major and minor number of a device node, which are zero for others.
fn device_number(inode: &Inode) -> (u32, u32) {
    let field = |at: usize| u32::from_le_bytes(inode.block[at..at + 4].try_into().unwrap());
    match (field(0), field(4)) {
        (0, new) => ((new >> 8) & 0xFFF, (new & 0xFF) | ((new >> 12) & 0xFFF00)),
        (old, _) => ((old >> 8) & 0xFF, old & 0xFF),
    }
}

/// Fail unless two filesystems have the same identity and hold the same files.
pub fn compare(a: &Filesystem, b: &Filesystem, session: &BuildSession) -> Result<()> {
    ensure!(
        (a.sb.uuid, &a.sb.volume_name) == (b.sb.uuid, &b.sb.volume_name),
        "the filesystems have different UUIDs or labels"
    );
    let (mut a_to_b, mut b_to_a) = (HashMap::new(), HashMap::new());
    let mut pending = vec![(ROOT_INODE, ROOT_INODE, Vec::new())];
    while let Some((a_ino, b_ino, path)) = pending.pop() {
        session.check_aborted()?;
        // Links of one file have to be links of one file in the other too
        let known = (a_to_b.insert(a_ino, b_ino), b_to_a.insert(b_ino, a_ino));
        let same = match known {
            (None, None) => same_file((a, a_ino), (b, b_ino)),
            known => Ok(known == (Some(b_ino), Some(a_ino))),
        };
        let name = || String::from_utf8_lossy(&path).into_owned();
        if !same.with_context(|| format!("failed to compare '{}'", name()))? {
            bail!("'{}' differs", name());
        }
        if known == (None, None) && Kind::of(&a.stat_ino(a_ino)?) == Kind::Directory {
            let (a_files, b_files) = (list(a, a_ino)?, list(b, b_ino)?);
            ensure!(
                a_files.keys().eq(b_files.keys()),
                "'{}' has other files",
                name()
            );
            for ((file, a_ino), b_ino) in a_files.into_iter().zip(b_files.into_values()) {
                pending.push((a_ino, b_ino, [&path[..], b"/", &file].concat()));
            }
        }
    }
    Ok(())
}

/// Whether two files are the same, apart from what's in a directory. The time
/// an inode last changed isn't compared: removing another link sets it.
fn same_file(a: (&Filesystem, u32), b: (&Filesystem, u32)) -> Result<bool> {
    let metadata = |i: &Inode| {
        (
            (i.mode, i.uid, i.gid, i.flags & COMPARED_FLAGS),
            (i.atime, i.atime_nsec, i.mtime, i.mtime_nsec),
            (i.crtime, i.crtime_nsec),
        )
    };
    let (a_inode, b_inode) = (a.0.stat_ino(a.1)?, b.0.stat_ino(b.1)?);
    let (a_xattrs, b_xattrs) = (xattrs(a.0, a.1)?, xattrs(b.0, b.1)?);
    if metadata(&a_inode) != metadata(&b_inode)
        || a_xattrs.len() != b_xattrs.len()
        || !a_xattrs.iter().all(|x| has_xattr(&b_xattrs, x))
        || !same_type(a, b)?
    {
        return Ok(false);
    }
    if Kind::of(&a_inode) != Kind::File {
        return Ok(true);
    }
    let mut same = a_inode.size == b_inode.size;
    if same {
        differences(a, b, |_, _| {
            same = false;
            Ok(())
        })?;
    }
    Ok(same)
}
