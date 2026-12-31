use anyhow::{Context, Result, bail};
use binrw::{BinRead, BinReaderExt, io::SeekFrom};
use std::{ffi::OsStr, fs::File, io::BufReader, path::Path, process::Command};
use tracing::debug;

mod header;
pub use header::*;

pub mod levels;
use levels::{L2Entry, read_clusters};

pub mod snapshot;
use snapshot::Snapshot;

pub mod reader;
pub use reader::Qcow3Reader;

/// Run qemu-img, failing with what it said if it fails.
pub fn qemu_img(args: &[&dyn AsRef<OsStr>]) -> Result<()> {
    let output = Command::new("qemu-img")
        .args(args)
        .output()
        .context("failed to run qemu-img")?;
    if !output.status.success() {
        bail!(
            "qemu-img failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(())
}

/// Represents a (stripped down) qcow3 file on disk.
#[derive(BinRead, Debug)]
#[brw(big)]
pub struct Qcow3 {
    /// The image header
    pub header: QcowHeader,

    /// List of snapshots present within this qcow
    #[br(seek_before = SeekFrom::Start(header.snapshots_offset), count = header.nb_snapshots)]
    pub snapshots: Vec<Snapshot>,

    /// The part of the "active" L1 table that maps the disk. QEMU maps the VM
    /// state of snapshots with entries that follow it.
    #[br(seek_before = SeekFrom::Start(header.l1_table_offset), count = header.disk_l1_size())]
    pub l1_table: Vec<u64>,

    /// The file path
    #[br(ignore)]
    pub path: String,
}

impl Qcow3 {
    /// Open a qcow3 file from the given path.
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let mut file = BufReader::new(File::open(&path)?);
        let mut qcow: Qcow3 = file.read_be()?;
        qcow.path = path.as_ref().to_string_lossy().to_string();

        debug!(qcow = ?qcow, "Opened qcow image");
        Ok(qcow)
    }

    /// Allocate a new qcow3 file.
    pub fn create(path: impl AsRef<Path>, size: u64) -> Result<Self> {
        let path = path.as_ref();

        // qemu-img rounds the virtual size up to the next 512-byte sector, so an
        // unaligned request silently yields a larger disk than we asked for.
        // Require a sector-aligned size so the created image is exactly `size`.
        assert!(
            size % 512 == 0,
            "The image size must be a multiple of 512 bytes"
        );

        debug!(path = ?path, "Creating qcow storage");
        qemu_img(&[
            &"create",
            &"-f",
            &"qcow2",
            &"-o",
            &"cluster_size=65536",
            &path,
            &size.to_string(),
        ])
        .with_context(|| format!("failed to create {}", path.display()))?;

        Qcow3::open(path)
    }

    /// Find the clusters of the disk that are allocated, by their offset on it
    /// and in increasing order of it.
    pub fn clusters(&self) -> Result<Vec<(u64, L2Entry)>> {
        let mut file = File::open(&self.path)?;
        read_clusters(&self.l1_table, &mut file, self.header.cluster_bits)
            .with_context(|| format!("failed to read the cluster tables of {}", self.path))
    }

    /// Open a streaming reader over the virtual disk contents.
    pub fn reader(&self) -> Result<Qcow3Reader<'_>> {
        Ok(Qcow3Reader {
            qcow: self,
            file: File::open(&self.path)?,
            clusters: self.clusters()?,
            pos: 0,
        })
    }

    /// Find a snapshot by its unique ID string (e.g. "1").
    pub fn snapshot_by_id(&self, id: &str) -> Option<&Snapshot> {
        self.snapshots.iter().find(|s| s.unique_id == id)
    }

    /// Find a snapshot by its human-readable name.
    pub fn snapshot_by_name(&self, name: &str) -> Option<&Snapshot> {
        self.snapshots.iter().find(|s| s.name == name)
    }

    /// Revert the image to the snapshot with the given name.
    ///
    /// This goes through `qemu-img snapshot -a`, which copies the snapshot's
    /// L1 table into the active one and adjusts refcounts. Pointing the
    /// header at the snapshot's own L1 table instead would make the active
    /// image and the snapshot share metadata that QEMU then corrupts on the
    /// next write.
    pub fn revert(&self, name: &str) -> Result<()> {
        if self.snapshot_by_name(name).is_none() {
            bail!("Snapshot '{name}' not found");
        }

        debug!(path = %self.path, name, "Reverting to snapshot");
        qemu_img(&[&"snapshot", &"-a", &name, &self.path])
            .with_context(|| format!("failed to revert to snapshot '{name}'"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    #[test]
    fn test_open() -> Result<()> {
        let qcow = Qcow3::open("test/empty.qcow2")?;
        assert_eq!(qcow.header.cluster_bits, 16);
        assert_eq!(qcow.header.size, 1048576); // 1 MiB virtual disk
        assert_eq!(qcow.header.nb_snapshots, 0);
        Ok(())
    }

    /// The disks of all kinds of qcows have the clusters they should, and read
    /// the same as what QEMU makes of them.
    #[test]
    fn disks_match_qemu_img() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let raw = dir.path().join("disk.raw");
        for (name, clusters) in [
            ("empty", 0),
            ("small", 2),
            // Cluster 1 is unallocated, between two that aren't
            ("sparse", 2),
            // 2 GiB with one cluster at 1 GiB, so the first L1 entries are empty
            ("l1_refcount", 1),
            ("snapshot", 1),
        ] {
            let qcow = Qcow3::open(format!("test/{name}.qcow2"))?;
            assert_eq!(qcow.clusters()?.len(), clusters, "{name}");

            qemu_img(&[&"convert", &"-O", &"raw", &qcow.path, &raw])?;
            let (mut ours, mut theirs) = (qcow.reader()?, File::open(&raw)?);
            assert_eq!(theirs.metadata()?.len(), qcow.header.size, "{name}");
            let (mut a, mut b) = (vec![0; 1 << 16], vec![0; 1 << 16]);
            for offset in (0..qcow.header.size).step_by(1 << 16) {
                ours.read_exact(&mut a)?;
                theirs.read_exact(&mut b)?;
                assert!(a == b, "{name} at {offset}");
            }
            assert_eq!(ours.read(&mut a)?, 0, "{name}");
        }
        Ok(())
    }

    #[test]
    fn snapshot_clusters_are_found() -> Result<()> {
        let qcow = Qcow3::open("test/snapshot.qcow2")?;
        let mut file = File::open(&qcow.path)?;
        let [snapshot] = &qcow.snapshots[..] else {
            panic!("{:?}", qcow.snapshots);
        };
        let clusters = snapshot.read_clusters(&mut file, qcow.header.cluster_bits)?;
        assert_eq!(clusters, qcow.clusters()?);
        Ok(())
    }

    /// Clusters that can't be read must not pass for zeros.
    #[test]
    fn unreadable_clusters_are_errors() -> Result<()> {
        let error = Qcow3::open("test/compressed_zstd.qcow2")?
            .clusters()
            .unwrap_err();
        assert!(format!("{error:#}").contains("compressed"), "{error:#}");

        // A file that ends within the L2 table
        let qcow = Qcow3::open("test/sparse.qcow2")?;
        let l2_offset = qcow.l1_table[0] & 0x00ff_ffff_ffff_fe00;
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("cut.qcow2");
        std::fs::copy(&qcow.path, &path)?;
        File::options()
            .write(true)
            .open(&path)?
            .set_len(l2_offset + 100)?;
        assert!(Qcow3::open(&path)?.reader().is_err());
        Ok(())
    }

    /// The VM state of a snapshot stays mapped after the snapshot is loaded,
    /// and as zeros after it's made. Neither is a part of the disk.
    #[test]
    fn vm_state_is_not_on_the_disk() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("disk.qcow2");
        Qcow3::create(&path, 10 * 65536)?;
        let status = Command::new("qemu-io")
            .args(["-c", "write 0 64k", "-c", "write -b 0 256k"])
            .arg(&path)
            .status()?;
        assert!(status.success(), "qemu-io failed");

        let qcow = Qcow3::open(&path)?;
        assert!(u64::from(qcow.header.l1_size) > qcow.header.disk_l1_size());
        assert_eq!(qcow.clusters()?.len(), 1);
        Ok(())
    }
}
