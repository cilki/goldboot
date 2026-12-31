use std::io::{Error, ErrorKind, Read, Result, Seek, SeekFrom};

/// The bits of L1 and L2 entries that hold an offset into the file. The COPIED
/// flag (bit 63) isn't one: it only says whether a snapshot shares what's
/// there, which doesn't change what it reads as.
const OFFSET_MASK: u64 = 0x00ff_ffff_ffff_fe00;

/// An entry in an L2 table: where the contents of an allocated guest cluster
/// are.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum L2Entry {
    /// Reads as zeros. A host cluster may be preallocated for it, but it holds
    /// stale data and isn't read.
    Zero,

    /// Stored in the host cluster at this offset
    Standard { offset: u64 },
}

impl L2Entry {
    /// Parse an entry, or return nothing for a cluster that isn't allocated,
    /// which reads as zeros (there is no backing file).
    fn parse(x: u64) -> Result<Option<Self>> {
        if x & (1 << 62) != 0 {
            // QEMU only writes these when it's asked to, which goldboot doesn't
            return Err(Error::new(
                ErrorKind::Unsupported,
                "compressed qcow clusters aren't supported",
            ));
        }
        Ok(match x & OFFSET_MASK {
            _ if x & 1 != 0 => Some(L2Entry::Zero),
            0 => None,
            offset => Some(L2Entry::Standard { offset }),
        })
    }

    /// Read the contents of the cluster from the qcow file.
    pub fn read_contents(
        &self,
        reader: &mut (impl Read + Seek),
        cluster_size: u64,
    ) -> Result<Vec<u8>> {
        let mut buf = Vec::with_capacity(cluster_size as usize);
        if let L2Entry::Standard { offset } = *self {
            reader.seek(SeekFrom::Start(offset))?;
            reader.take(cluster_size).read_to_end(&mut buf)?;
        }
        // Like QEMU, take what's past the end of the file for zeros
        buf.resize(cluster_size as usize, 0);
        Ok(buf)
    }
}

/// Find the allocated clusters that an L1 table maps, by their offset on the
/// virtual disk and in increasing order of it.
pub fn read_clusters(
    l1_table: &[u64],
    reader: &mut (impl Read + Seek),
    cluster_bits: u32,
) -> Result<Vec<(u64, L2Entry)>> {
    let cluster_size = 1u64 << cluster_bits;
    // An L2 table fills a cluster with 8-byte entries
    let mut l2_table = vec![0u8; cluster_size as usize];
    let l2_entries = cluster_size / 8;

    let mut clusters = Vec::new();
    for (l1_entry, first) in l1_table.iter().zip((0..).step_by(l2_entries as usize)) {
        let l2_offset = l1_entry & OFFSET_MASK;
        if l2_offset == 0 {
            continue;
        }
        reader.seek(SeekFrom::Start(l2_offset))?;
        reader.read_exact(&mut l2_table)?;
        for (l2_entry, index) in l2_table.chunks_exact(8).zip(first..) {
            let l2_entry = u64::from_be_bytes(l2_entry.try_into().unwrap());
            if let Some(entry) = L2Entry::parse(l2_entry)? {
                clusters.push((index * cluster_size, entry));
            }
        }
    }
    Ok(clusters)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    const CLUSTER_SIZE: u64 = 1 << 16;

    /// What an L2 entry reads as in a file whose second cluster holds nonzero
    /// data, if it's allocated.
    fn read(entry: u64) -> Result<Option<Vec<u8>>> {
        let mut file = vec![0u8; 2 * CLUSTER_SIZE as usize];
        file[CLUSTER_SIZE as usize..].fill(0xaa);
        L2Entry::parse(entry)?
            .map(|entry| entry.read_contents(&mut Cursor::new(file), CLUSTER_SIZE))
            .transpose()
    }

    #[test]
    fn entries_read_as_what_they_describe() -> Result<()> {
        let zeros = Some(vec![0u8; CLUSTER_SIZE as usize]);
        let data = Some(vec![0xaa; CLUSTER_SIZE as usize]);

        // With and without COPIED: the latter is how a cluster looks when a
        // snapshot shares it
        for copied in [0, 1 << 63] {
            assert_eq!(read(copied | CLUSTER_SIZE)?, data);
            // A zero cluster that's preallocated
            assert_eq!(read(copied | CLUSTER_SIZE | 1)?, zeros);
        }
        assert_eq!(read(1)?, zeros);
        assert_eq!(read(0)?, None);
        Ok(())
    }
}
