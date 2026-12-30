use crate::{mac::MacPattern, qcow::Qcow3};
use aes_gcm::{Aes256Gcm, Key, KeyInit, Nonce, aead::Aead};
use anyhow::{Context, Result, bail};
use binrw::{BinRead, BinReaderExt, BinWrite, binrw};
use rand::RngExt;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    fs::File,
    io::{BufReader, Cursor, Read, Seek, SeekFrom, Take, Write},
    ops::Range,
    os::unix::fs::FileExt,
    path::Path,
    time::{SystemTime, UNIX_EPOCH},
};
use strum::{Display, EnumIter};
use tracing::{debug, info, trace, warn};

pub mod mac;
pub mod qcow;

/// Supported system architectures for goldboot images.
#[derive(
    BinRead, BinWrite, Clone, Copy, Serialize, Deserialize, Debug, PartialEq, Eq, Hash, EnumIter,
    Display,
)]
#[brw(repr(u8))]
pub enum ImageArch {
    Amd64,
    Arm64,
    I386,
    Mips,
    Mips64,
    S390x,
}

impl ImageArch {
    pub fn as_github_string(&self) -> String {
        match self {
            ImageArch::Amd64 => "x86_64",
            ImageArch::Arm64 => todo!(),
            ImageArch::I386 => todo!(),
            ImageArch::Mips => todo!(),
            ImageArch::Mips64 => todo!(),
            ImageArch::S390x => todo!(),
        }
        .to_string()
    }

    /// The architecture's name in GNU triplets, which QEMU, Linux and most
    /// distributions use too.
    pub fn gnu_name(self) -> &'static str {
        match self {
            ImageArch::Amd64 => "x86_64",
            ImageArch::Arm64 => "aarch64",
            ImageArch::I386 => "i386",
            ImageArch::Mips => "mips",
            ImageArch::Mips64 => "mips64",
            ImageArch::S390x => "s390x",
        }
    }

    /// The architecture's name in Debian and the distributions made from it.
    pub fn debian_name(self) -> String {
        self.to_string().to_lowercase()
    }
}

impl Default for ImageArch {
    fn default() -> Self {
        match std::env::consts::ARCH {
            "x86" => ImageArch::I386,
            "x86_64" => ImageArch::Amd64,
            "aarch64" => ImageArch::Arm64,
            "mips" => ImageArch::Mips,
            "mips64" => ImageArch::Mips64,
            "s390x" => ImageArch::S390x,
            _ => panic!("Unknown CPU architecture: {}", std::env::consts::ARCH),
        }
    }
}

/// Maximum length of a name or tag (in bytes). Matches the registry's
/// on-disk component limit so the wire / file / header agree.
pub const MAX_REF_SEGMENT_LEN: usize = 64;

/// Validate a `<name>` or `<tag>` segment of an image reference.
/// Allowed: ASCII letters, digits, `.`, `-`, `_`. Rejects empty, `.`, `..`,
/// and anything containing path separators or NULs. 1–64 bytes.
pub fn validate_ref_segment(s: &str) -> Result<()> {
    if s.is_empty() {
        bail!("empty reference segment");
    }
    if s.len() > MAX_REF_SEGMENT_LEN {
        bail!("segment '{}' exceeds {} bytes", s, MAX_REF_SEGMENT_LEN);
    }
    if s == "." || s == ".." {
        bail!("reserved segment: '{}'", s);
    }
    for (i, b) in s.bytes().enumerate() {
        let ok = b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_');
        if !ok {
            bail!("invalid byte 0x{:02x} at position {} in '{}'", b, i, s);
        }
    }
    Ok(())
}

/// Strip any `http://` or `https://` prefix from a host string.
pub fn host_without_scheme(host: &str) -> &str {
    host.strip_prefix("https://")
        .or_else(|| host.strip_prefix("http://"))
        .unwrap_or(host)
}

/// A parsed image reference: `[scheme://][<host>/]<name>[:<tag>]`.
///
/// `name` is required; `host` and `tag` are both optional. The struct is
/// shape-only — it does not enforce a host for any particular operation.
/// Callers that *require* a host (push, pull) check `host.is_none()`
/// themselves and produce an appropriate error.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImageRef {
    /// Host, including any `http://` / `https://` scheme prefix if the
    /// user typed one. [`host_without_scheme`] removes it.
    pub host: Option<String>,
    pub name: String,
    pub tag: Option<String>,
}

impl ImageRef {
    /// Build a bare-name reference (no host, no tag).
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            host: None,
            name: name.into(),
            tag: None,
        }
    }

    /// Builder: attach a host.
    pub fn with_host(mut self, host: impl Into<String>) -> Self {
        self.host = Some(host.into());
        self
    }

    /// Builder: attach a tag.
    pub fn with_tag(mut self, tag: impl Into<String>) -> Self {
        self.tag = Some(tag.into());
        self
    }

    /// Parse a reference of the form `[scheme://][<host>/]<name>[:<tag>]`.
    ///
    /// Disambiguation rules:
    /// - The last `:` introduces a tag, **unless** what follows contains
    ///   `/` (in which case the `:` is part of a `host:port` and there's
    ///   no tag).
    /// - If a `/` remains after stripping the tag, everything before the
    ///   first `/` is the host.
    pub fn parse(reference: &str) -> Result<Self> {
        let (scheme_prefix, rest) = if let Some(rest) = reference.strip_prefix("http://") {
            ("http://", rest)
        } else if let Some(rest) = reference.strip_prefix("https://") {
            ("https://", rest)
        } else {
            ("", reference)
        };

        // Split off the tag (if any).
        let (ref_no_tag, tag): (&str, Option<String>) = if let Some(pos) = rest.rfind(':') {
            let after_colon = &rest[pos + 1..];
            if after_colon.contains('/') {
                (rest, None)
            } else {
                (&rest[..pos], Some(after_colon.to_string()))
            }
        } else {
            (rest, None)
        };

        // Split off the host (if any).
        let (host, name) = if let Some(slash) = ref_no_tag.find('/') {
            let host_part = &ref_no_tag[..slash];
            let name_part = &ref_no_tag[slash + 1..];
            (Some(format!("{scheme_prefix}{host_part}")), name_part)
        } else {
            if !scheme_prefix.is_empty() {
                bail!(
                    "reference '{}' has a scheme but no host before the name",
                    reference
                );
            }
            (None, ref_no_tag)
        };

        if name.is_empty() {
            bail!("reference '{}' is missing the image name", reference);
        }

        Ok(Self {
            host,
            name: name.to_string(),
            tag,
        })
    }
}

impl std::fmt::Display for ImageRef {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match (&self.host, &self.tag) {
            (Some(h), Some(t)) => write!(f, "{h}/{}:{t}", self.name),
            (Some(h), None) => write!(f, "{h}/{}", self.name),
            (None, Some(t)) => write!(f, "{}:{t}", self.name),
            (None, None) => f.write_str(&self.name),
        }
    }
}

impl TryFrom<String> for ImageArch {
    type Error = anyhow::Error;
    fn try_from(s: String) -> Result<Self> {
        match s.to_lowercase().as_str() {
            "amd64" => Ok(ImageArch::Amd64),
            "x86_64" => Ok(ImageArch::Amd64),
            "arm64" => Ok(ImageArch::Arm64),
            "aarch64" => Ok(ImageArch::Arm64),
            "i386" => Ok(ImageArch::I386),
            _ => bail!("Unknown architecture: {s}"),
        }
    }
}

/// Represents a goldboot image on disk.
///
/// # Binary format
///
/// | Section             | Encryption Key    |
/// |---------------------|-------------------|
/// | Primary Header      | None              |
/// | Protected Header    | Password + SHA256 |
/// | Cluster Table       | Cluster Key       |
/// | Digest Table        | Password + SHA256 |
/// | Directory           | Password + SHA256 |
///
/// The target data is divided into equal size sections called "blocks". Blocks
/// that are nonzero will have an associated "cluster" allocated in the image
/// file. Clusters are variable in size and ideally smaller than their
/// associated blocks (due to compression). If a block does not have an
/// associated cluster, that block is zero.
pub struct ImageHandle {
    /// The primary file header
    pub primary_header: PrimaryHeader,

    /// The section directory, unless it's encrypted
    directory: Option<Directory>,

    /// The filesystem path to the image file
    pub path: std::path::PathBuf,

    /// The size in bytes of the image file on disk
    pub file_size: u64,

    /// The image's ID (SHA256 hash)
    pub id: String,
}

impl std::fmt::Debug for ImageHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ImageHandle")
            .field("primary_header", &self.primary_header)
            .field("path", &self.path)
            .field("file_size", &self.file_size)
            .field("id", &self.id)
            .finish_non_exhaustive()
    }
}

/// The cluster compression algorithm.
#[derive(BinRead, BinWrite, Debug, Eq, PartialEq, Clone, Copy)]
#[brw(repr(u8))]
pub enum ClusterCompressionType {
    /// Clusters will not be compressed
    None = 0,

    /// Clusters will be compressed with Z standard
    Zstd = 1,
}

/// The cluster encryption algorithm.
#[derive(BinRead, BinWrite, Debug, Eq, PartialEq, Clone, Copy)]
#[brw(repr(u8))]
pub enum ClusterEncryptionType {
    /// Clusters are not encrypted
    None = 0,

    /// Clusters are encrypted with AES256 GCM after compression
    Aes256 = 1,
}

/// Algorithm used to encrypt the header.
#[derive(BinRead, BinWrite, Debug, Eq, PartialEq, Clone)]
#[brw(repr(u8))]
pub enum HeaderEncryptionType {
    /// Header is not encrypted
    None = 0,

    /// Header is encrypted with AES256 GCM
    Aes256 = 1,
}

/// Metadata about an element within this image.
#[binrw]
#[derive(Debug, Eq, PartialEq)]
#[brw(big)]
pub struct ElementHeader {
    #[br(temp)]
    #[bw(try_calc = u8::try_from(os.len()))]
    os_length: u8,

    /// Element OS type
    #[br(count = os_length)]
    pub os: Vec<u8>,

    #[br(temp)]
    #[bw(try_calc = u8::try_from(name.len()))]
    name_length: u8,

    /// Element name
    #[br(count = name_length)]
    pub name: Vec<u8>,
}

impl ElementHeader {
    pub fn name(&self) -> String {
        String::from_utf8_lossy(&self.name).into_owned()
    }

    pub fn os(&self) -> String {
        String::from_utf8_lossy(&self.os).into_owned()
    }

    pub fn new(os: &str, name: &str) -> ElementHeader {
        ElementHeader {
            os: os.as_bytes().to_vec(),
            name: name.as_bytes().to_vec(),
        }
    }
}

/// Contains metadata which is always plaintext. Anything potentially useful to
/// an attacker should instead reside in the protected header unless the user
/// may want to read it without decrypting the image first.
#[binrw]
#[derive(Debug, Eq, PartialEq)]
#[brw(magic = b"\xc0\x1d\xb0\x01", big)]
pub struct PrimaryHeader {
    /// Format version
    #[br(assert((2..=5).contains(&version)))]
    pub version: u8,

    /// Total size of all blocks combined in bytes
    pub size: u64,

    /// Image creation time
    pub timestamp: u64,

    /// The encryption type for metadata
    pub encryption_type: HeaderEncryptionType,

    #[br(temp)]
    #[bw(try_calc = u8::try_from(elements.len()))]
    element_count: u8,

    #[br(count = element_count)]
    pub elements: Vec<ElementHeader>,

    /// System architecture
    pub arch: ImageArch,

    #[br(temp)]
    #[bw(try_calc = u8::try_from(name.len()))]
    name_length: u8,

    /// Image name. Part of the `<host>/<name>:<tag>` reference; intrinsic
    /// to the image's identity.
    #[br(count = name_length)]
    pub name: Vec<u8>,

    #[br(temp)]
    #[bw(try_calc = u8::try_from(tag.len()))]
    tag_length: u8,

    /// Image tag. Part of the `<host>/<name>:<tag>` reference; intrinsic
    /// to the image's identity.
    #[br(count = tag_length)]
    pub tag: Vec<u8>,

    /// SHA256 over the cluster region only (the image's data blocks).
    /// Two images with identical payload share this value, even if their
    /// name/tag/timestamp differ. Informational — never used as a key.
    pub content_id: [u8; 32],

    /// Directory nonce
    pub directory_nonce: [u8; 12],

    /// The byte offset of the directory
    pub directory_offset: u64,

    /// The size of the directory in bytes
    pub directory_size: u32,

    /// Byte offset of the optional netboot section (format v3+; 0 = absent).
    /// `Option` so v2 headers round-trip byte-identically: binrw skips the
    /// field on read for v2 and writes nothing for `None`.
    #[br(if(version >= 3))]
    pub netboot_offset: Option<u64>,

    /// Size in bytes of the optional netboot section (format v3+; 0 = absent).
    #[br(if(version >= 3))]
    pub netboot_size: Option<u64>,

    /// Byte offset of the optional screenshot section (format v4+; 0 =
    /// absent).
    #[br(if(version >= 4))]
    pub screenshot_offset: Option<u64>,

    /// Size in bytes of the optional screenshot section (format v4+; 0 =
    /// absent).
    #[br(if(version >= 4))]
    pub screenshot_size: Option<u64>,

    /// Which machines netboot the image (format v5+).
    #[br(if(version >= 5))]
    pub netboot_macs: Option<NetbootMacs>,
}

/// The patterns of the MAC addresses of machines that netboot an image.
#[binrw]
#[derive(Debug, Eq, PartialEq, Clone, Default)]
#[brw(big)]
pub struct NetbootMacs {
    #[br(temp)]
    #[bw(try_calc = u16::try_from(patterns.len()))]
    count: u16,

    #[br(count = count)]
    pub patterns: Vec<MacPattern>,
}

impl PrimaryHeader {
    /// Image name from the header.
    pub fn name_str(&self) -> String {
        String::from_utf8_lossy(&self.name).into_owned()
    }

    /// Image tag from the header.
    pub fn tag_str(&self) -> String {
        String::from_utf8_lossy(&self.tag).into_owned()
    }

    /// Hex-encoded content ID (SHA256 of the cluster region).
    pub fn content_id_hex(&self) -> String {
        hex::encode(self.content_id)
    }

    /// Display label joining the per-element names. Not an identifier —
    /// use `name_str()` for that.
    pub fn elements_label(&self) -> String {
        let parts: Vec<String> = self.elements.iter().map(|element| element.name()).collect();
        parts.join(" / ")
    }

    /// Byte range `(offset, size)` of the netboot section, or `None` if the
    /// image has none (v2 image, or v3 built without netboot data).
    pub fn netboot_region(&self) -> Option<(u64, u64)> {
        self.netboot_offset
            .zip(self.netboot_size)
            .filter(|&(offset, size)| offset != 0 && size != 0)
    }

    /// The patterns of the MAC addresses of machines that netboot the image.
    pub fn netboot_macs(&self) -> &[MacPattern] {
        self.netboot_macs
            .as_ref()
            .map_or(&[], |macs| macs.patterns.as_slice())
    }

    /// Byte range `(offset, size)` of the screenshot section, or `None` if
    /// the image has none (pre-v4 image, or built without a screenshot).
    pub fn screenshot_region(&self) -> Option<(u64, u64)> {
        self.screenshot_offset
            .zip(self.screenshot_size)
            .filter(|&(offset, size)| offset != 0 && size != 0)
    }
}

/// Contains metadata which may be encrypted.
#[derive(BinRead, BinWrite, Eq, PartialEq, Clone)]
#[brw(big)]
pub struct ProtectedHeader {
    /// The size in bytes of each disk block
    pub block_size: u32,

    /// The number of populated clusters in this image
    pub cluster_count: u32,

    /// Compression type used on clusters
    pub cluster_compression: ClusterCompressionType,

    /// Encryption type for the digest table and all clusters
    pub cluster_encryption: ClusterEncryptionType,

    /// Nonce values for each encrypted cluster
    #[br(count = if cluster_encryption != ClusterEncryptionType::None { cluster_count } else { 0 })]
    pub nonce_table: Vec<[u8; 12]>,

    /// Encryption key for all clusters
    pub cluster_key: [u8; 32],
}

impl std::fmt::Debug for ProtectedHeader {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProtectedHeader")
            .field("block_size", &self.block_size)
            .field("cluster_count", &self.cluster_count)
            .field("cluster_compression", &self.cluster_compression)
            .field("cluster_encryption", &self.cluster_encryption)
            .finish_non_exhaustive()
    }
}

#[derive(BinRead, BinWrite, Debug)]
#[brw(big)]
pub struct Directory {
    /// Nonce value used to encrypt the protected header
    pub protected_nonce: [u8; 12],

    /// Size of the protected header in bytes
    pub protected_size: u32,

    /// Nonce value used to encrypt the digest table
    pub digest_table_nonce: [u8; 12],

    /// Byte offset of the digest table within the image
    pub digest_table_offset: u64,

    /// Size of the digest table in bytes
    pub digest_table_size: u32,
}

/// Mapping of blocks to clusters within the image.
#[binrw]
#[derive(Debug, Eq, PartialEq, Clone)]
#[brw(big)]
pub struct DigestTable {
    #[br(temp)]
    #[bw(try_calc = u32::try_from(digest_table.len()))]
    digest_count: u32,

    /// Entry for each block that isn't zero. Several can share a cluster.
    #[br(count = digest_count)]
    pub digest_table: Vec<DigestTableEntry>,
}

/// An entry in the digest table which corresponds to one cluster.
#[derive(BinRead, BinWrite, Debug, Eq, PartialEq, Clone)]
#[brw(big)]
pub struct DigestTableEntry {
    /// The cluster's offset in the image file
    pub cluster_offset: u64,

    /// Byte offset into the data (blocks)
    pub block_offset: u64,

    /// SHA256 hash of the block before compression and/or encryption were applied
    pub digest: [u8; 32],
}

/// Represents a data cluster in the image file. Each cluster corresponds to a
/// fixed-size block in the user data.
#[derive(BinRead, BinWrite, Debug)]
#[brw(big)]
pub struct Cluster {
    /// Size of the cluster in bytes
    pub size: u32,

    /// Cluster data (might be compressed and encrypted)
    #[br(count = size)]
    pub data: Vec<u8>,
}

/// Optional trailing section holding everything needed to netboot the image:
/// the kernel, initrd, and kernel command line captured from the installed
/// system during the build. Stored after the directory, always plaintext
/// (netboot data is only written for unencrypted images), with kernel and
/// initrd zstd-compressed individually.
#[binrw]
#[derive(Debug, Eq, PartialEq, Clone)]
#[brw(magic = b"GBNB", big)]
pub struct NetbootSection {
    #[br(temp)]
    #[bw(try_calc = u16::try_from(cmdline.len()))]
    cmdline_length: u16,

    /// Kernel command line (UTF-8)
    #[br(count = cmdline_length)]
    pub cmdline: Vec<u8>,

    #[br(temp)]
    #[bw(try_calc = u32::try_from(kernel.len()))]
    kernel_size: u32,

    /// zstd-compressed kernel image
    #[br(count = kernel_size)]
    pub kernel: Vec<u8>,

    #[br(temp)]
    #[bw(try_calc = u32::try_from(initrd.len()))]
    initrd_size: u32,

    /// zstd-compressed initrd
    #[br(count = initrd_size)]
    pub initrd: Vec<u8>,
}

/// Decompressed netboot payload: what goes in (from the build) and comes out
/// (to the PXE server) of a [`NetbootSection`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NetbootAssets {
    /// Raw kernel image (e.g. bzImage)
    pub kernel: Vec<u8>,

    /// Raw initrd/initramfs image
    pub initrd: Vec<u8>,

    /// Kernel command line
    pub cmdline: String,

    /// The machines that netboot the image. Kept in the [`PrimaryHeader`]
    /// rather than the section, where they're quick to look up.
    pub macs: Vec<MacPattern>,
}

impl NetbootSection {
    /// Compress assets into their on-disk section form.
    pub fn from_assets(assets: &NetbootAssets) -> Result<Self> {
        Ok(Self {
            cmdline: assets.cmdline.as_bytes().to_vec(),
            kernel: zstd::encode_all(assets.kernel.as_slice(), 0)?,
            initrd: zstd::encode_all(assets.initrd.as_slice(), 0)?,
        })
    }

    /// Decompress the section back into usable assets for the given machines.
    pub fn into_assets(self, macs: Vec<MacPattern>) -> Result<NetbootAssets> {
        Ok(NetbootAssets {
            kernel: zstd::decode_all(Cursor::new(self.kernel))?,
            initrd: zstd::decode_all(Cursor::new(self.initrd))?,
            cmdline: String::from_utf8_lossy(&self.cmdline).into_owned(),
            macs,
        })
    }
}

/// Optional trailing section holding a PNG of the build VM's screen, taken
/// just before it was shut down. Stored after the directory (and netboot
/// section, if any), always plaintext, so it's only written for unencrypted
/// images.
#[binrw]
#[derive(Debug, Eq, PartialEq, Clone)]
#[brw(magic = b"GBSS", big)]
pub struct ScreenshotSection {
    #[br(temp)]
    #[bw(try_calc = u32::try_from(png.len()))]
    png_size: u32,

    /// PNG-encoded screenshot
    #[br(count = png_size)]
    pub png: Vec<u8>,
}

/// Build an encryption key from the given password.
fn new_key(password: String) -> Aes256Gcm {
    let hash: [u8; 32] = Sha256::new()
        .chain_update(password.as_bytes())
        .finalize()
        .into();
    Aes256Gcm::new(&Key::<Aes256Gcm>::from(hash))
}

/// Build a map from `cluster_offset` to the unique-cluster ordinal (the
/// position of that cluster_offset in first-seen order across the digest
/// table). Used to look up per-cluster nonces, since `nonce_table` only
/// holds one entry per *unique* cluster while `digest_table` has one entry
/// per *block* (deduplicated clusters share an offset and thus a nonce).
fn build_cluster_ordinal_map(digest_table: &[DigestTableEntry]) -> HashMap<u64, usize> {
    let mut map: HashMap<u64, usize> = HashMap::new();
    for entry in digest_table {
        let next_idx = map.len();
        map.entry(entry.cluster_offset).or_insert(next_idx);
    }
    map
}

/// Reverse the on-disk transforms of a single cluster's `data`: decrypt (if the
/// image is encrypted) using the nonce at `nonce_idx`, then decompress. Returns
/// the plaintext cluster bytes. `cluster_offset` is used only for error context.
fn decode_cluster(
    header: &ProtectedHeader,
    cipher: &Aes256Gcm,
    nonce_idx: usize,
    data: Vec<u8>,
    cluster_offset: u64,
) -> Result<Vec<u8>> {
    let data = match header.cluster_encryption {
        ClusterEncryptionType::None => data,
        ClusterEncryptionType::Aes256 => cipher
            .decrypt(&Nonce::from(header.nonce_table[nonce_idx]), data.as_ref())
            .map_err(|e| anyhow::anyhow!("decrypt cluster {cluster_offset}: {e}"))?,
    };
    let data = match header.cluster_compression {
        ClusterCompressionType::None => data,
        ClusterCompressionType::Zstd => zstd::decode_all(Cursor::new(data))?,
    };
    Ok(data)
}

/// Size cap for the netboot section (carries a compressed kernel + initrd).
const NETBOOT_SECTION_CAP: usize = 1024 * 1024 * 1024;
/// Size cap for the screenshot section.
const SCREENSHOT_SECTION_CAP: usize = 32 * 1024 * 1024;

/// What the registry's `/manifest` endpoint returns, so a streaming client can
/// parse the four metadata sections without seeking into the much larger
/// cluster region. Each section is the bytes as they appear on disk (encrypted
/// if the source `.gb` is encrypted); [`parse_manifest`] decodes them.
#[binrw]
#[derive(Debug, Eq, PartialEq)]
#[brw(magic = b"GBMF", big)]
pub struct ManifestBlob {
    /// Format version, followed by reserved bytes
    #[br(temp, assert(version == 1, "unsupported manifest version: {version}"))]
    #[bw(calc = 1)]
    #[brw(pad_after = 3)]
    version: u8,

    #[br(temp)]
    #[bw(try_calc = u32::try_from(primary_bytes.len()))]
    primary_size: u32,

    #[br(count = primary_size)]
    pub primary_bytes: Vec<u8>,

    #[br(temp)]
    #[bw(try_calc = u32::try_from(protected_bytes.len()))]
    protected_size: u32,

    #[br(count = protected_size)]
    pub protected_bytes: Vec<u8>,

    #[br(temp)]
    #[bw(try_calc = u32::try_from(directory_bytes.len()))]
    directory_size: u32,

    #[br(count = directory_size)]
    pub directory_bytes: Vec<u8>,

    #[br(temp)]
    #[bw(try_calc = u32::try_from(digest_table_bytes.len()))]
    digest_table_size: u32,

    #[br(count = digest_table_size)]
    pub digest_table_bytes: Vec<u8>,
}

impl ManifestBlob {
    /// Parse a manifest blob, e.g. from a registry's response.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self> {
        Ok(Cursor::new(bytes).read_be()?)
    }

    /// Serialise the manifest blob to bytes.
    pub fn to_bytes(&self) -> Result<Vec<u8>> {
        let mut out = Cursor::new(Vec::new());
        self.write(&mut out)?;
        Ok(out.into_inner())
    }
}

/// Parse a big-endian metadata section (directory, protected header, digest
/// table) from its bytes as stored, decrypting them first when the image is
/// encrypted. `label` names the section in error messages.
fn decode_section<T>(
    cipher: &Aes256Gcm,
    encryption: &HeaderEncryptionType,
    bytes: &[u8],
    nonce: &[u8; 12],
    label: &str,
) -> Result<T>
where
    T: for<'a> BinRead<Args<'a> = ()>,
{
    let section = match encryption {
        HeaderEncryptionType::None => Cursor::new(bytes).read_be()?,
        HeaderEncryptionType::Aes256 => {
            let plain = cipher
                .decrypt(&Nonce::from(*nonce), bytes)
                .map_err(|e| anyhow::anyhow!("decrypt {label}: {e}"))?;
            Cursor::new(plain).read_be()?
        }
    };
    Ok(section)
}

/// Serialise a metadata section into the bytes to store, encrypting them
/// when the image is encrypted. The reverse of [`decode_section`].
fn encode_section<T>(
    cipher: &Aes256Gcm,
    encryption: &HeaderEncryptionType,
    section: &T,
    nonce: &[u8; 12],
    label: &str,
) -> Result<Vec<u8>>
where
    T: for<'a> BinWrite<Args<'a> = ()>,
{
    let mut bytes = Cursor::new(Vec::new());
    section.write_be(&mut bytes)?;
    let bytes = bytes.into_inner();
    Ok(match encryption {
        HeaderEncryptionType::None => bytes,
        HeaderEncryptionType::Aes256 => cipher
            .encrypt(&Nonce::from(*nonce), bytes.as_slice())
            .map_err(|e| anyhow::anyhow!("encrypt {label}: {e}"))?,
    })
}

/// Write a plaintext section at the end of a file and return its offset and
/// size.
fn append_section<T>(file: &mut File, section: &T) -> Result<(u64, u64)>
where
    T: for<'a> BinWrite<Args<'a> = ()>,
{
    let offset = file.stream_position()?;
    section.write_be(file)?;
    Ok((offset, file.stream_position()? - offset))
}

/// Read `size` bytes at `offset` of a file.
fn read_region(file: &mut File, offset: u64, size: u64) -> Result<Vec<u8>> {
    let mut buf = vec![0u8; size as usize];
    file.seek(SeekFrom::Start(offset))?;
    file.read_exact(&mut buf)?;
    Ok(buf)
}

/// Open the file or block device at `dest` to write a disk of `size` bytes.
/// Also returns whether it's known to hold only zeros: a file is emptied.
fn open_dest(dest: &Path, size: u64) -> Result<(File, bool)> {
    info!(dest = ?dest, "Preparing to stream-write image");

    let mut dest_file = std::fs::OpenOptions::new()
        .create(true)
        // Truncation only makes sense for regular files; they are emptied
        // with set_len below instead.
        .truncate(false)
        .write(true)
        .read(true)
        .open(dest)?;

    let is_file = dest_file.metadata()?.is_file();
    if is_file {
        // Whatever the file held before must not show through where the image
        // has no cluster
        dest_file.set_len(0)?;
        dest_file.set_len(size)?;
    } else {
        // Block devices can't be resized, so verify up front that they're
        // large enough rather than failing partway through the write.
        // metadata().len() reports 0 for them, so seek to the end instead.
        let capacity = dest_file.seek(SeekFrom::End(0))?;
        if capacity < size {
            bail!(
                "destination is too small: {capacity} bytes available but the image requires {size} bytes"
            );
        }
    }
    Ok((dest_file, is_file))
}

/// Reads byte ranges of a file back-to-back.
pub struct RangeReader {
    current: Take<File>,
    rest: std::vec::IntoIter<Range<u64>>,
}

impl RangeReader {
    pub fn open(path: &Path, ranges: Vec<Range<u64>>) -> Result<Self> {
        Ok(Self {
            current: File::open(path)?.take(0),
            rest: ranges.into_iter(),
        })
    }
}

impl Read for RangeReader {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        loop {
            let read = self.current.read(buf)?;
            if read > 0 || buf.is_empty() {
                return Ok(read);
            }
            let Some(range) = self.rest.next() else {
                return Ok(0);
            };
            self.current.get_mut().seek(SeekFrom::Start(range.start))?;
            self.current.set_limit(range.end - range.start);
        }
    }
}

/// What an image's manifest tells: everything needed to write or verify the
/// image without its cluster region.
#[derive(Debug)]
pub struct Manifest {
    pub primary_header: PrimaryHeader,
    pub protected_header: ProtectedHeader,
    pub digest_table: DigestTable,
    /// Where the cluster region of the original `.gb` file starts and ends,
    /// which is where [`Manifest::write`] fetches from.
    pub cluster_region: (u64, u64),
}

/// Parse a manifest blob, decrypting each section if the source image is
/// encrypted.
pub fn parse_manifest(blob: &ManifestBlob, password: Option<String>) -> Result<Manifest> {
    let primary: PrimaryHeader = Cursor::new(&blob.primary_bytes).read_be()?;

    let cipher = new_key(password.unwrap_or_default());
    let enc = &primary.encryption_type;

    // The directory holds the nonces for the remaining sections, so it must be
    // decoded first.
    let directory: Directory = decode_section(
        &cipher,
        enc,
        &blob.directory_bytes,
        &primary.directory_nonce,
        "directory",
    )?;
    let protected: ProtectedHeader = decode_section(
        &cipher,
        enc,
        &blob.protected_bytes,
        &directory.protected_nonce,
        "protected",
    )?;
    let mut digest: DigestTable = decode_section(
        &cipher,
        enc,
        &blob.digest_table_bytes,
        &directory.digest_table_nonce,
        "digest_table",
    )?;
    // Images of builds that made checkpoints used to have empty blocks past the
    // end of the disk, for the VM state
    digest
        .digest_table
        .retain(|block| block.block_offset < primary.size);

    Ok(Manifest {
        primary_header: primary,
        protected_header: protected,
        digest_table: digest,
        cluster_region: (
            blob.primary_bytes.len() as u64 + blob.protected_bytes.len() as u64,
            directory.digest_table_offset,
        ),
    })
}

/// Random access to the disk of an image, without expanding it first.
///
/// The image file is held open, so the disk stays readable when the image is
/// deleted or replaced.
pub struct DiskReader {
    file: File,
    size: u64,
    header: ProtectedHeader,
    cipher: Aes256Gcm,
    /// The blocks that aren't zero, by their offset
    blocks: Vec<DigestTableEntry>,
    nonce_idx_by_offset: HashMap<u64, usize>,
}

impl DiskReader {
    /// The size of the disk in bytes.
    pub fn size(&self) -> u64 {
        self.size
    }

    /// Fill `buf` with the disk's contents at `offset`. What's past the end of
    /// the disk reads as zeros.
    pub fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<()> {
        buf.fill(0);
        let end = offset + buf.len() as u64;
        let block_size = u64::from(self.header.block_size);
        let first = self
            .blocks
            .partition_point(|block| block.block_offset + block_size <= offset);

        for block in self.blocks[first..]
            .iter()
            .take_while(|block| block.block_offset < end)
        {
            let data = self.read_block(block)?;
            let from = offset.max(block.block_offset);
            let to = end.min(block.block_offset + data.len() as u64);
            if from < to {
                buf[(from - offset) as usize..(to - offset) as usize].copy_from_slice(
                    &data[(from - block.block_offset) as usize..(to - block.block_offset) as usize],
                );
            }
        }
        Ok(())
    }

    fn read_block(&self, block: &DigestTableEntry) -> Result<Vec<u8>> {
        let offset = block.cluster_offset;
        let mut size = [0u8; 4];
        self.file.read_exact_at(&mut size, offset)?;
        let size = u32::from_be_bytes(size);
        if u64::from(size) > u64::from(self.header.block_size) * 4 {
            bail!("cluster at offset {offset} declares an excessive size of {size}");
        }
        let mut data = vec![0u8; size as usize];
        self.file
            .read_exact_at(&mut data, offset + 4)
            .with_context(|| format!("read cluster at offset {offset}"))?;
        let data = decode_cluster(
            &self.header,
            &self.cipher,
            self.nonce_idx_by_offset[&offset],
            data,
            offset,
        )?;
        if Sha256::digest(&data)[..] != block.digest {
            bail!("cluster at offset {offset} doesn't match its digest: the image is corrupt");
        }
        Ok(data)
    }
}

/// The identity and encryption config written into a goldboot image when it is
/// created from a qcow source. Grouping these together keeps `from_qcow`'s
/// signature focused on the I/O it performs (source, destination, progress).
pub struct ImageConfig {
    /// The image's name, validated and written into the `PrimaryHeader`.
    pub name: String,

    /// The image's tag, validated and written into the `PrimaryHeader`.
    pub tag: String,

    /// The target architecture.
    pub arch: ImageArch,

    /// The element headers describing the image's contents.
    pub metadata: Vec<ElementHeader>,

    /// Optional password; when set, the header and clusters are encrypted.
    pub password: Option<String>,

    /// Optional netboot payload captured during the build. Only written for
    /// unencrypted images (netboot serving requires plaintext access).
    pub netboot: Option<NetbootAssets>,

    /// Optional PNG of the build VM's screen, taken just before shutdown.
    /// Only written for unencrypted images.
    pub screenshot: Option<Vec<u8>>,
}

impl ImageHandle {
    /// Read everything but the clusters, decrypting it if the image is
    /// encrypted.
    pub fn load(&self, password: Option<String>) -> Result<Manifest> {
        // The directory tells where the other sections are
        let decrypted;
        let directory = match &self.directory {
            Some(directory) => directory,
            None => {
                let header = &self.primary_header;
                let bytes = read_region(
                    &mut File::open(&self.path)?,
                    header.directory_offset,
                    header.directory_size.into(),
                )?;
                decrypted = decode_section(
                    &new_key(password.clone().unwrap_or_default()),
                    &header.encryption_type,
                    &bytes,
                    &header.directory_nonce,
                    "directory",
                )?;
                &decrypted
            }
        };
        parse_manifest(&self.manifest_blob(directory)?, password)
    }

    /// Open a new handle on the given file.
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        let mut file = File::open(path)?;

        debug!(path = ?path, "Opening image");

        // Read primary header (always plaintext)
        let primary_header: PrimaryHeader = file.read_be()?;
        debug!(primary_header = ?primary_header, "Primary header");

        // The image's "id" is now the content ID (cluster-region SHA256),
        // already stored in the primary header.
        let id = primary_header.content_id_hex();

        let directory = match primary_header.encryption_type {
            HeaderEncryptionType::None => {
                file.seek(SeekFrom::Start(primary_header.directory_offset))?;
                Some(file.read_be()?)
            }
            HeaderEncryptionType::Aes256 => None,
        };

        Ok(Self {
            id,
            primary_header,
            directory,
            path: path.to_path_buf(),
            file_size: file.metadata()?.len(),
        })
    }

    /// The directory of an image that isn't encrypted.
    fn plain_directory(&self) -> Result<&Directory> {
        self.directory
            .as_ref()
            .context("encrypted images are not yet supported by the registry")
    }

    /// Compute the byte length of the primary header as serialised on disk.
    fn primary_header_len(&self) -> Result<u64> {
        let mut cur = Cursor::new(Vec::new());
        self.primary_header.write(&mut cur)?;
        Ok(cur.into_inner().len() as u64)
    }

    /// Read a [`ManifestBlob`] directly from this image's on-disk file. The
    /// returned bytes are exactly the four metadata sections as stored. Used
    /// by the registry server to answer `/manifest` requests. Fails if the
    /// image is encrypted.
    pub fn read_manifest_blob(&self) -> Result<ManifestBlob> {
        self.manifest_blob(self.plain_directory()?)
    }

    fn manifest_blob(&self, directory: &Directory) -> Result<ManifestBlob> {
        let header = &self.primary_header;
        let primary_len = self.primary_header_len()?;

        let mut file = File::open(&self.path)?;
        let primary_bytes = read_region(&mut file, 0, primary_len)?;
        let protected_bytes = read_region(&mut file, primary_len, directory.protected_size.into())?;
        let digest_table_bytes = read_region(
            &mut file,
            directory.digest_table_offset,
            directory.digest_table_size.into(),
        )?;
        let directory_bytes = read_region(
            &mut file,
            header.directory_offset,
            header.directory_size.into(),
        )?;

        Ok(ManifestBlob {
            primary_bytes,
            protected_bytes,
            directory_bytes,
            digest_table_bytes,
        })
    }

    /// Open the disk of an image that isn't encrypted for random access.
    pub fn disk_reader(&self) -> Result<DiskReader> {
        self.plain_directory()?;
        let manifest = self.load(None)?;
        let nonce_idx_by_offset = build_cluster_ordinal_map(&manifest.digest_table.digest_table);
        let mut blocks = manifest.digest_table.digest_table;
        blocks.sort_unstable_by_key(|block| block.block_offset);
        Ok(DiskReader {
            file: File::open(&self.path)?,
            size: manifest.primary_header.size,
            cipher: Aes256Gcm::new(&Key::<Aes256Gcm>::from(
                manifest.protected_header.cluster_key,
            )),
            header: manifest.protected_header,
            blocks,
            nonce_idx_by_offset,
        })
    }

    /// Read and decompress the image's netboot payload, if any. Returns
    /// `None` for images without one; a present-but-unreadable section
    /// (e.g. truncated by a client that predates the format) is also
    /// treated as absent, with a warning.
    pub fn read_netboot(&self) -> Result<Option<NetbootAssets>> {
        self.read_trailing_section::<NetbootSection>(
            self.primary_header.netboot_region(),
            NETBOOT_SECTION_CAP,
            "netboot",
        )?
        .map(|section| section.into_assets(self.primary_header.netboot_macs().to_vec()))
        .transpose()
    }

    /// Read the PNG of the build VM's final screen, if the image has one. A
    /// present-but-unreadable section is treated as absent, with a warning.
    pub fn read_screenshot(&self) -> Result<Option<Vec<u8>>> {
        Ok(self
            .read_trailing_section::<ScreenshotSection>(
                self.primary_header.screenshot_region(),
                SCREENSHOT_SECTION_CAP,
                "screenshot",
            )?
            .map(|section| section.png))
    }

    /// Read one of the plaintext sections appended after the directory, at
    /// `region`. One that's oversized, past the end of the file, or doesn't
    /// parse is treated as absent, with a warning.
    fn read_trailing_section<T>(
        &self,
        region: Option<(u64, u64)>,
        cap: usize,
        label: &str,
    ) -> Result<Option<T>>
    where
        T: for<'a> BinRead<Args<'a> = ()>,
    {
        let Some((offset, size)) = region else {
            return Ok(None);
        };
        if size > cap as u64 {
            warn!(size, "{label} section exceeds size cap; ignoring");
            return Ok(None);
        }
        let mut file = File::open(&self.path)?;
        let file_len = file.metadata()?.len();
        if offset.checked_add(size).is_none_or(|end| end > file_len) {
            warn!(
                offset,
                size, "{label} section extends past end of file; ignoring"
            );
            return Ok(None);
        }
        match Cursor::new(read_region(&mut file, offset, size)?).read_be::<T>() {
            Ok(section) => Ok(Some(section)),
            Err(e) => {
                warn!(error = %e, "invalid {label} section; ignoring");
                Ok(None)
            }
        }
    }

    /// Compute the byte range `[start, end)` within the underlying `.gb`
    /// file that contains the cluster region (i.e. all `Cluster` records
    /// laid out back-to-back, excluding the headers and the trailing digest
    /// table / directory). Used by the registry server to stream the
    /// cluster region in response to `/clusters` requests. Fails if the image
    /// is encrypted.
    pub fn cluster_region_bounds(&self) -> Result<(u64, u64)> {
        let directory = self.plain_directory()?;

        // The protected header sits immediately after the primary header.
        let start = self.primary_header_len()? + directory.protected_size as u64;
        let end = directory.digest_table_offset;
        if end < start {
            bail!(
                "malformed image: digest_table_offset {} precedes cluster region start {}",
                end,
                start
            );
        }
        Ok((start, end))
    }

    /// Convert a qcow image into a goldboot image.
    ///
    /// `name` and `tag` are validated and written into the image's
    /// `PrimaryHeader`. They participate in the on-disk header bytes and
    /// therefore in any later whole-file integrity checks, but are
    /// deliberately not part of `content_id` — that is computed over the
    /// cluster region only.
    ///
    /// `progress` is called with the bytes of the disk just gone through and
    /// its size. An error from it ends the conversion.
    pub fn from_qcow<F: Fn(u64, u64) -> Result<()>>(
        config: ImageConfig,
        source: &Qcow3,
        dest: impl AsRef<Path>,
        progress: F,
    ) -> Result<()> {
        info!(qcow = ?source, "Converting qcow image to goldboot image");

        let cluster_size = source.header.cluster_size();
        let mut writer = ImageWriter::create(
            dest.as_ref(),
            config,
            source.header.size,
            cluster_size as u32,
            source.count_clusters()? as u32,
        )?;
        let mut source_file = File::open(&source.path)?;

        // Write each allocated qcow cluster as a block of the image
        let mut block_offset: u64 = 0;
        for l1_entry in &source.l1_table {
            let Some(l2_table) = l1_entry.read_l2(&mut source_file, source.header.cluster_bits)
            else {
                let skipped = cluster_size * source.header.l2_entries_per_cluster();
                block_offset += skipped;
                progress(skipped, source.header.size)?;
                continue;
            };
            for l2_entry in l2_table {
                if let Some(contents) = l2_entry.read_contents(
                    &mut source_file,
                    cluster_size,
                    source.header.compression_type,
                )? {
                    writer.push(block_offset, contents)?;
                }
                block_offset += cluster_size;
                progress(cluster_size, source.header.size)?;
            }
        }

        writer.finish()
    }
}

impl Manifest {
    /// How many blocks the image has, and their size in bytes: what the
    /// progress callbacks of [`Self::write`] and [`Self::verify`] go through.
    pub fn geometry(&self) -> (usize, u64) {
        (
            self.digest_table.digest_table.len(),
            self.protected_header.block_size.into(),
        )
    }

    /// Write the image's disk to `dest`, fetching only the clusters of blocks
    /// that `dest` doesn't already hold.
    ///
    /// Every block of `dest` is read first. Then `fetch` is called with the
    /// byte ranges of the `.gb` file that are needed, in increasing order and
    /// all within `cluster_region`, and returns a stream of their contents
    /// back-to-back. It isn't called when none are.
    ///
    /// Blocks that aren't in the digest table are zero, and are cleared where
    /// a device still holds something else.
    ///
    /// Several blocks can share a cluster, which is fetched and decoded once.
    ///
    /// The progress callback receives `(block_index, state)` for each block:
    /// - `None`        — block is dirty and is going to be written
    /// - `Some(true)`  — block was dirty and has been written
    /// - `Some(false)` — block was already up to date, no write needed
    pub fn write<R: Read, F: Fn(usize, Option<bool>)>(
        &self,
        fetch: impl FnOnce(Vec<Range<u64>>) -> Result<R>,
        dest: impl AsRef<Path>,
        progress: F,
    ) -> Result<()> {
        let (mut dest, blank) = open_dest(dest.as_ref(), self.primary_header.size)?;
        self.write_changed(fetch, &mut dest, blank, progress)
    }

    /// [`Self::write`] with the clusters of the image file at `image`, which
    /// this is the manifest of.
    pub fn write_from<F: Fn(usize, Option<bool>)>(
        &self,
        image: &Path,
        dest: impl AsRef<Path>,
        progress: F,
    ) -> Result<()> {
        self.write(|ranges| RangeReader::open(image, ranges), dest, progress)
    }

    /// The part of [`Self::write`] that follows once `dest` is open and large
    /// enough. A `blank` one is known to hold only zeros.
    fn write_changed<R: Read, F: Fn(usize, Option<bool>)>(
        &self,
        fetch: impl FnOnce(Vec<Range<u64>>) -> Result<R>,
        dest: &mut File,
        blank: bool,
        progress: F,
    ) -> Result<()> {
        let Self {
            primary_header,
            protected_header,
            digest_table,
            cluster_region,
        } = self;
        let entries = &digest_table.digest_table;

        // A cluster ends where the next one starts
        let mut offsets: Vec<u64> = entries.iter().map(|e| e.cluster_offset).collect();
        offsets.sort_unstable();
        offsets.dedup();
        let (region_start, region_end) = *cluster_region;
        if offsets.first().is_some_and(|&o| o < region_start)
            || offsets.last().is_some_and(|&o| o >= region_end)
        {
            bail!("malformed image: the digest table points outside of the cluster region");
        }
        offsets.push(region_end);

        let block_size = u64::from(protected_header.block_size);
        let disk_size = primary_header.size;
        if entries.iter().any(|e| e.block_offset % block_size != 0) {
            bail!("malformed image: the digest table has blocks that aren't aligned");
        }
        let entry_by_offset: HashMap<u64, usize> = entries
            .iter()
            .enumerate()
            .map(|(i, entry)| (entry.block_offset, i))
            .collect();

        // Find the blocks that have to be written, by the cluster they need,
        // and the ones that have to be cleared
        let mut dirty: HashMap<u64, Vec<usize>> = HashMap::new();
        let mut stale: Vec<u64> = Vec::new();
        let mut block = vec![0u8; block_size as usize];
        let zeros = vec![0u8; block_size as usize];
        // The digest of a trailing partial block only covers the bytes up to
        // the end of the image's disk
        let block_len = |offset: u64| (disk_size - offset).min(block_size) as usize;
        for offset in (0..disk_size).step_by(block_size as usize) {
            let entry = entry_by_offset.get(&offset);
            if entry.is_none() && blank {
                continue;
            }
            let block = &mut block[..block_len(offset)];
            dest.seek(SeekFrom::Start(offset))?;
            dest.read_exact(block)?;

            let Some(&i) = entry else {
                if *block != zeros[..block.len()] {
                    stale.push(offset);
                }
                continue;
            };
            let hash: [u8; 32] = Sha256::new().chain_update(&block).finalize().into();
            if hash == entries[i].digest {
                progress(i, Some(false));
            } else {
                progress(i, None);
                dirty.entry(entries[i].cluster_offset).or_default().push(i);
            }
        }

        let clusters: Vec<Range<u64>> = offsets
            .windows(2)
            .map(|pair| pair[0]..pair[1])
            .filter(|cluster| dirty.contains_key(&cluster.start))
            .collect();
        if clusters.is_empty() && stale.is_empty() {
            info!("The destination is already up to date");
            return Ok(());
        }
        let ranges: Vec<Range<u64>> = clusters
            .chunk_by(|a, b| a.end == b.start)
            .map(|run| run[0].start..run[run.len() - 1].end)
            .collect();
        info!(
            blocks = dirty.values().map(Vec::len).sum::<usize>(),
            total_blocks = entries.len(),
            bytes = ranges.iter().map(|r| r.end - r.start).sum::<u64>(),
            total_bytes = region_end - region_start,
            cleared_blocks = stale.len(),
            "Fetching the clusters that changed"
        );
        // Before anything is written, in case it fails
        let stream = match ranges.is_empty() {
            true => None,
            false => Some(BufReader::new(fetch(ranges)?)),
        };

        for offset in stale {
            dest.seek(SeekFrom::Start(offset))?;
            dest.write_all(&zeros[..block_len(offset)])?;
        }
        let Some(mut stream) = stream else {
            return Ok(());
        };

        let cluster_cipher = Aes256Gcm::new(&Key::<Aes256Gcm>::from(protected_header.cluster_key));
        let nonce_idx_by_offset = build_cluster_ordinal_map(entries);
        let max_cluster_bytes = block_size.saturating_mul(4);

        for cluster in clusters {
            let cluster_offset = cluster.start;
            let mut record = (&mut stream).take(cluster.end - cluster.start);

            // Read the cluster header (u32 BE size)
            let mut size_bytes = [0u8; 4];
            record.read_exact(&mut size_bytes)?;
            let cluster_size = u32::from_be_bytes(size_bytes) as u64;
            if cluster_size > max_cluster_bytes {
                bail!(
                    "cluster at offset {} declares size {} which exceeds the {}-byte cap",
                    cluster_offset,
                    cluster_size,
                    max_cluster_bytes
                );
            }
            let mut data = vec![0u8; cluster_size as usize];
            record
                .read_exact(&mut data)
                .with_context(|| format!("read cluster at offset {cluster_offset}"))?;
            // Discard any padding before the next cluster
            std::io::copy(&mut record, &mut std::io::sink())?;

            // Reverse encryption and compression.
            let plain = decode_cluster(
                protected_header,
                &cluster_cipher,
                nonce_idx_by_offset[&cluster_offset],
                data,
                cluster_offset,
            )?;

            // The image may have been replaced since its digest table was read
            let digest: [u8; 32] = Sha256::new().chain_update(&plain).finalize().into();

            // Place at every block_offset that references this cluster.
            for &i in &dirty[&cluster_offset] {
                let entry = &entries[i];
                if digest != entry.digest {
                    bail!(
                        "cluster at offset {cluster_offset} doesn't match its digest: the image is corrupt or was replaced during the write"
                    );
                }

                // Handle a trailing partial block at end-of-disk
                let max_len = primary_header.size.saturating_sub(entry.block_offset) as usize;
                dest.seek(SeekFrom::Start(entry.block_offset))?;
                dest.write_all(&plain[..plain.len().min(max_len)])?;
                progress(i, Some(true));
            }
        }

        Ok(())
    }

    /// Verify the image contents on disk by reading and hashing each block.
    ///
    /// The progress callback receives `(block_index, verified)`:
    /// - `None`       — block is now being read/hashed
    /// - `Some(true)` — block hash matched
    /// - `Some(false)`— block hash did not match (corruption detected)
    pub fn verify<F: Fn(usize, Option<bool>)>(
        &self,
        dest: impl AsRef<Path>,
        progress: F,
    ) -> Result<()> {
        let mut dest = std::fs::OpenOptions::new().read(true).open(dest)?;

        let mut block = vec![0u8; self.protected_header.block_size as usize];

        for (i, entry) in self.digest_table.digest_table.iter().enumerate() {
            progress(i, None);

            dest.seek(SeekFrom::Start(entry.block_offset))?;
            let hash: [u8; 32] = match dest.read_exact(&mut block) {
                Ok(_) => Sha256::new().chain_update(&block).finalize().into(),
                Err(_) => [0u8; 32],
            };

            progress(i, Some(hash == entry.digest));
        }

        Ok(())
    }
}

/// Writes a new image file from the blocks of a disk: one cluster for each
/// distinct block, followed by the digest table, the directory, and the
/// optional trailing sections. Clusters are always zstd-compressed, and the
/// headers and clusters are encrypted when the config has a password.
struct ImageWriter {
    file: File,
    header_cipher: Aes256Gcm,
    cluster_cipher: Aes256Gcm,
    primary_header: PrimaryHeader,
    protected_header: ProtectedHeader,
    directory: Directory,
    digest_table: DigestTable,

    /// Where the cluster of each distinct block digest was written, so an
    /// identical block reuses it (and its nonce) instead of being written again
    cluster_offsets: HashMap<[u8; 32], u64>,

    /// Streaming hash over the cluster region, which becomes the content_id.
    /// The on-disk layout of each cluster is `size: u32 BE` followed by
    /// `data: [u8; size]`, so it is fed exactly those bytes.
    content_hasher: Sha256,

    netboot: Option<NetbootAssets>,
    screenshot: Option<Vec<u8>>,
}

impl ImageWriter {
    /// Start writing an image of a disk of `size` bytes to `dest`. At most
    /// `block_count` blocks of `block_size` bytes may be pushed.
    fn create(
        dest: &Path,
        config: ImageConfig,
        size: u64,
        block_size: u32,
        block_count: u32,
    ) -> Result<Self> {
        let ImageConfig {
            name,
            tag,
            arch,
            metadata,
            password,
            netboot,
            screenshot,
        } = config;

        validate_ref_segment(&name).context("invalid image name")?;
        validate_ref_segment(&tag).context("invalid image tag")?;

        let encrypted = password.is_some();
        let header_cipher = new_key(password.unwrap_or_default());
        let mut rng = rand::rng();

        // The directory, content_id and trailing section fields are filled in
        // by finish(), once everything else has been written
        let primary_header = PrimaryHeader {
            version: 5,
            arch,
            size,
            directory_nonce: rng.random(),
            directory_offset: 0,
            directory_size: 0,
            timestamp: SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs(),
            encryption_type: if encrypted {
                HeaderEncryptionType::Aes256
            } else {
                HeaderEncryptionType::None
            },
            elements: metadata,
            name: name.into_bytes(),
            tag: tag.into_bytes(),
            content_id: [0u8; 32],
            netboot_offset: Some(0),
            netboot_size: Some(0),
            screenshot_offset: Some(0),
            screenshot_size: Some(0),
            // An encrypted image doesn't get the netboot payload either
            netboot_macs: Some(NetbootMacs {
                patterns: match &netboot {
                    Some(netboot) if !encrypted => netboot.macs.clone(),
                    _ => vec![],
                },
            }),
        };

        // The protected header precedes the clusters, so it's written before
        // deduplication is known: it counts every block and holds a nonce for
        // each, and the nonces of deduplicated blocks go unused.
        let protected_header = ProtectedHeader {
            block_size,
            cluster_count: block_count,
            cluster_compression: ClusterCompressionType::Zstd,
            cluster_encryption: if encrypted {
                ClusterEncryptionType::Aes256
            } else {
                ClusterEncryptionType::None
            },
            cluster_key: rng.random(),
            nonce_table: if encrypted {
                (0..block_count).map(|_| rng.random()).collect()
            } else {
                vec![]
            },
        };
        let cluster_cipher = Aes256Gcm::new(&Key::<Aes256Gcm>::from(protected_header.cluster_key));

        let mut directory = Directory {
            protected_nonce: rng.random(),
            protected_size: 0,
            digest_table_nonce: rng.random(),
            digest_table_offset: 0,
            digest_table_size: 0,
        };

        let mut file = File::create(dest)?;
        primary_header.write(&mut file)?;

        debug!(protected_header = ?protected_header, "Writing protected header");
        let protected_header_bytes = encode_section(
            &header_cipher,
            &primary_header.encryption_type,
            &protected_header,
            &directory.protected_nonce,
            "protected",
        )?;
        directory.protected_size = protected_header_bytes.len() as u32;
        file.write_all(&protected_header_bytes)?;

        Ok(Self {
            file,
            header_cipher,
            cluster_cipher,
            primary_header,
            protected_header,
            directory,
            digest_table: DigestTable {
                digest_table: vec![],
            },
            cluster_offsets: HashMap::new(),
            content_hasher: Sha256::new(),
            netboot,
            screenshot,
        })
    }

    /// Add the block of the disk at `block_offset`. Blocks must be pushed in
    /// increasing order of offset.
    fn push(&mut self, block_offset: u64, mut data: Vec<u8>) -> Result<()> {
        // Truncate the final block if the disk size is not block-aligned
        let remaining = self.primary_header.size.saturating_sub(block_offset);
        if data.len() as u64 > remaining {
            data.truncate(remaining as usize);
        }

        let digest: [u8; 32] = Sha256::new().chain_update(&data).finalize().into();

        let cluster_offset = match self.cluster_offsets.get(&digest) {
            Some(&offset) => offset,
            None => {
                let offset = self.file.stream_position()?;

                // Readers find a cluster's nonce by its ordinal among the
                // distinct clusters, in the order they were written
                let ordinal = self.cluster_offsets.len();
                let data = zstd::encode_all(Cursor::new(data), 0)?;
                let data = match self.protected_header.cluster_encryption {
                    ClusterEncryptionType::None => data,
                    ClusterEncryptionType::Aes256 => self
                        .cluster_cipher
                        .encrypt(
                            &Nonce::from(self.protected_header.nonce_table[ordinal]),
                            data.as_ref(),
                        )
                        .map_err(|e| anyhow::anyhow!("encryption failed: {e}"))?,
                };

                let cluster = Cluster {
                    size: data.len() as u32,
                    data,
                };
                trace!(
                    cluster_size = cluster.size,
                    cluster_offset = offset,
                    "Recording cluster",
                );
                cluster.write(&mut self.file)?;
                self.content_hasher.update(cluster.size.to_be_bytes());
                self.content_hasher.update(&cluster.data);

                self.cluster_offsets.insert(digest, offset);
                offset
            }
        };

        self.digest_table.digest_table.push(DigestTableEntry {
            digest,
            block_offset,
            cluster_offset,
        });
        Ok(())
    }

    /// Write the digest table, the directory and the trailing sections, then
    /// rewrite the primary header to point at them.
    fn finish(mut self) -> Result<()> {
        let encryption = self.primary_header.encryption_type.clone();
        self.primary_header.content_id = self.content_hasher.finalize().into();

        let digest_table_bytes = encode_section(
            &self.header_cipher,
            &encryption,
            &self.digest_table,
            &self.directory.digest_table_nonce,
            "digest_table",
        )?;
        self.directory.digest_table_offset = self.file.stream_position()?;
        self.directory.digest_table_size = digest_table_bytes.len() as u32;
        self.file.write_all(&digest_table_bytes)?;

        let directory_bytes = encode_section(
            &self.header_cipher,
            &encryption,
            &self.directory,
            &self.primary_header.directory_nonce,
            "directory",
        )?;
        self.primary_header.directory_offset = self.file.stream_position()?;
        self.primary_header.directory_size = directory_bytes.len() as u32;
        self.file.write_all(&directory_bytes)?;

        // The netboot and screenshot sections are always plaintext, so they
        // are skipped (with a warning) for encrypted images
        if encryption == HeaderEncryptionType::None {
            if let Some(assets) = &self.netboot {
                let section = NetbootSection::from_assets(assets)?;
                let (offset, size) = append_section(&mut self.file, &section)?;
                self.primary_header.netboot_offset = Some(offset);
                self.primary_header.netboot_size = Some(size);
            }
            if let Some(png) = self.screenshot.take() {
                let (offset, size) = append_section(&mut self.file, &ScreenshotSection { png })?;
                self.primary_header.screenshot_offset = Some(offset);
                self.primary_header.screenshot_size = Some(size);
            }
        } else if self.netboot.is_some() || self.screenshot.is_some() {
            warn!("netboot data and screenshots cannot be stored in an encrypted image; skipping");
        }

        self.file.seek(SeekFrom::Start(0))?;
        self.primary_header.write(&mut self.file)?;
        self.file.flush()?;
        Ok(())
    }
}

/// Test helpers. Also compiled into the library when the `test-fixtures`
/// feature is enabled so downstream crates (e.g. the registry's integration
/// tests) can build deterministic fixture images.
#[cfg(any(test, feature = "test-fixtures"))]
pub mod test_support {
    use super::*;

    /// Build a synthetic .gb image from a list of raw blocks, written the
    /// same way [`ImageHandle::from_qcow`] writes a real one: duplicate blocks
    /// share a cluster (and thus a nonce), clusters are zstd-compressed, and
    /// headers and clusters are encrypted when a password is given. Used to
    /// deterministically exercise the dedup/nonce code paths without
    /// depending on qemu-img.
    pub fn build_synthetic_image(
        path: &Path,
        blocks: &[Vec<u8>],
        block_size: u32,
        password: Option<&str>,
        netboot: Option<&NetbootAssets>,
    ) -> Result<()> {
        build_synthetic_image_with_screenshot(path, blocks, block_size, password, netboot, None)
    }

    /// [`build_synthetic_image`], plus a screenshot section holding `png`.
    pub fn build_synthetic_image_with_screenshot(
        path: &Path,
        blocks: &[Vec<u8>],
        block_size: u32,
        password: Option<&str>,
        netboot: Option<&NetbootAssets>,
        screenshot: Option<&[u8]>,
    ) -> Result<()> {
        let mut writer = ImageWriter::create(
            path,
            ImageConfig {
                name: "synthetic".to_string(),
                tag: "test".to_string(),
                arch: ImageArch::Amd64,
                metadata: vec![ElementHeader::new("test", "synthetic")],
                password: password.map(str::to_string),
                netboot: netboot.cloned(),
                screenshot: screenshot.map(<[u8]>::to_vec),
            },
            blocks.iter().map(|b| b.len() as u64).sum(),
            block_size,
            u32::try_from(blocks.len())?,
        )?;
        for (i, block) in blocks.iter().enumerate() {
            writer.push(i as u64 * block_size as u64, block.clone())?;
        }
        writer.finish()
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::build_synthetic_image;
    use super::*;
    use tempfile::tempdir;

    /// Regression test for the nonce_table indexing bug: an encrypted image
    /// containing duplicate blocks must round-trip through write() without
    /// panicking or producing incorrect bytes.
    /// A regular file that already exists is replaced, not patched: blocks
    /// the image has no cluster for must not keep what the file held before.
    #[test]
    fn write_replaces_existing_file() -> Result<()> {
        let dir = tempdir()?;
        let img_path = dir.path().join("image.gb");
        let dest_path = dir.path().join("disk.raw");

        let block_size: u32 = 4096;
        let blocks = vec![vec![0xAAu8; block_size as usize]];
        build_synthetic_image(&img_path, &blocks, block_size, None, None)?;
        std::fs::write(&dest_path, vec![0xFFu8; 3 * block_size as usize])?;

        let handle = ImageHandle::open(&img_path)?;
        let manifest = handle.load(None)?;
        manifest.write_from(&img_path, &dest_path, |_, _| {})?;

        assert_eq!(std::fs::read(&dest_path)?, blocks[0]);
        Ok(())
    }

    /// Build an image of a disk of `size` bytes that only has the given 4 KiB
    /// blocks.
    fn build_sparse_image(path: &Path, size: u64, blocks: &[(u64, Vec<u8>)]) -> Result<()> {
        let mut writer = ImageWriter::create(
            path,
            ImageConfig {
                name: "synthetic".to_string(),
                tag: "test".to_string(),
                arch: ImageArch::Amd64,
                metadata: vec![],
                password: None,
                netboot: None,
                screenshot: None,
            },
            size,
            4096,
            blocks.len() as u32,
        )?;
        for (index, block) in blocks {
            writer.push(index * 4096, block.clone())?;
        }
        writer.finish()
    }

    /// A device keeps what it held before, so blocks that the image leaves
    /// out because they're zero have to be cleared there.
    #[test]
    fn write_clears_blocks_without_a_cluster() -> Result<()> {
        let dir = tempdir()?;
        let img_path = dir.path().join("image.gb");
        let dest_path = dir.path().join("disk.raw");
        let blocks = [(1, vec![1u8; 4096]), (3, vec![3u8; 4096])];
        build_sparse_image(&img_path, 5 * 4096 + 1000, &blocks)?;
        let manifest = ImageHandle::open(&img_path)?.load(None)?;

        // The disk is larger than the image
        let mut expected = vec![0u8; 5 * 4096 + 1000];
        expected[4096..2 * 4096].fill(1);
        expected[3 * 4096..4 * 4096].fill(3);
        expected.extend([0xCC; 5000]);

        let write_over = |disk: &[u8]| -> Result<bool> {
            std::fs::write(&dest_path, disk)?;
            let mut fetched = false;
            manifest.write_changed(
                |ranges| {
                    fetched = true;
                    RangeReader::open(&img_path, ranges)
                },
                &mut File::options().read(true).write(true).open(&dest_path)?,
                false,
                |_, _| {},
            )?;
            assert!(std::fs::read(&dest_path)? == expected);
            Ok(fetched)
        };
        assert!(write_over(&vec![0xCC; expected.len()])?);
        // Clearing blocks takes nothing from the image
        let mut disk = expected.clone();
        disk[2 * 4096 + 7] = 1;
        disk[5 * 4096 + 999] = 1;
        assert!(!write_over(&disk)?);
        Ok(())
    }

    /// Images with blocks past the end of the disk are in registries, from
    /// when the VM state of checkpoints was taken for a part of it.
    #[test]
    fn blocks_past_the_disk_are_ignored() -> Result<()> {
        let dir = tempdir()?;
        let img_path = dir.path().join("image.gb");
        let dest_path = dir.path().join("disk.raw");
        let blocks = [
            (0, vec![1u8; 4096]),
            (1, vec![2u8; 4096]),
            (8, vec![0u8; 4096]),
            (9, vec![0u8; 4096]),
        ];
        build_sparse_image(&img_path, 4096 + 1000, &blocks)?;

        let manifest = ImageHandle::open(&img_path)?.load(None)?;
        assert_eq!(manifest.geometry(), (2, 4096));
        manifest.write_from(&img_path, &dest_path, |_, _| {})?;
        assert!(std::fs::read(&dest_path)? == [vec![1; 4096], vec![2; 1000]].concat());
        Ok(())
    }

    /// Reads that span blocks, and ones shorter than a block, return the same
    /// bytes as the disk the image is written to, including the parts that
    /// aren't in the image because they're zero.
    #[test]
    fn disk_reader_reads_any_range() -> Result<()> {
        let dir = tempdir()?;
        let img_path = dir.path().join("image.gb");
        // The second block is zero, the third repeats the first, and the last
        // is cut off by the end of the disk
        let block = |seed: usize, len: usize| -> Vec<u8> {
            (0..len).map(|i| (i * seed % 251) as u8).collect()
        };
        let blocks = [
            (0, block(3, 4096)),
            (2, block(3, 4096)),
            (3, block(5, 4096)),
            (4, block(7, 1000)),
        ];
        build_sparse_image(&img_path, 4 * 4096 + 1000, &blocks)?;

        let mut disk = vec![0; 4 * 4096 + 1000];
        disk[..4096].copy_from_slice(&block(3, 4096));
        disk[2 * 4096..3 * 4096].copy_from_slice(&block(3, 4096));
        disk[3 * 4096..4 * 4096].copy_from_slice(&block(5, 4096));
        disk[4 * 4096..].copy_from_slice(&block(7, 1000));

        let reader = ImageHandle::open(&img_path)?.disk_reader()?;
        assert_eq!(reader.size(), disk.len() as u64);
        // It doesn't need the file's name anymore
        std::fs::remove_file(&img_path)?;
        for start in (0..disk.len()).step_by(500) {
            for len in [1, 512, 4096, 9000, disk.len()] {
                let end = (start + len).min(disk.len());
                let mut buf = vec![0xEE; end - start];
                reader.read_at(start as u64, &mut buf)?;
                assert!(buf == disk[start..end], "{start}..{end}");
            }
        }
        Ok(())
    }

    #[test]
    fn write_encrypted_with_duplicate_clusters() -> Result<()> {
        let dir = tempdir()?;
        let img_path = dir.path().join("image.gb");
        let dest_path = dir.path().join("disk.raw");

        let block_size: u32 = 4096;
        let block_a = vec![0xAAu8; block_size as usize];
        let block_b = vec![0xBBu8; block_size as usize];
        let blocks = vec![block_a.clone(), block_b.clone(), block_a.clone()];

        build_synthetic_image(&img_path, &blocks, block_size, Some("test"), None)?;

        let handle = ImageHandle::open(&img_path)?;
        let manifest = handle.load(Some("test".to_string()))?;
        manifest.write_from(&img_path, &dest_path, |_, _| {})?;

        let mut actual = Vec::new();
        File::open(&dest_path)?.read_to_end(&mut actual)?;

        let mut expected = Vec::new();
        for b in &blocks {
            expected.extend_from_slice(b);
        }
        assert_eq!(
            actual, expected,
            "round-tripped disk image must match input"
        );
        Ok(())
    }

    /// Only the clusters of blocks that differ are fetched: once however many
    /// blocks need them, and neighbors as one range. The last block is short,
    /// and what the disk holds past it doesn't matter.
    #[test]
    fn write_fetches_only_changed_clusters() -> Result<()> {
        let dir = tempdir()?;
        let img_path = dir.path().join("image.gb");
        let dest_path = dir.path().join("disk.raw");
        let mut blocks: Vec<_> = [1u8, 2, 1, 3, 4, 5].map(|byte| vec![byte; 4096]).into();
        blocks.push(vec![6; 1000]);
        build_synthetic_image(&img_path, &blocks, 4096, Some("pw"), None)?;

        let handle = ImageHandle::open(&img_path)?;
        let manifest = handle.load(Some("pw".to_string()))?;
        let (_, end) = manifest.cluster_region;
        let offset = |block: usize| manifest.digest_table.digest_table[block].cluster_offset;

        // Write over a disk whose given blocks differ from the image, and
        // return the ranges that were fetched and the blocks written
        let write_over = |changed: &[usize]| -> Result<(Vec<Range<u64>>, Vec<usize>)> {
            let mut disk = blocks.concat();
            for block in changed {
                disk[block * 4096 + 10] ^= 0xFF;
            }
            disk.extend([0xCC; 5000]);
            std::fs::write(&dest_path, &disk)?;

            let mut fetched = vec![];
            let written = std::cell::RefCell::new(vec![]);
            manifest.write_changed(
                |ranges| {
                    fetched = ranges.clone();
                    RangeReader::open(&img_path, ranges)
                },
                &mut File::options().read(true).write(true).open(&dest_path)?,
                false,
                |block, event| {
                    if event == Some(true) {
                        written.borrow_mut().push(block);
                    }
                },
            )?;
            let mut expected = blocks.concat();
            expected.extend([0xCC; 5000]);
            assert_eq!(std::fs::read(&dest_path)?, expected);
            Ok((fetched, written.into_inner()))
        };

        assert_eq!(write_over(&[])?, (vec![], vec![]));
        assert_eq!(write_over(&[2])?, (vec![offset(0)..offset(1)], vec![2]));
        assert_eq!(
            write_over(&[0, 2, 4, 5])?,
            (
                vec![offset(0)..offset(1), offset(4)..offset(6)],
                vec![0, 2, 4, 5]
            )
        );
        assert_eq!(write_over(&[6])?, (vec![offset(6)..end], vec![6]));
        assert_eq!(
            write_over(&[0, 1, 2, 3, 4, 5, 6])?,
            (vec![offset(0)..end], vec![0, 2, 1, 3, 4, 5, 6])
        );
        Ok(())
    }

    /// write() must fail cleanly on a bogus oversized cluster size (the cap
    /// protects against allocation DoS from a malicious server), and on
    /// clusters that aren't the ones in the digest table.
    #[test]
    fn write_rejects_bad_clusters() -> Result<()> {
        let dir = tempdir()?;
        let img_path = dir.path().join("image.gb");
        build_synthetic_image(&img_path, &[vec![0x33u8; 4096]], 4096, None, None)?;
        let handle = ImageHandle::open(&img_path)?;
        let manifest = handle.load(None)?;

        let dest_path = dir.path().join("disk.raw");
        let write = |stream: Vec<u8>| {
            manifest
                .write(|_| Ok(Cursor::new(stream)), &dest_path, |_, _| {})
                .unwrap_err()
                .to_string()
        };

        // A cluster that announces 1 GiB, way above the 4 * block_size cap
        let mut oversized = (1024u32 * 1024 * 1024).to_be_bytes().to_vec();
        oversized.extend([0u8; 8]);
        let error = write(oversized);
        assert!(error.contains("exceeds"), "{error}");

        // A valid cluster of some other image, which must not be written
        let data = zstd::encode_all(Cursor::new(vec![0x44u8; 4096]), 0)?;
        let mut other = (data.len() as u32).to_be_bytes().to_vec();
        other.extend(data);
        let error = write(other);
        assert!(error.contains("doesn't match its digest"), "{error}");
        assert_eq!(std::fs::read(&dest_path)?, vec![0u8; 4096]);
        Ok(())
    }

    #[test]
    fn image_ref_parse_bare_name() {
        let r = ImageRef::parse("archlinux").unwrap();
        assert_eq!(r.host, None);
        assert_eq!(r.name, "archlinux");
        assert_eq!(r.tag, None);
        assert_eq!(r.to_string(), "archlinux");
    }

    #[test]
    fn image_ref_parse_name_tag() {
        let r = ImageRef::parse("archlinux:v1").unwrap();
        assert_eq!(r.host, None);
        assert_eq!(r.name, "archlinux");
        assert_eq!(r.tag.as_deref(), Some("v1"));
        assert_eq!(r.to_string(), "archlinux:v1");
    }

    #[test]
    fn image_ref_parse_host_name() {
        let r = ImageRef::parse("registry.example.com/archlinux").unwrap();
        assert_eq!(r.host.as_deref(), Some("registry.example.com"));
        assert_eq!(r.name, "archlinux");
        assert_eq!(r.tag, None);
        assert_eq!(r.to_string(), "registry.example.com/archlinux");
    }

    #[test]
    fn image_ref_parse_host_name_tag() {
        let r = ImageRef::parse("registry.example.com/archlinux:v1").unwrap();
        assert_eq!(r.host.as_deref(), Some("registry.example.com"));
        assert_eq!(r.name, "archlinux");
        assert_eq!(r.tag.as_deref(), Some("v1"));
        assert_eq!(r.to_string(), "registry.example.com/archlinux:v1");
    }

    #[test]
    fn image_ref_parse_host_port() {
        let r = ImageRef::parse("localhost:8080/archlinux:v1").unwrap();
        assert_eq!(r.host.as_deref(), Some("localhost:8080"));
        assert_eq!(r.name, "archlinux");
        assert_eq!(r.tag.as_deref(), Some("v1"));
    }

    #[test]
    fn image_ref_parse_host_port_no_tag() {
        let r = ImageRef::parse("localhost:8080/archlinux").unwrap();
        assert_eq!(r.host.as_deref(), Some("localhost:8080"));
        assert_eq!(r.name, "archlinux");
        assert_eq!(r.tag, None);
    }

    #[test]
    fn image_ref_parse_scheme_attached_to_host() {
        let r = ImageRef::parse("https://reg.example.com/archlinux:v1").unwrap();
        assert_eq!(r.host.as_deref(), Some("https://reg.example.com"));
        assert_eq!(
            r.host.as_deref().map(host_without_scheme),
            Some("reg.example.com")
        );
        assert_eq!(r.name, "archlinux");
        assert_eq!(r.tag.as_deref(), Some("v1"));
    }

    #[test]
    fn image_ref_parse_scheme_without_host_rejected() {
        assert!(ImageRef::parse("https://archlinux").is_err());
    }

    /// Clients and registries of different versions exchange manifests, so
    /// their layout can't change.
    #[test]
    fn manifest_blob_layout() -> Result<()> {
        let blob = ManifestBlob {
            primary_bytes: b"primary".to_vec(),
            protected_bytes: b"protected".to_vec(),
            directory_bytes: vec![],
            digest_table_bytes: b"digests".to_vec(),
        };
        let bytes = b"GBMF\x01\0\0\0\
            \0\0\0\x07primary\0\0\0\x09protected\0\0\0\0\0\0\0\x07digests";
        assert_eq!(blob.to_bytes()?, bytes);
        assert_eq!(ManifestBlob::from_bytes(bytes)?, blob);

        // Cut short, of another version, and not a manifest at all
        assert!(ManifestBlob::from_bytes(&bytes[..bytes.len() - 1]).is_err());
        let error = ManifestBlob::from_bytes(b"GBMF\x02\0\0\0").unwrap_err();
        assert!(error.to_string().contains("version: 2"), "{error}");
        assert!(ManifestBlob::from_bytes(b"<html></html>").is_err());
        Ok(())
    }

    /// `PrimaryHeader.content_id` (populated during build) must match the
    /// independently-recomputed SHA256 over the cluster region bytes. This
    /// is the invariant the registry server relies on: it can trust the
    /// header without re-hashing every push.
    #[test]
    fn content_id_matches_cluster_region_hash() -> Result<()> {
        let dir = tempdir()?;
        let img_path = dir.path().join("image.gb");
        let block_size: u32 = 4096;
        let blocks = vec![
            vec![0xEEu8; block_size as usize],
            vec![0xFFu8; block_size as usize],
        ];
        build_synthetic_image(&img_path, &blocks, block_size, Some("pw"), None)?;

        let handle = ImageHandle::open(&img_path)?;
        let manifest = handle.load(Some("pw".to_string()))?;
        let (start, end) = manifest.cluster_region;

        let clusters = &std::fs::read(&img_path)?[start as usize..end as usize];
        assert_eq!(
            handle.primary_header.content_id,
            <[u8; 32]>::from(Sha256::digest(clusters)),
            "header.content_id must equal SHA256 over the cluster region"
        );
        Ok(())
    }

    /// verify() must report all blocks as matching after a fresh write.
    #[test]
    fn verify_encrypted_with_duplicate_clusters() -> Result<()> {
        let dir = tempdir()?;
        let img_path = dir.path().join("image.gb");
        let dest_path = dir.path().join("disk.raw");

        let block_size: u32 = 4096;
        let block_a = vec![0xCCu8; block_size as usize];
        let block_b = vec![0xDDu8; block_size as usize];
        let blocks = vec![
            block_a.clone(),
            block_a.clone(),
            block_b.clone(),
            block_a.clone(),
        ];

        build_synthetic_image(&img_path, &blocks, block_size, Some("secret"), None)?;

        let handle = ImageHandle::open(&img_path)?;
        let manifest = handle.load(Some("secret".to_string()))?;
        manifest.write_from(&img_path, &dest_path, |_, _| {})?;

        let all_verified = std::cell::Cell::new(true);
        manifest.verify(&dest_path, |_, ok| {
            if let Some(false) = ok {
                all_verified.set(false);
            }
        })?;
        assert!(
            all_verified.get(),
            "all blocks must verify after a fresh write"
        );
        Ok(())
    }

    /// Unencrypted images must round-trip through open/load(None)/write.
    #[test]
    fn write_unencrypted_round_trip() -> Result<()> {
        let dir = tempdir()?;
        let img_path = dir.path().join("image.gb");
        let dest_path = dir.path().join("disk.raw");

        let block_size: u32 = 4096;
        let block_a = vec![0x44u8; block_size as usize];
        let block_b = vec![0x55u8; block_size as usize];
        let blocks = vec![block_a.clone(), block_b.clone(), block_a.clone()];

        build_synthetic_image(&img_path, &blocks, block_size, None, None)?;

        let handle = ImageHandle::open(&img_path)?;
        assert!(
            handle.directory.is_some(),
            "unencrypted open loads directory"
        );
        let manifest = handle.load(None)?;
        manifest.write_from(&img_path, &dest_path, |_, _| {})?;

        let mut actual = Vec::new();
        File::open(&dest_path)?.read_to_end(&mut actual)?;
        let mut expected = Vec::new();
        for b in &blocks {
            expected.extend_from_slice(b);
        }
        assert_eq!(actual, expected);
        Ok(())
    }

    /// A converted qcow writes back out as the qcow's disk contents, with
    /// its unallocated clusters as zeros.
    #[test]
    fn from_qcow_round_trip() -> Result<()> {
        let dir = tempdir()?;
        let img_path = dir.path().join("image.gb");
        let dest_path = dir.path().join("disk.raw");

        // Clusters 0 and 2 allocated, cluster 1 unallocated
        let qcow = Qcow3::open("test/sparse.qcow2")?;
        let mut expected = Vec::new();
        qcow.reader()?.read_to_end(&mut expected)?;

        ImageHandle::from_qcow(
            ImageConfig {
                name: "sparse".to_string(),
                tag: "test".to_string(),
                arch: ImageArch::Amd64,
                metadata: vec![ElementHeader::new("test", "sparse")],
                password: Some("pw".to_string()),
                netboot: None,
                screenshot: None,
            },
            &qcow,
            &img_path,
            |_, _| Ok(()),
        )?;

        let handle = ImageHandle::open(&img_path)?;
        let manifest = handle.load(Some("pw".to_string()))?;
        assert_eq!(manifest.digest_table.digest_table.len(), 2);
        manifest.write_from(&img_path, &dest_path, |_, _| {})?;

        assert_eq!(std::fs::read(&dest_path)?, expected);
        Ok(())
    }

    #[test]
    fn from_qcow_ends_when_progress_fails() -> Result<()> {
        let dir = tempdir()?;
        let calls = std::cell::Cell::new(0);
        let error = ImageHandle::from_qcow(
            ImageConfig {
                name: "sparse".to_string(),
                tag: "test".to_string(),
                arch: ImageArch::Amd64,
                metadata: vec![ElementHeader::new("test", "sparse")],
                password: None,
                netboot: None,
                screenshot: None,
            },
            &Qcow3::open("test/sparse.qcow2")?,
            dir.path().join("image.gb"),
            |_, _| {
                calls.set(calls.get() + 1);
                bail!("stop")
            },
        )
        .unwrap_err();
        assert_eq!(error.to_string(), "stop");
        assert_eq!(calls.get(), 1);
        Ok(())
    }

    fn sample_netboot() -> NetbootAssets {
        NetbootAssets {
            kernel: b"KERNEL-MARKER-BYTES".repeat(100),
            initrd: b"INITRD-MARKER-BYTES".repeat(200),
            cmdline: "root=UUID=1234 rw quiet".to_string(),
            macs: vec!["52:54:00:*".parse().unwrap()],
        }
    }

    /// A netboot payload written at build time must come back identical
    /// through read_netboot, and must not affect the disk contents.
    #[test]
    fn netboot_section_round_trip() -> Result<()> {
        let dir = tempdir()?;
        let img_path = dir.path().join("image.gb");
        let block_size: u32 = 4096;
        let blocks = vec![vec![0x66u8; block_size as usize]];
        let assets = sample_netboot();

        build_synthetic_image(&img_path, &blocks, block_size, None, Some(&assets))?;

        let handle = ImageHandle::open(&img_path)?;
        assert_eq!(handle.primary_header.version, 5);
        assert!(handle.primary_header.netboot_region().is_some());
        let read_back = handle.read_netboot()?.expect("netboot section present");
        assert_eq!(read_back, assets);

        // Absent for images built without one
        let plain_path = dir.path().join("plain.gb");
        build_synthetic_image(&plain_path, &blocks, block_size, None, None)?;
        let plain = ImageHandle::open(&plain_path)?;
        assert!(plain.primary_header.netboot_region().is_none());
        assert!(plain.read_netboot()?.is_none());
        Ok(())
    }

    /// A screenshot written at build time must come back identical, beside
    /// a netboot section, and leave the disk contents alone.
    #[test]
    fn screenshot_section_round_trip() -> Result<()> {
        use super::test_support::build_synthetic_image_with_screenshot;

        let dir = tempdir()?;
        let img_path = dir.path().join("image.gb");
        let dest_path = dir.path().join("disk.raw");
        let block_size: u32 = 4096;
        let blocks = vec![vec![0x68u8; block_size as usize]];
        let png = b"\x89PNG-MARKER-BYTES".repeat(50);
        let assets = sample_netboot();

        build_synthetic_image_with_screenshot(
            &img_path,
            &blocks,
            block_size,
            None,
            Some(&assets),
            Some(&png),
        )?;

        let handle = ImageHandle::open(&img_path)?;
        assert!(handle.primary_header.screenshot_region().is_some());
        assert_eq!(handle.read_screenshot()?, Some(png));
        assert_eq!(handle.read_netboot()?, Some(assets));

        let manifest = handle.load(None)?;
        manifest.write_from(&img_path, &dest_path, |_, _| {})?;
        assert_eq!(std::fs::read(&dest_path)?, blocks[0]);

        // Absent for images built without one, and for encrypted images
        let plain_path = dir.path().join("plain.gb");
        build_synthetic_image(&plain_path, &blocks, block_size, None, None)?;
        assert!(ImageHandle::open(&plain_path)?.read_screenshot()?.is_none());

        let encrypted_path = dir.path().join("encrypted.gb");
        build_synthetic_image_with_screenshot(
            &encrypted_path,
            &blocks,
            block_size,
            Some("secret"),
            None,
            Some(b"png"),
        )?;
        assert!(
            ImageHandle::open(&encrypted_path)?
                .read_screenshot()?
                .is_none()
        );
        Ok(())
    }

    /// v2 headers (no netboot fields) must round-trip byte-identically —
    /// the whole codebase computes offsets by re-serialising the header,
    /// so a parsed v2 header must not grow v3 fields on write.
    #[test]
    fn v2_primary_header_round_trips_byte_identically() -> Result<()> {
        let header = PrimaryHeader {
            version: 2,
            size: 8192,
            timestamp: 0,
            encryption_type: HeaderEncryptionType::None,
            elements: vec![],
            arch: ImageArch::Amd64,
            name: b"a".to_vec(),
            tag: b"b".to_vec(),
            content_id: [0u8; 32],
            directory_nonce: [0u8; 12],
            directory_offset: 0,
            directory_size: 0,
            netboot_offset: None,
            netboot_size: None,
            screenshot_offset: None,
            screenshot_size: None,
            netboot_macs: None,
        };
        let mut v2_bytes = Cursor::new(Vec::new());
        header.write(&mut v2_bytes)?;
        let v2_bytes = v2_bytes.into_inner();

        let parsed: PrimaryHeader = Cursor::new(&v2_bytes).read_be()?;
        assert_eq!(parsed.version, 2);
        assert_eq!(parsed.netboot_offset, None);
        assert_eq!(parsed.netboot_region(), None);

        let mut reserialized = Cursor::new(Vec::new());
        parsed.write(&mut reserialized)?;
        assert_eq!(reserialized.into_inner(), v2_bytes);

        // And a v3 header is exactly 16 bytes longer
        let mut v3 = header;
        v3.version = 3;
        v3.netboot_offset = Some(0);
        v3.netboot_size = Some(0);
        let mut v3_bytes = Cursor::new(Vec::new());
        v3.write(&mut v3_bytes)?;
        let v3_bytes = v3_bytes.into_inner();
        assert_eq!(v3_bytes.len(), v2_bytes.len() + 16);

        // A v3 header doesn't grow v4 fields either
        let parsed: PrimaryHeader = Cursor::new(&v3_bytes).read_be()?;
        assert_eq!(parsed.screenshot_offset, None);
        assert_eq!(parsed.screenshot_region(), None);

        // And a v4 header is another 16 bytes longer
        let mut v4 = v3;
        v4.version = 4;
        v4.screenshot_offset = Some(0);
        v4.screenshot_size = Some(0);
        let mut v4_bytes = Cursor::new(Vec::new());
        v4.write(&mut v4_bytes)?;
        let v4_bytes = v4_bytes.into_inner();
        assert_eq!(v4_bytes.len(), v3_bytes.len() + 16);

        // Nor does a v4 header grow v5 fields
        let parsed: PrimaryHeader = Cursor::new(&v4_bytes).read_be()?;
        assert_eq!(parsed.netboot_macs, None);
        assert!(parsed.netboot_macs().is_empty());
        Ok(())
    }
}
