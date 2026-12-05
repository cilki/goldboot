//! The ISO library: install media that can't easily be downloaded from the
//! internet, stored in the registry so `goldboot.ron` files can reference it
//! as `registry:<name>:<tag>`.
//!
//! Layout: `<data_dir>/.iso/<name>/<tag>.iso`, each next to a
//! `<tag>.iso.json` that records its SHA256. ISOs copied into the directory
//! by hand have no such record until the first time their hash is needed.
//! A record is only trusted while the ISO's size and modification time
//! match the ones it was made for, so replacing an ISO by hand can't leave a
//! stale hash behind.

use crate::builder::sources::SourceCache;
use crate::builds::unix_now;
use anyhow::{Context, Result, bail};
use goldboot::registry::protocol::{IsoEntry, IsoRef, validate_iso_segment};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::{Read, Write},
    path::{Path, PathBuf},
    time::UNIX_EPOCH,
};
use tracing::info;

/// Prefix of the temporary files uploads are written to.
const UPLOAD_PREFIX: &str = ".upload-";

/// What `<tag>.iso.json` holds.
#[derive(Serialize, Deserialize, Debug, Clone)]
struct IsoRecord {
    sha256: String,
    /// When the ISO was added (Unix seconds)
    timestamp: u64,
    /// Size of the ISO the hash was computed for
    size: u64,
    /// Modification time of the ISO the hash was computed for (Unix
    /// nanoseconds)
    modified: u128,
}

/// Why an ISO couldn't be stored.
#[derive(Debug)]
pub enum PutError {
    /// The library already has an ISO with that name and tag.
    Exists,
    Failed(anyhow::Error),
}

impl From<anyhow::Error> for PutError {
    fn from(e: anyhow::Error) -> Self {
        PutError::Failed(e)
    }
}

impl From<std::io::Error> for PutError {
    fn from(e: std::io::Error) -> Self {
        PutError::Failed(e.into())
    }
}

pub struct IsoLibrary {
    /// `<data_dir>/.iso`
    dir: PathBuf,
}

impl IsoLibrary {
    pub fn new(data_dir: &Path) -> Result<Self> {
        let dir = data_dir.join(".iso");
        fs::create_dir_all(&dir).with_context(|| format!("create {}", dir.display()))?;
        let library = Self { dir };

        // Uploads that were cut off when the previous registry process died
        for name_dir in library.name_dirs()? {
            for entry in fs::read_dir(&name_dir)? {
                let entry = entry?;
                if entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with(UPLOAD_PREFIX)
                {
                    let _ = fs::remove_file(entry.path());
                }
            }
        }
        Ok(library)
    }

    /// The path of an ISO, whether or not it exists.
    pub fn path(&self, r: &IsoRef) -> Result<PathBuf> {
        validate_iso_segment(&r.name).context("invalid ISO name")?;
        validate_iso_segment(&r.tag).context("invalid ISO tag")?;
        Ok(self.dir.join(&r.name).join(format!("{}.iso", r.tag)))
    }

    fn record_path(iso_path: &Path) -> PathBuf {
        iso_path.with_extension("iso.json")
    }

    fn name_dirs(&self) -> Result<Vec<PathBuf>> {
        let mut dirs = Vec::new();
        for entry in fs::read_dir(&self.dir)? {
            let entry = entry?;
            let name = entry.file_name();
            if entry.file_type()?.is_dir()
                && name
                    .to_str()
                    .is_some_and(|n| validate_iso_segment(n).is_ok())
            {
                dirs.push(entry.path());
            }
        }
        Ok(dirs)
    }

    /// Every ISO in the library, without hashing any that have no record.
    pub fn list(&self) -> Result<Vec<IsoEntry>> {
        let mut out = Vec::new();
        for name_dir in self.name_dirs()? {
            let name = name_dir.file_name().unwrap().to_string_lossy().to_string();
            for entry in fs::read_dir(&name_dir)? {
                let entry = entry?;
                let file_name = entry.file_name();
                let Some(tag) = file_name.to_str().and_then(|f| f.strip_suffix(".iso")) else {
                    continue;
                };
                if !entry.file_type()?.is_file() || validate_iso_segment(tag).is_err() {
                    continue;
                }
                let r = IsoRef {
                    name: name.clone(),
                    tag: tag.to_string(),
                };
                // It may have been deleted since the directory was read
                if let Some(entry) = self.entry(&r, false)? {
                    out.push(entry);
                }
            }
        }
        out.sort_by(|a, b| (&a.name, &a.tag).cmp(&(&b.name, &b.tag)));
        Ok(out)
    }

    /// Look up an ISO. With `hash`, an ISO without a valid record is hashed
    /// (which takes a while for a big one) and the record is saved.
    pub fn entry(&self, r: &IsoRef, hash: bool) -> Result<Option<IsoEntry>> {
        let path = self.path(r)?;
        let metadata = match fs::metadata(&path) {
            Ok(m) if m.is_file() => m,
            Ok(_) => return Ok(None),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        let modified = modified_nanos(&metadata);

        let mut record = fs::read(Self::record_path(&path))
            .ok()
            .and_then(|bytes| serde_json::from_slice::<IsoRecord>(&bytes).ok())
            .filter(|record| record.size == metadata.len() && record.modified == modified);

        if record.is_none() && hash {
            info!(iso = %r, "Computing SHA256 of ISO");
            let sha256 = sha256_of(fs::File::open(&path)?)?;
            let new = IsoRecord {
                sha256,
                timestamp: (modified / 1_000_000_000) as u64,
                size: metadata.len(),
                modified,
            };
            write_record(&path, &new)?;
            record = Some(new);
        }

        Ok(Some(IsoEntry {
            name: r.name.clone(),
            tag: r.tag.clone(),
            size: metadata.len(),
            sha256: record.as_ref().map(|r| r.sha256.clone()),
            timestamp: record
                .map(|r| r.timestamp)
                .unwrap_or((modified / 1_000_000_000) as u64),
        }))
    }

    /// Store an ISO by streaming `body` to disk, hashing it on the way.
    /// Unless `replace` is set, an existing ISO with the same name and tag
    /// is left alone and [`PutError::Exists`] returned.
    pub fn put(
        &self,
        r: &IsoRef,
        mut body: impl Read,
        replace: bool,
    ) -> Result<IsoEntry, PutError> {
        let path = self.path(r)?;
        if !replace && path.exists() {
            return Err(PutError::Exists);
        }
        let parent = path.parent().unwrap();
        fs::create_dir_all(parent)?;

        let mut tmp = tempfile::Builder::new()
            .prefix(UPLOAD_PREFIX)
            .suffix(".partial")
            .tempfile_in(parent)?;
        let mut hasher = Sha256::new();
        let mut buf = vec![0u8; 1024 * 1024];
        loop {
            let n = body.read(&mut buf)?;
            if n == 0 {
                break;
            }
            hasher.update(&buf[..n]);
            tmp.write_all(&buf[..n])?;
        }
        tmp.as_file().sync_all()?;

        let file = if replace {
            tmp.persist(&path)
                .map_err(|e| PutError::Failed(e.error.into()))?
        } else {
            // Another upload of the same ISO may have finished first
            tmp.persist_noclobber(&path).map_err(|e| {
                if e.error.kind() == std::io::ErrorKind::AlreadyExists {
                    PutError::Exists
                } else {
                    PutError::Failed(e.error.into())
                }
            })?
        };
        let metadata = file.metadata()?;
        let record = IsoRecord {
            sha256: hex::encode(hasher.finalize()),
            timestamp: unix_now(),
            size: metadata.len(),
            modified: modified_nanos(&metadata),
        };
        write_record(&path, &record)?;

        Ok(IsoEntry {
            name: r.name.clone(),
            tag: r.tag.clone(),
            size: record.size,
            sha256: Some(record.sha256),
            timestamp: record.timestamp,
        })
    }

    /// Delete an ISO. Returns false if there was no such ISO.
    pub fn delete(&self, r: &IsoRef) -> Result<bool> {
        let path = self.path(r)?;
        match fs::remove_file(&path) {
            Ok(()) => {
                let _ = fs::remove_file(Self::record_path(&path));
                // Drop the name directory once its last tag is gone
                if let Some(parent) = path.parent() {
                    let _ = fs::remove_dir(parent);
                }
                Ok(true)
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e.into()),
        }
    }

    /// The path of an ISO a build uses, after checking it against the
    /// checksum given in the config, if any.
    pub fn resolve(&self, r: &IsoRef, checksum: Option<&str>) -> Result<PathBuf> {
        let path = self.path(r)?;
        if !path.is_file() {
            bail!(
                "no ISO {r} in the registry's library; upload it with `goldboot iso push <file> {r}`"
            );
        }

        match checksum {
            None | Some("none") => {}
            Some(checksum) => match checksum.split_once(':') {
                // The hash in the record saves reading the whole ISO again
                Some((algorithm, expected)) if algorithm.eq_ignore_ascii_case("sha256") => {
                    let actual = self
                        .entry(r, true)?
                        .and_then(|e| e.sha256)
                        .ok_or_else(|| anyhow::anyhow!("ISO {r} disappeared"))?;
                    if !actual.eq_ignore_ascii_case(expected) {
                        bail!("Hash mismatch for ISO {r}: expected {expected}, found {actual}");
                    }
                }
                _ => SourceCache::verify_checksum(path.to_string_lossy().to_string(), checksum)
                    .with_context(|| format!("checksum of ISO {r}"))?,
            },
        }
        Ok(path)
    }
}

fn modified_nanos(metadata: &fs::Metadata) -> u128 {
    metadata
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
        .unwrap_or(0)
}

fn sha256_of(mut reader: impl Read) -> Result<String> {
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 1024 * 1024];
    loop {
        let n = reader.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex::encode(hasher.finalize()))
}

/// Atomically write the record of the ISO at `iso_path`.
fn write_record(iso_path: &Path, record: &IsoRecord) -> Result<()> {
    let parent = iso_path.parent().unwrap();
    let mut tmp = tempfile::Builder::new()
        .prefix(UPLOAD_PREFIX)
        .suffix(".json")
        .tempfile_in(parent)?;
    tmp.write_all(&serde_json::to_vec(record)?)?;
    tmp.persist(IsoLibrary::record_path(iso_path))
        .map_err(|e| e.error)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn iso(name: &str, tag: &str) -> IsoRef {
        IsoRef::new(name, tag).unwrap()
    }

    fn sha256_hex(bytes: &[u8]) -> String {
        hex::encode(Sha256::digest(bytes))
    }

    #[test]
    fn paths_reject_traversal_and_dots() {
        let dir = tempdir().unwrap();
        let library = IsoLibrary::new(dir.path()).unwrap();
        for (name, tag) in [
            ("..", "x"),
            ("x", ".."),
            ("a/b", "x"),
            (".x", "y"),
            ("x", ".y"),
        ] {
            let r = IsoRef {
                name: name.into(),
                tag: tag.into(),
            };
            assert!(library.path(&r).is_err(), "{name}:{tag}");
        }
        assert_eq!(
            library.path(&iso("win", "11")).unwrap(),
            dir.path().join(".iso/win/11.iso")
        );
    }

    #[test]
    fn put_list_and_delete() {
        let dir = tempdir().unwrap();
        let library = IsoLibrary::new(dir.path()).unwrap();
        let r = iso("win", "11");

        let entry = library.put(&r, b"install media".as_slice(), false).unwrap();
        assert_eq!(entry.size, 13);
        assert_eq!(entry.sha256, Some(sha256_hex(b"install media")));
        assert_eq!(
            std::fs::read(library.path(&r).unwrap()).unwrap(),
            b"install media"
        );

        assert_eq!(library.list().unwrap(), vec![entry.clone()]);
        assert_eq!(library.entry(&r, false).unwrap(), Some(entry));

        // Tags aren't replaced unless asked
        assert!(matches!(
            library.put(&r, b"other".as_slice(), false),
            Err(PutError::Exists)
        ));
        let replaced = library.put(&r, b"other".as_slice(), true).unwrap();
        assert_eq!(replaced.sha256, Some(sha256_hex(b"other")));
        assert_eq!(library.list().unwrap(), vec![replaced]);

        assert!(library.delete(&r).unwrap());
        assert!(!library.delete(&r).unwrap());
        assert!(library.list().unwrap().is_empty());
        assert!(!dir.path().join(".iso/win").exists());
    }

    #[test]
    fn isos_copied_by_hand_are_hashed_when_needed() {
        let dir = tempdir().unwrap();
        let library = IsoLibrary::new(dir.path()).unwrap();
        let r = iso("win", "11");
        let path = library.path(&r).unwrap();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, b"by hand").unwrap();
        // Neither stray files nor bad names are listed
        std::fs::write(path.with_file_name("notes.txt"), b"").unwrap();
        std::fs::write(path.with_file_name(".x.iso"), b"").unwrap();

        let listed = library.list().unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].sha256, None);

        let hashed = library.entry(&r, true).unwrap().unwrap();
        assert_eq!(hashed.sha256, Some(sha256_hex(b"by hand")));
        assert_eq!(library.list().unwrap()[0].sha256, hashed.sha256);

        // Replacing the file by hand invalidates the record
        std::fs::write(&path, b"replaced by hand").unwrap();
        assert_eq!(library.entry(&r, false).unwrap().unwrap().sha256, None);
    }

    #[test]
    fn interrupted_uploads_are_neither_listed_nor_kept() {
        let dir = tempdir().unwrap();
        let library = IsoLibrary::new(dir.path()).unwrap();
        let name_dir = dir.path().join(".iso/win");
        std::fs::create_dir_all(&name_dir).unwrap();
        let partial = name_dir.join(".upload-abc.partial");
        std::fs::write(&partial, b"half").unwrap();
        assert!(library.list().unwrap().is_empty());

        IsoLibrary::new(dir.path()).unwrap();
        assert!(!partial.exists());
    }

    #[test]
    fn builds_resolve_isos_and_check_their_checksums() {
        let dir = tempdir().unwrap();
        let library = IsoLibrary::new(dir.path()).unwrap();
        let r = iso("win", "11");

        let error = library.resolve(&r, None).unwrap_err().to_string();
        assert!(error.contains("goldboot iso push"), "{error}");

        library.put(&r, b"media".as_slice(), false).unwrap();
        let path = library.path(&r).unwrap();
        assert_eq!(library.resolve(&r, None).unwrap(), path);
        assert_eq!(library.resolve(&r, Some("none")).unwrap(), path);
        let sha256 = sha256_hex(b"media");
        assert_eq!(
            library
                .resolve(&r, Some(&format!("sha256:{}", sha256.to_uppercase())))
                .unwrap(),
            path
        );
        assert!(library.resolve(&r, Some("sha256:00")).is_err());

        let sha1 = hex::encode(sha1::Sha1::digest(b"media"));
        assert!(library.resolve(&r, Some(&format!("sha1:{sha1}"))).is_ok());
        assert!(library.resolve(&r, Some("sha1:00")).is_err());
    }
}
