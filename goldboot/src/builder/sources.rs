use crate::cli::progress::{DigestWriter, ProgressBar};
use anyhow::Result;
use anyhow::anyhow;
use anyhow::bail;
use sha1::{Digest, Sha1};
use sha2::{Sha256, Sha512};
use std::{
    fs::File,
    path::{Path, PathBuf},
};
use tracing::{debug, info};

/// Simple cache for source installation media like ISOs.
pub struct SourceCache {
    /// Cache location on disk
    pub directory: PathBuf,
}

impl SourceCache {
    /// Get the default platform-dependent source cache.
    pub fn open() -> Result<Self> {
        let directory = if cfg!(target_os = "linux") {
            PathBuf::from(format!(
                "/home/{}/.cache/goldboot/sources",
                whoami::username()?
            ))
        } else if cfg!(target_os = "macos") {
            PathBuf::from(format!(
                "/Users/{}/.cache/goldboot/sources",
                whoami::username()?
            ))
        } else if cfg!(target_os = "windows") {
            PathBuf::from(format!(
                "C:/Users/{}/AppData/Local/goldboot/cache/sources",
                whoami::username()?
            ))
        } else {
            bail!("Unsupported platform");
        };

        // Make sure it exists before we return
        std::fs::create_dir_all(&directory)?;
        Ok(Self { directory })
    }

    pub fn get(&self, url: String, checksum: Option<String>) -> Result<String> {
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
            if rs.status().is_success() {
                let length = rs
                    .content_length()
                    .ok_or_else(|| anyhow!("Failed to get content length"))?;
                let mut file = File::create(&path)?;

                info!("Saving install media");
                ProgressBar::Download.copy(&mut rs, &mut file, length)?;
            } else {
                bail!("Failed to download");
            }

            if let Some(checksum) = checksum {
                Self::verify_checksum(path.to_string_lossy().to_string(), checksum.as_str())?;
            }
        }

        Ok(path.to_string_lossy().to_string())
    }

    fn verify_checksum(path: String, checksum: &str) -> Result<()> {
        // "None" shortcut
        if checksum == "none" {
            return Ok(());
        }

        let c: Vec<&str> = checksum.split(":").collect();
        if c.len() != 2 {
            bail!("Invalid checksum: {}", checksum);
        }

        let mut file = File::open(&path)?;
        let len = std::fs::metadata(&path)?.len();

        // Stream the file through a hasher of the requested algorithm.
        fn compute<D: sha2::Digest>(file: &mut File, len: u64) -> Result<String> {
            let mut hasher = DigestWriter(D::new());
            ProgressBar::Hash.copy(file, &mut hasher, len)?;
            Ok(hex::encode(hasher.0.finalize()))
        }

        let hash = match c[0] {
            "sha1" | "SHA1" => {
                info!("Computing SHA1 checksum");
                compute::<Sha1>(&mut file, len)?
            }
            "sha256" | "SHA256" => {
                info!("Computing SHA256 checksum");
                compute::<Sha256>(&mut file, len)?
            }
            "sha512" | "SHA512" => {
                info!("Computing SHA512 checksum");
                compute::<Sha512>(&mut file, len)?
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
