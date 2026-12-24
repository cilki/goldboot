use anyhow::Result;
use anyhow::bail;
use bzip2::bufread::MultiBzDecoder;
use sha1::{Digest, Sha1};
use sha2::{Sha256, Sha512};
use std::{
    fs::File,
    io::{BufReader, Read, Write},
    path::{Path, PathBuf},
};
use tracing::{debug, info};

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

/// Simple cache for source installation media like ISOs.
pub struct SourceCache {
    /// Cache location on disk
    pub directory: PathBuf,
}

impl SourceCache {
    /// Open the source cache in the given directory, creating it if needed.
    pub fn open(directory: PathBuf) -> Result<Self> {
        std::fs::create_dir_all(&directory)?;
        Ok(Self { directory })
    }

    pub fn get(&self, url: String, checksum: Option<String>) -> Result<String> {
        // Local media (e.g. an ISO that can't be downloaded) is used in place
        if let Ok(parsed) = url::Url::parse(&url) {
            if parsed.scheme() == "file" {
                let path = parsed
                    .to_file_path()
                    .map_err(|_| anyhow::anyhow!("Invalid file URL: {url}"))?;
                if !path.is_file() {
                    bail!("Install media not found at {}", path.display());
                }
                if let Some(checksum) = checksum {
                    Self::verify_checksum(path.to_string_lossy().to_string(), &checksum)?;
                }
                return Ok(path.to_string_lossy().to_string());
            }
        }

        let id = hex::encode(Sha1::new().chain_update(&url).finalize());
        let path = self.directory.join(id);

        // Delete file if the checksum doesn't match
        if let Some(checksum) = checksum.clone() {
            if path.is_file()
                && Self::verify_checksum(path.to_string_lossy().to_string(), checksum.as_str())
                    .is_err()
            {
                info!("Deleting corrupt cached file");
                std::fs::remove_file(&path)?;
            }
        }

        if !path.is_file() {
            // Check for local URL
            if !url.starts_with("http") && Path::new(&url).is_file() {
                return Ok(url);
            }

            // Try to download it
            let mut rs = reqwest::blocking::get(&url)?;
            if !rs.status().is_success() {
                bail!("Failed to download {url}: {}", rs.status());
            }

            // Into a file of its own until it's complete and verified, so an
            // interrupted download (or another build downloading the same
            // media) never leaves a partial file where the cache looks
            let mut file = tempfile::NamedTempFile::new_in(&self.directory)?;
            info!(url, "Downloading install media");
            let bytes = std::io::copy(&mut rs, &mut file)?;
            info!(bytes, "Saved install media");

            if let Some(checksum) = checksum {
                Self::verify_checksum(file.path().to_string_lossy().to_string(), &checksum)
                    .map_err(|e| anyhow::anyhow!("{url}: {e}"))?;
            }
            Self::persist(file, &path)?;
        }

        Ok(path.to_string_lossy().to_string())
    }

    /// The raw contents of a file compressed with bzip2, decompressed into the
    /// cache the first time. Any other file is returned as it is.
    pub fn decompress(&self, path: &Path) -> Result<PathBuf> {
        let mut magic = Vec::new();
        File::open(path)?.take(3).read_to_end(&mut magic)?;
        if magic != b"BZh" {
            return Ok(path.to_path_buf());
        }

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
        let bytes = std::io::copy(
            &mut MultiBzDecoder::new(BufReader::new(File::open(path)?)),
            &mut file,
        )?;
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

    pub(crate) fn verify_checksum(path: String, checksum: &str) -> Result<()> {
        // "None" shortcut
        if checksum == "none" {
            return Ok(());
        }

        let c: Vec<&str> = checksum.split(":").collect();
        if c.len() != 2 {
            bail!("Invalid checksum: {}", checksum);
        }

        let mut file = File::open(&path)?;

        let hash = match c[0] {
            "sha1" | "SHA1" => {
                info!("Computing SHA1 checksum");
                let mut hasher = DigestWriter(Sha1::new());
                std::io::copy(&mut file, &mut hasher)?;
                hex::encode(hasher.0.finalize())
            }
            "sha256" | "SHA256" => {
                info!("Computing SHA256 checksum");
                let mut hasher = DigestWriter(Sha256::new());
                std::io::copy(&mut file, &mut hasher)?;
                hex::encode(hasher.0.finalize())
            }
            "sha512" | "SHA512" => {
                info!("Computing SHA512 checksum");
                let mut hasher = DigestWriter(Sha512::new());
                std::io::copy(&mut file, &mut hasher)?;
                hex::encode(hasher.0.finalize())
            }
            _ => bail!("Unsupported hash"),
        };

        debug!("Computed: {}", &hash);
        debug!("Expected: {}", &c[1]);

        if hash != c[1] {
            bail!("Hash mismatch");
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_bzip2_files_are_decompressed() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let cache = SourceCache::open(dir.path().join("sources"))?;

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
        Ok(())
    }
}
