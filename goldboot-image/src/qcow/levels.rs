use binrw::BinRead;
use std::io::*;

use crate::qcow::CompressionType;

/// An entry in an L1 table that can be used to lookup the location of an L2
/// table
#[derive(BinRead, Debug, Clone)]
pub struct L1Entry(pub u64);

impl L1Entry {
    pub fn l2_offset(&self) -> u64 {
        self.0 & 0x00ff_ffff_ffff_fe00
    }

    /// Reads the L2 table corresponding to this L1 entry from the given file
    pub fn read_l2(
        &self,
        reader: &mut (impl Read + Seek),
        cluster_bits: u32,
    ) -> Option<Vec<L2Entry>> {
        // An L1 entry has a valid L2 table if the offset field is non-zero
        if self.l2_offset() == 0 {
            return None;
        }
        reader.seek(SeekFrom::Start(self.l2_offset())).ok()?;
        let mut table = vec![0u8; 1 << cluster_bits];
        reader.read_exact(&mut table).ok()?;

        Some(
            table
                .chunks_exact(8)
                .map(|x| L2Entry::parse(u64::from_be_bytes(x.try_into().unwrap()), cluster_bits))
                .collect(),
        )
    }
}

/// An entry in an L2 table: where the contents of a guest cluster are.
///
/// The COPIED flag (bit 63) isn't kept: it only says whether a snapshot shares
/// the host cluster, which doesn't change what the cluster reads as.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum L2Entry {
    /// Not allocated, so it reads as zeros (there is no backing file)
    Unallocated,

    /// Reads as zeros. A host cluster may be preallocated for it, but it holds
    /// stale data and isn't read.
    Zero,

    /// Stored uncompressed in the host cluster at this offset
    Standard { offset: u64 },

    /// Compressed into `sectors` 512-byte sectors starting at `offset`, which is
    /// usually not aligned to a cluster or sector. Decompression stops when it
    /// has produced a cluster, so the last sector may hold the start of another
    /// compressed cluster.
    Compressed { offset: u64, sectors: u64 },
}

impl L2Entry {
    fn parse(x: u64, cluster_bits: u32) -> Self {
        if x & (1 << 62) != 0 {
            // The offset takes the low bits, the additional sector count the
            // rest up to bit 61
            let offset_bits = 62 - (cluster_bits - 8);
            L2Entry::Compressed {
                offset: x & ((1 << offset_bits) - 1),
                sectors: ((x & 0x3fff_ffff_ffff_ffff) >> offset_bits) + 1,
            }
        } else if x & 1 != 0 {
            L2Entry::Zero
        } else {
            match x & 0x00ff_ffff_ffff_fe00 {
                0 => L2Entry::Unallocated,
                offset => L2Entry::Standard { offset },
            }
        }
    }

    /// Whether this entry refers to an allocated cluster with data.
    pub fn is_allocated(&self) -> bool {
        *self != L2Entry::Unallocated
    }

    /// Read the contents of a given L2 Entry from `reader`.
    pub fn read_contents(
        &self,
        reader: &mut (impl Read + Seek),
        cluster_size: u64,
        comp_type: CompressionType,
    ) -> std::io::Result<Option<Vec<u8>>> {
        let mut buf = Vec::with_capacity(cluster_size as usize);
        match *self {
            L2Entry::Unallocated => return Ok(None),
            L2Entry::Zero => buf.resize(cluster_size as usize, 0),
            L2Entry::Standard { offset } => {
                reader.seek(SeekFrom::Start(offset))?;
                reader.take(cluster_size).read_to_end(&mut buf)?;
            }
            L2Entry::Compressed { offset, sectors } => {
                reader.seek(SeekFrom::Start(offset))?;
                let mut compressed = reader.take(sectors * 512);
                match comp_type {
                    CompressionType::Zlib => {
                        flate2::read::ZlibDecoder::new(&mut compressed)
                            .take(cluster_size)
                            .read_to_end(&mut buf)?;
                    }
                    CompressionType::Zstd => {
                        zstd::Decoder::new(&mut compressed)?
                            .take(cluster_size)
                            .read_to_end(&mut buf)?;
                    }
                }
            }
        }

        Ok(Some(buf))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CLUSTER_BITS: u32 = 16;
    const CLUSTER_SIZE: u64 = 1 << CLUSTER_BITS;

    /// A host file whose second cluster holds stale nonzero data.
    fn host_file() -> Cursor<Vec<u8>> {
        let mut file = vec![0u8; 2 * CLUSTER_SIZE as usize];
        file[CLUSTER_SIZE as usize..].fill(0xaa);
        Cursor::new(file)
    }

    #[test]
    fn zero_clusters_read_as_zeros() -> Result<()> {
        // Preallocated zero clusters, with and without COPIED: the latter is
        // how one looks when a snapshot shares it
        for copied in [0, 0x8000_0000_0000_0000] {
            let entry = L2Entry::parse(copied | CLUSTER_SIZE | 1, CLUSTER_BITS);
            assert!(entry.is_allocated());
            let contents =
                entry.read_contents(&mut host_file(), CLUSTER_SIZE, CompressionType::Zlib)?;
            assert_eq!(
                contents,
                Some(vec![0u8; CLUSTER_SIZE as usize]),
                "COPIED {copied:#x}"
            );
        }

        // Unpreallocated zero cluster without COPIED
        let entry = L2Entry::parse(1, CLUSTER_BITS);
        assert!(entry.is_allocated());
        let contents =
            entry.read_contents(&mut host_file(), CLUSTER_SIZE, CompressionType::Zlib)?;
        assert_eq!(contents, Some(vec![0u8; CLUSTER_SIZE as usize]));
        Ok(())
    }

    #[test]
    fn data_and_unallocated_clusters() -> Result<()> {
        let entry = L2Entry::parse(CLUSTER_SIZE, CLUSTER_BITS);
        let contents =
            entry.read_contents(&mut host_file(), CLUSTER_SIZE, CompressionType::Zlib)?;
        assert_eq!(contents, Some(vec![0xaa; CLUSTER_SIZE as usize]));

        let entry = L2Entry::parse(0, CLUSTER_BITS);
        assert!(!entry.is_allocated());
        assert_eq!(
            entry.read_contents(&mut host_file(), CLUSTER_SIZE, CompressionType::Zlib)?,
            None
        );
        Ok(())
    }
}
