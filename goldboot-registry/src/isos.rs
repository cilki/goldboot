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

use crate::builder::sources::{Checksum, copy_digest, digest};
use crate::builds::unix_now;
use crate::storage::{UPLOAD_PREFIX, list_tagged, remove_interrupted_uploads, remove_tagged};
use anyhow::{Context, Result, bail};
use goldboot::registry::protocol::{IsoEntry, IsoRef, validate_iso_segment};
use serde::{Deserialize, Serialize};
use sha2::Sha256;
use std::{
    fs,
    io::{Read, Write},
    path::{Path, PathBuf},
    time::UNIX_EPOCH,
};
use tracing::info;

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

pub struct IsoLibrary {
    /// `<data_dir>/.iso`
    dir: PathBuf,
}

impl IsoLibrary {
    pub fn new(data_dir: &Path) -> Result<Self> {
        let dir = data_dir.join(".iso");
        fs::create_dir_all(&dir).with_context(|| format!("create {}", dir.display()))?;
        for entry in fs::read_dir(&dir)? {
            let entry = entry?;
            if entry.file_type()?.is_dir() {
                remove_interrupted_uploads(&entry.path())?;
            }
        }
        Ok(Self { dir })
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

    /// Every ISO in the library, without hashing any that have no record.
    pub fn list(&self) -> Result<Vec<IsoEntry>> {
        let mut out = Vec::new();
        for (name, tag) in list_tagged(&self.dir, ".iso", |s| validate_iso_segment(s).is_ok())? {
            // It may have been deleted since the directory was read
            if let Some(entry) = self.entry(&IsoRef { name, tag }, false)? {
                out.push(entry);
            }
        }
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
            let sha256 = digest::<Sha256>(&mut fs::File::open(&path)?)?;
            record = Some(save_record(&path, &metadata, sha256, seconds(modified))?);
        }
        Ok(Some(iso_entry(r, &metadata, record)))
    }

    /// Store an ISO by streaming `body` to disk, hashing it on the way.
    /// Unless `replace` is set, an existing ISO with the same name and tag
    /// is left alone and nothing returned.
    pub fn put(&self, r: &IsoRef, mut body: impl Read, replace: bool) -> Result<Option<IsoEntry>> {
        let path = self.path(r)?;
        if !replace && path.exists() {
            return Ok(None);
        }
        let parent = path.parent().unwrap();
        fs::create_dir_all(parent)?;

        let mut tmp = tempfile::Builder::new()
            .prefix(UPLOAD_PREFIX)
            .suffix(".partial")
            .tempfile_in(parent)?;
        let sha256 = copy_digest::<Sha256>(&mut body, &mut tmp)?;
        tmp.as_file().sync_all()?;

        let persisted = if replace {
            tmp.persist(&path)
        } else {
            tmp.persist_noclobber(&path)
        };
        let metadata = match persisted {
            Ok(file) => file.metadata()?,
            // Another upload of the same ISO finished first
            Err(e) if !replace && e.error.kind() == std::io::ErrorKind::AlreadyExists => {
                return Ok(None);
            }
            Err(e) => return Err(e.error.into()),
        };
        let record = save_record(&path, &metadata, sha256, unix_now())?;
        Ok(Some(iso_entry(r, &metadata, Some(record))))
    }

    /// Delete an ISO. Returns false if there was no such ISO.
    pub fn delete(&self, r: &IsoRef) -> Result<bool> {
        let path = self.path(r)?;
        remove_tagged(&path, &[Self::record_path(&path)])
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
                _ => {
                    let checksum = Checksum::parse(checksum)
                        .with_context(|| format!("checksum of ISO {r}"))?;
                    if let Some(checksum) = checksum
                        && !checksum.matches(&mut fs::File::open(&path)?)?
                    {
                        bail!("Hash mismatch for ISO {r}");
                    }
                }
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

fn seconds(nanos: u128) -> u64 {
    (nanos / 1_000_000_000) as u64
}

/// Describe an ISO. One without a record is as old as its file.
fn iso_entry(r: &IsoRef, metadata: &fs::Metadata, record: Option<IsoRecord>) -> IsoEntry {
    let (sha256, timestamp) = match record {
        Some(record) => (Some(record.sha256), record.timestamp),
        None => (None, seconds(modified_nanos(metadata))),
    };
    IsoEntry {
        name: r.name.clone(),
        tag: r.tag.clone(),
        size: metadata.len(),
        sha256,
        timestamp,
    }
}

/// Atomically write the record of the ISO at `iso_path`.
fn save_record(
    iso_path: &Path,
    metadata: &fs::Metadata,
    sha256: String,
    timestamp: u64,
) -> Result<IsoRecord> {
    let record = IsoRecord {
        sha256,
        timestamp,
        size: metadata.len(),
        modified: modified_nanos(metadata),
    };
    let mut tmp = tempfile::Builder::new()
        .prefix(UPLOAD_PREFIX)
        .suffix(".json")
        .tempfile_in(iso_path.parent().unwrap())?;
    tmp.write_all(&serde_json::to_vec(&record)?)?;
    tmp.persist(IsoLibrary::record_path(iso_path))
        .map_err(|e| e.error)?;
    Ok(record)
}

#[cfg(test)]
mod tests {
    use super::*;
    use sha2::Digest;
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

        let put = |media: &[u8], replace| library.put(&r, media, replace).unwrap();
        let entry = put(b"install media", false).unwrap();
        assert_eq!(entry.size, 13);
        assert_eq!(entry.sha256, Some(sha256_hex(b"install media")));
        assert_eq!(
            std::fs::read(library.path(&r).unwrap()).unwrap(),
            b"install media"
        );

        assert_eq!(library.list().unwrap(), vec![entry.clone()]);
        assert_eq!(library.entry(&r, false).unwrap(), Some(entry));

        // Tags aren't replaced unless asked
        assert_eq!(put(b"other", false), None);
        let replaced = put(b"other", true).unwrap();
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
