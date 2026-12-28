use crate::builder::session::BuildSession;
use anyhow::{Context, Result, bail};
use bzip2::bufread::MultiBzDecoder;
use flate2::bufread::{DeflateDecoder, MultiGzDecoder};
use sha1::{Digest, Sha1};
use sha2::{Sha256, Sha512};
use std::{
    fs::File,
    io::{BufRead, BufReader, Read, Write},
    path::{Path, PathBuf},
    sync::Arc,
};
use tracing::{debug, info};

/// Some mirrors (e.g. CentOS') refuse requests that don't say what sent them.
const USER_AGENT: &str = concat!("goldboot-registry/", env!("CARGO_PKG_VERSION"));

/// Request a file from a mirror, failing unless it answers with the file.
pub fn http_get(url: &str) -> Result<reqwest::blocking::Response> {
    let response = reqwest::blocking::Client::builder()
        .user_agent(USER_AGENT)
        .build()?
        .get(url)
        .send()?;
    if !response.status().is_success() {
        bail!("Failed to download {url}: {}", response.status());
    }
    Ok(response)
}

/// Adapts any [`sha2::Digest`] implementor to [`std::io::Write`] so a file
/// can be hashed with [`std::io::copy`]. sha2 0.11 dropped the `Write` impl.
struct DigestWriter<D: sha2::Digest>(D);

impl<D: sha2::Digest> Write for DigestWriter<D> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.update(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// The hex digest of everything `reader` returns.
fn digest<D: sha2::Digest>(reader: &mut dyn Read) -> std::io::Result<String> {
    let mut hasher = DigestWriter(D::new());
    std::io::copy(reader, &mut hasher)?;
    Ok(hex::encode(hasher.0.finalize()))
}

/// The checksum of install media as configs have it: `<algorithm>:<hex digest>`.
pub(crate) struct Checksum<'a> {
    digest: fn(&mut dyn Read) -> std::io::Result<String>,
    expected: &'a str,
}

impl<'a> Checksum<'a> {
    /// Returns nothing for `none`, which turns the check off.
    pub(crate) fn parse(checksum: &'a str) -> Result<Option<Self>> {
        if checksum == "none" {
            return Ok(None);
        }
        let (algorithm, expected) = checksum.split_once(':').with_context(|| {
            format!("Invalid checksum '{checksum}': it should look like sha256:<hash>")
        })?;
        let digest = match algorithm.to_ascii_lowercase().as_str() {
            "sha1" => digest::<Sha1>,
            "sha256" => digest::<Sha256>,
            "sha512" => digest::<Sha512>,
            _ => bail!("Unsupported checksum algorithm '{algorithm}': use sha1, sha256 or sha512"),
        };
        Ok(Some(Self { digest, expected }))
    }

    /// Whether this is the checksum of everything `reader` returns.
    pub(crate) fn matches(&self, reader: &mut dyn Read) -> Result<bool> {
        info!("Computing checksum");
        let computed = (self.digest)(reader)?;
        debug!(computed, expected = self.expected, "Computed checksum");
        Ok(computed.eq_ignore_ascii_case(self.expected))
    }
}

/// Fails reads once the build has been aborted, because going through a whole
/// ISO can take minutes.
struct Abortable<'a, R> {
    reader: R,
    session: &'a BuildSession,
}

impl<R: Read> Read for Abortable<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.session
            .check_aborted()
            .map_err(std::io::Error::other)?;
        self.reader.read(buf)
    }
}

/// How install media is compressed.
enum Compression {
    Bzip2,
    Gzip,
    Zip,
}

/// The contents of the first file in a zip archive, for install media that's
/// published as an archive of one file (e.g. ReactOS'). Its checksum, at the
/// end of the archive, isn't checked: the archive's own was.
fn first_zip_entry<'a>(archive: &'a mut impl BufRead) -> Result<Box<dyn Read + 'a>> {
    // The local file header: 30 bytes, then the file's name and extra field
    let mut header = [0u8; 30];
    archive.read_exact(&mut header)?;
    let field = |at: usize| u16::from_le_bytes([header[at], header[at + 1]]);
    let size = |at: usize| {
        u64::from(u32::from_le_bytes([
            header[at],
            header[at + 1],
            header[at + 2],
            header[at + 3],
        ]))
    };
    if &header[..4] != b"PK\x03\x04" {
        bail!("Not a zip archive");
    }
    if field(6) & 1 != 0 {
        bail!("The zip archive is encrypted");
    }
    std::io::copy(
        &mut archive
            .by_ref()
            .take(u64::from(field(26)) + u64::from(field(28))),
        &mut std::io::sink(),
    )?;
    match field(8) {
        // The stream says where it ends
        8 => Ok(Box::new(DeflateDecoder::new(archive))),
        // Stored: only as long as the header says, which it doesn't for a
        // file bigger than 4 GiB or one whose size is written after it
        0 if field(6) & 8 == 0 && size(18) != u64::from(u32::MAX) => {
            Ok(Box::new(archive.take(size(18))))
        }
        method => bail!("Unsupported compression in the zip archive (method {method})"),
    }
}

/// Simple cache for source installation media like ISOs.
pub struct SourceCache {
    /// Cache location on disk
    directory: PathBuf,
    /// The build the media is for
    session: Arc<BuildSession>,
}

impl SourceCache {
    /// Open the source cache in the given directory, creating it if needed.
    pub fn open(directory: PathBuf, session: Arc<BuildSession>) -> Result<Self> {
        std::fs::create_dir_all(&directory)?;
        Ok(Self { directory, session })
    }

    fn abortable<R: Read>(&self, reader: R) -> Abortable<'_, R> {
        Abortable {
            reader,
            session: &self.session,
        }
    }

    /// Whether a file has the given checksum, if there's one to check.
    fn verify(&self, path: &Path, checksum: Option<&Checksum>) -> Result<bool> {
        match checksum {
            Some(checksum) => checksum.matches(&mut self.abortable(File::open(path)?)),
            None => Ok(true),
        }
    }

    pub fn get(&self, url: String, checksum: Option<String>) -> Result<String> {
        // A checksum that can't be checked is no reason to download anything,
        // or to give up a cached file
        let checksum = match &checksum {
            Some(checksum) => Checksum::parse(checksum)?,
            None => None,
        };

        // Local media (e.g. an ISO that can't be downloaded) is used in place
        if let Ok(parsed) = url::Url::parse(&url) {
            if parsed.scheme() == "file" {
                let path = parsed
                    .to_file_path()
                    .map_err(|_| anyhow::anyhow!("Invalid file URL: {url}"))?;
                if !path.is_file() {
                    bail!("Install media not found at {}", path.display());
                }
                if !self.verify(&path, checksum.as_ref())? {
                    bail!("{url}: Hash mismatch");
                }
                return Ok(path.to_string_lossy().to_string());
            }
        }

        let id = hex::encode(Sha1::new().chain_update(&url).finalize());
        let path = self.directory.join(id);

        // Delete file if the checksum doesn't match
        if path.is_file() && !self.verify(&path, checksum.as_ref())? {
            info!("Deleting corrupt cached file");
            std::fs::remove_file(&path)?;
        }

        if !path.is_file() {
            // Check for local URL
            if !url.starts_with("http") && Path::new(&url).is_file() {
                return Ok(url);
            }

            // Try to download it
            let rs = http_get(&url)?;

            // Into a file of its own until it's complete and verified, so an
            // interrupted download (or another build downloading the same
            // media) never leaves a partial file where the cache looks
            let mut file = tempfile::NamedTempFile::new_in(&self.directory)?;
            info!(url, "Downloading install media");
            let bytes = std::io::copy(&mut self.abortable(rs), &mut file)?;
            info!(bytes, "Saved install media");

            if !self.verify(file.path(), checksum.as_ref())? {
                bail!("{url}: Hash mismatch");
            }
            Self::persist(file, &path)?;
        }

        Ok(path.to_string_lossy().to_string())
    }

    /// The raw contents of a file compressed with bzip2 or gzip, or the first
    /// file of a zip archive, decompressed into the cache the first time. Any
    /// other file is returned as it is.
    pub fn decompress(&self, path: &Path) -> Result<PathBuf> {
        let mut magic = Vec::new();
        File::open(path)?.take(4).read_to_end(&mut magic)?;
        let compression = match magic.as_slice() {
            [b'B', b'Z', b'h', _] => Compression::Bzip2,
            [0x1f, 0x8b, 0x08, _] => Compression::Gzip,
            b"PK\x03\x04" => Compression::Zip,
            _ => return Ok(path.to_path_buf()),
        };

        let id = hex::encode(
            Sha1::new()
                .chain_update(path.to_string_lossy().as_bytes())
                .finalize(),
        );
        let raw = self.directory.join(format!("{id}.raw"));

        // The compressed file may have been replaced since
        let modified = std::fs::metadata(path)?.modified()?;
        if std::fs::metadata(&raw)
            .and_then(|m| m.modified())
            .is_ok_and(|decompressed| decompressed > modified)
        {
            return Ok(raw);
        }

        info!(path = %path.display(), "Decompressing install media");
        let mut file = tempfile::NamedTempFile::new_in(&self.directory)?;
        let mut compressed = BufReader::new(self.abortable(File::open(path)?));
        let bytes = match compression {
            Compression::Bzip2 => std::io::copy(&mut MultiBzDecoder::new(compressed), &mut file)?,
            Compression::Gzip => std::io::copy(&mut MultiGzDecoder::new(compressed), &mut file)?,
            Compression::Zip => std::io::copy(&mut first_zip_entry(&mut compressed)?, &mut file)?,
        };
        info!(bytes, "Decompressed install media");
        Self::persist(file, &raw)?;
        Ok(raw)
    }

    /// Move a finished temporary file to its place in the cache.
    fn persist(file: tempfile::NamedTempFile, path: &Path) -> Result<()> {
        // Temporary files are private, unlike the rest of the cache
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            file.as_file()
                .set_permissions(std::fs::Permissions::from_mode(0o644))?;
        }
        file.persist(path)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_compressed_files_are_decompressed() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let cache = SourceCache::open(dir.path().join("sources"), BuildSession::new(false))?;

        let raw = dir.path().join("disk.img");
        std::fs::write(&raw, b"a disk")?;
        assert_eq!(cache.decompress(&raw)?, raw);

        // Parallel compressors write a stream for each block
        let compressed = dir.path().join("disk.img.bz2");
        let mut content = Vec::new();
        for part in [b"a di", b"sk\0\0"] {
            let mut encoder =
                bzip2::write::BzEncoder::new(Vec::new(), bzip2::Compression::default());
            encoder.write_all(part)?;
            content.extend(encoder.finish()?);
        }
        std::fs::write(&compressed, content)?;
        let decompressed = cache.decompress(&compressed)?;
        assert_eq!(std::fs::read(&decompressed)?, b"a disk\0\0");
        assert_eq!(cache.decompress(&compressed)?, decompressed);

        let compressed = dir.path().join("disk.iso.gz");
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        encoder.write_all(b"an iso")?;
        std::fs::write(&compressed, encoder.finish()?)?;
        let decompressed = cache.decompress(&compressed)?;
        assert_eq!(std::fs::read(&decompressed)?, b"an iso");

        // A zip archive: a local file header, the name, then the file
        // (deflated or stored), and here a second file that's ignored
        for (method, data) in [
            (8u16, {
                let mut encoder =
                    flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::default());
                encoder.write_all(b"zipped iso")?;
                encoder.finish()?
            }),
            (0, b"zipped iso".to_vec()),
        ] {
            let mut archive = b"PK\x03\x04\x14\0\0\0".to_vec();
            archive.extend(method.to_le_bytes());
            archive.extend([0; 8]);
            archive.extend((data.len() as u32).to_le_bytes());
            archive.extend(10u32.to_le_bytes());
            archive.extend(5u16.to_le_bytes());
            archive.extend(0u16.to_le_bytes());
            archive.extend(b"a.iso");
            archive.extend(&data);
            archive.extend(b"PK\x03\x04 another file");
            let compressed = dir.path().join(format!("disk-{method}.zip"));
            std::fs::write(&compressed, archive)?;
            let decompressed = cache.decompress(&compressed)?;
            assert_eq!(std::fs::read(&decompressed)?, b"zipped iso");
        }
        Ok(())
    }

    /// Serve `chunks` pieces of 64 KiB once over HTTP, calling `sent` after
    /// each. Returns the URL.
    fn serve(chunks: usize, sent: impl Fn(usize) + Send + 'static) -> Result<String> {
        let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
        let url = format!("http://{}/disk.iso", listener.local_addr()?);
        std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let _ = stream.read(&mut [0; 4096]);
            let length = chunks * 65536;
            let _ = write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Length: {length}\r\n\r\n"
            );
            for chunk in 1..=chunks {
                if stream.write_all(&[0; 65536]).is_err() {
                    break;
                }
                sent(chunk);
            }
        });
        Ok(url)
    }

    #[test]
    fn aborting_a_build_stops_its_download() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let session = BuildSession::new(false);
        let cache = SourceCache::open(dir.path().to_path_buf(), session.clone())?;

        // The server never sends the last chunk, so only the abort ends this
        let (abort, aborted) = std::sync::mpsc::channel::<()>();
        let url = serve(1000, move |chunk| {
            if chunk == 10 {
                session.abort();
            }
            if chunk == 999 {
                let _ = aborted.recv();
            }
        })?;
        let error = cache.get(url, None).unwrap_err();
        drop(abort);
        assert!(format!("{error:#}").contains("build aborted"), "{error:#}");
        assert_eq!(std::fs::read_dir(dir.path())?.count(), 0);
        Ok(())
    }

    #[test]
    fn cached_media_is_only_deleted_when_it_is_corrupt() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let session = BuildSession::new(false);
        let cache = SourceCache::open(dir.path().to_path_buf(), session.clone())?;
        let sha256 = hex::encode(Sha256::digest([0; 65536]));

        // The server only answers once, so everything after this has to come
        // from the cache
        let url = serve(1, |_| ())?;
        let get = |checksum: &str| cache.get(url.clone(), Some(checksum.to_string()));
        let path = get(&format!("sha256:{sha256}"))?;
        assert_eq!(get(&format!("SHA256:{}", sha256.to_uppercase()))?, path);

        for unusable in [sha256.clone(), format!("md5:{sha256}")] {
            assert!(get(&unusable).is_err());
            assert!(Path::new(&path).is_file(), "{unusable}");
        }

        session.abort();
        assert!(get(&format!("sha256:{sha256}")).is_err());
        assert!(Path::new(&path).is_file());
        Ok(())
    }

    #[test]
    fn corrupt_cached_media_is_deleted() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let cache = SourceCache::open(dir.path().to_path_buf(), BuildSession::new(false))?;
        let url = serve(1, |_| ())?;
        let path = cache.get(url.clone(), None)?;
        std::fs::write(&path, b"corrupt")?;

        // It's downloaded again, which fails here
        let sha256 = hex::encode(Sha256::digest([0; 65536]));
        assert!(cache.get(url, Some(format!("sha256:{sha256}"))).is_err());
        assert!(!Path::new(&path).exists());
        Ok(())
    }
}
