use crate::builder::session::BuildSession;
use anyhow::{Context, Result, bail};
use bzip2::bufread::MultiBzDecoder;
use flate2::bufread::MultiGzDecoder;
use sha1::{Digest, Sha1};
use sha2::{Sha256, Sha512};
use std::{
    fs::File,
    io::{BufReader, Read, Write},
    path::{Path, PathBuf},
    sync::Arc,
};
use tracing::{debug, info};
use zip::ZipArchive;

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

/// Hashes what is written through it to `writer`.
struct DigestWriter<D, W> {
    hasher: D,
    writer: W,
}

impl<D: sha2::Digest, W: Write> Write for DigestWriter<D, W> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let n = self.writer.write(buf)?;
        self.hasher.update(&buf[..n]);
        Ok(n)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.writer.flush()
    }
}

/// Copy everything `reader` returns to `writer`, and return its hex digest.
pub(crate) fn copy_digest<D: sha2::Digest>(
    reader: &mut dyn Read,
    writer: impl Write,
) -> std::io::Result<String> {
    let mut writer = DigestWriter {
        hasher: D::new(),
        writer,
    };
    std::io::copy(reader, &mut writer)?;
    Ok(hex::encode(writer.hasher.finalize()))
}

/// The hex digest of everything `reader` returns.
pub(crate) fn digest<D: sha2::Digest>(reader: &mut dyn Read) -> std::io::Result<String> {
    copy_digest::<D>(reader, std::io::sink())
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

    /// Remove the downloads in a cache that were cut off when the previous
    /// registry process died. Finished files are named by a hash, temporary
    /// ones with a leading dot.
    pub fn remove_interrupted(directory: &Path) -> Result<()> {
        if !directory.exists() {
            return Ok(());
        }
        for entry in std::fs::read_dir(directory)? {
            let entry = entry?;
            if entry.file_name().to_string_lossy().starts_with('.') {
                std::fs::remove_file(entry.path())
                    .with_context(|| format!("remove {}", entry.path().display()))?;
            }
        }
        Ok(())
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
        let compressed = BufReader::new(File::open(path)?);
        let mut archive;
        let contents: Box<dyn Read + '_> = match magic.as_slice() {
            [b'B', b'Z', b'h', _] => Box::new(MultiBzDecoder::new(compressed)),
            [0x1f, 0x8b, 0x08, _] => Box::new(MultiGzDecoder::new(compressed)),
            b"PK\x03\x04" => {
                archive = ZipArchive::new(compressed)?;
                Box::new(archive.by_index(0)?)
            }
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
        let bytes = std::io::copy(&mut self.abortable(contents), &mut file)?;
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
    use zip::{CompressionMethod, ZipWriter, write::SimpleFileOptions};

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

        // Only the first file of a zip archive counts
        for method in [CompressionMethod::Deflated, CompressionMethod::Stored] {
            let compressed = dir.path().join(format!("disk-{method}.zip"));
            let options = SimpleFileOptions::default().compression_method(method);
            let mut archive = ZipWriter::new(File::create(&compressed)?);
            archive.start_file("a.iso", options)?;
            archive.write_all(b"zipped iso")?;
            archive.start_file("README", options)?;
            archive.write_all(b"another file")?;
            archive.finish()?;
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
