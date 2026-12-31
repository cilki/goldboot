//! On-disk layout for hosted images: `<data_dir>/<name>/<tag>.gb`.
//!
//! Name and tag strings come from URL path parameters, so they are
//! validated against a strict allow-list before being concatenated into a
//! filesystem path. This is the only barrier between an attacker-controlled
//! path component and the host's filesystem.

use crate::builder::sources::digest;
use anyhow::{Context, Result, ensure};
use goldboot_image::{
    HeaderEncryptionType, ImageArch, ImageHandle, validate_ref_segment as validate_component,
};
use sha2::Sha256;
use std::{
    fs,
    io::{Read, Seek, SeekFrom},
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
};
use tracing::warn;

/// Prefix of the temporary files uploads are received into, in the directory
/// of the file they end up as.
pub(crate) const UPLOAD_PREFIX: &str = ".upload-";

/// Remove the uploads in `dir` that were cut off when the previous registry
/// process died.
pub(crate) fn remove_interrupted_uploads(dir: &Path) -> Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        if entry
            .file_name()
            .to_string_lossy()
            .starts_with(UPLOAD_PREFIX)
        {
            let _ = fs::remove_file(entry.path());
        }
    }
    Ok(())
}

/// Every `<dir>/<name>/<tag><suffix>` file whose name and tag pass `valid`,
/// as sorted (name, tag) pairs.
pub(crate) fn list_tagged(
    dir: &Path,
    suffix: &str,
    valid: impl Fn(&str) -> bool,
) -> Result<Vec<(String, String)>> {
    let mut out = Vec::new();
    for name_entry in fs::read_dir(dir)? {
        let name_entry = name_entry?;
        let name_os = name_entry.file_name();
        let Some(name) = name_os.to_str().filter(|n| valid(n)) else {
            continue;
        };
        if !name_entry.file_type()?.is_dir() {
            continue;
        }
        for tag_entry in fs::read_dir(name_entry.path())? {
            let tag_entry = tag_entry?;
            let file_name = tag_entry.file_name();
            let Some(tag) = file_name.to_str().and_then(|f| f.strip_suffix(suffix)) else {
                continue;
            };
            if valid(tag) && tag_entry.file_type()?.is_file() {
                out.push((name.to_string(), tag.to_string()));
            }
        }
    }
    out.sort();
    Ok(out)
}

/// Delete the tagged file at `path`, then `extra` files kept beside it, then
/// its name directory once its last tag is gone. Returns false if there was
/// no such file.
pub(crate) fn remove_tagged(path: &Path, extra: &[PathBuf]) -> Result<bool> {
    match fs::remove_file(path) {
        Ok(()) => {
            for extra in extra {
                let _ = fs::remove_file(extra);
            }
            if let Some(parent) = path.parent() {
                let _ = fs::remove_dir(parent);
            }
            Ok(true)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e.into()),
    }
}

/// Check that an image file is whole: that no section is cut off, and that the
/// clusters have the hash in the header.
fn check_whole(image: &ImageHandle) -> Result<()> {
    let header = &image.primary_header;
    let directory = (header.directory_offset, header.directory_size.into());
    let sections = [header.netboot_region(), header.screenshot_region()];
    for (offset, size) in sections.into_iter().flatten().chain([directory]) {
        ensure!(
            offset
                .checked_add(size)
                .is_some_and(|end| end <= image.file_size),
            "the image is incomplete: its file was cut short"
        );
    }

    // Where the clusters of an encrypted image are takes its password
    if header.encryption_type == HeaderEncryptionType::None {
        let (start, end) = image.cluster_region_bounds()?;
        let mut file = fs::File::open(&image.path)?;
        file.seek(SeekFrom::Start(start))?;
        ensure!(
            digest::<Sha256>(&mut file.take(end - start))? == image.id,
            "the image is damaged: its contents don't match its content ID"
        );
    }
    Ok(())
}

#[derive(Clone)]
pub struct Storage {
    data_dir: PathBuf,
}

impl Storage {
    pub fn new(data_dir: impl Into<PathBuf>) -> Result<Self> {
        let data_dir = data_dir.into();
        fs::create_dir_all(&data_dir)
            .with_context(|| format!("create data_dir {}", data_dir.display()))?;
        remove_interrupted_uploads(&data_dir)?;
        Ok(Self { data_dir })
    }

    /// Build a path to a hosted image. Performs strict validation of
    /// `name` and `tag` to prevent path traversal.
    pub fn image_path(&self, name: &str, tag: &str) -> Result<PathBuf> {
        validate_component(name).context("invalid image name")?;
        validate_component(tag).context("invalid image tag")?;
        Ok(self.data_dir.join(name).join(format!("{tag}.gb")))
    }

    /// Store an uploaded image: stream `body` into a temp file, then rename
    /// it into place if it's a whole image whose header carries `name` and
    /// `tag`. An image carries its own identity, so one uploaded as something
    /// else means the client is misconfigured.
    pub fn put(&self, name: &str, tag: &str, mut body: impl Read) -> Result<u64> {
        let final_path = self.image_path(name, tag)?;
        // Removed again if anything below fails. The permissions are those
        // of the images builds leave here.
        let mut tmp = tempfile::Builder::new()
            .prefix(UPLOAD_PREFIX)
            .permissions(fs::Permissions::from_mode(0o666))
            .tempfile_in(&self.data_dir)?;
        let total = std::io::copy(&mut body, &mut tmp)?;
        tmp.as_file().sync_all()?;

        let image = ImageHandle::open(tmp.path()).context("not a goldboot image")?;
        let header = &image.primary_header;
        let (header_name, header_tag) = (header.name_str(), header.tag_str());
        ensure!(
            header_name == name && header_tag == tag,
            "the image's header says it's {header_name}:{header_tag}, not {name}:{tag}"
        );
        check_whole(&image)?;

        fs::create_dir_all(final_path.parent().unwrap())?;
        tmp.persist(&final_path)?;
        Ok(total)
    }

    /// Move an image file that is already on the data directory's filesystem
    /// (e.g. the output of a build) into place.
    pub fn adopt(&self, name: &str, tag: &str, staged: &Path) -> Result<()> {
        let final_path = self.image_path(name, tag)?;
        if let Some(parent) = final_path.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::rename(staged, &final_path)
            .with_context(|| format!("move {} into the registry", staged.display()))?;
        Ok(())
    }

    /// Delete an image. Returns false if there was no such image.
    pub fn delete(&self, name: &str, tag: &str) -> Result<bool> {
        remove_tagged(&self.image_path(name, tag)?, &[])
    }

    /// The most recently built image with the given name and architecture.
    pub fn newest(&self, name: &str, arch: ImageArch) -> Result<Option<ImageHandle>> {
        let mut newest: Option<ImageHandle> = None;
        for (_, tag) in self.list()?.into_iter().filter(|(n, _)| n == name) {
            let path = self.image_path(name, &tag)?;
            match ImageHandle::open(&path) {
                Ok(image) => {
                    let header = &image.primary_header;
                    if header.arch == arch
                        && newest
                            .as_ref()
                            .is_none_or(|n| n.primary_header.timestamp < header.timestamp)
                    {
                        newest = Some(image);
                    }
                }
                Err(e) => warn!(path = %path.display(), "Skipping unreadable image: {e:#}"),
            }
        }
        Ok(newest)
    }

    /// List every (name, tag) pair currently in the data directory.
    pub fn list(&self) -> Result<Vec<(String, String)>> {
        let mut out = list_tagged(&self.data_dir, ".gb", |s| validate_component(s).is_ok())?;
        // Dot directories hold registry state (`.build`, `.iso`, `.pxe`)
        out.retain(|(name, _)| !name.starts_with('.'));
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use goldboot_image::test_support::{
        build_synthetic_image, build_synthetic_image_with_screenshot,
    };
    use tempfile::tempdir;

    #[test]
    fn validates_components() {
        assert!(validate_component("alpine").is_ok());
        assert!(validate_component("alpine-3.20_test").is_ok());
        assert!(validate_component("v1.2.3").is_ok());
        assert!(validate_component("").is_err());
        assert!(validate_component(".").is_err());
        assert!(validate_component("..").is_err());
        assert!(validate_component("a/b").is_err());
        assert!(validate_component("a\0b").is_err());
        assert!(validate_component(&"x".repeat(65)).is_err());
        assert!(validate_component("with space").is_err());
        assert!(validate_component("emoji😀").is_err());
    }

    #[test]
    fn image_path_rejects_traversal() {
        let dir = tempdir().unwrap();
        let s = Storage::new(dir.path()).unwrap();
        assert!(s.image_path("..", "x").is_err());
        assert!(s.image_path("x", "..").is_err());
        assert!(s.image_path("a/b", "x").is_err());
        assert!(s.image_path("x", "a/b").is_err());
    }

    #[test]
    fn put_stores_images_under_their_own_name() {
        let dir = tempdir().unwrap();
        let s = Storage::new(dir.path()).unwrap();
        // The fixture's header names it synthetic:test
        let uploads = tempdir().unwrap();
        let upload = uploads.path().join("image.gb");
        build_synthetic_image(&upload, &[vec![7u8; 4096]], 4096, None, None).unwrap();
        let body = fs::read(&upload).unwrap();

        let len = s.put("synthetic", "test", body.as_slice()).unwrap();
        assert_eq!(len, body.len() as u64);
        let path = s.image_path("synthetic", "test").unwrap();
        assert_eq!(fs::read(&path).unwrap(), body);
        assert_eq!(
            fs::metadata(&path).unwrap().permissions(),
            fs::metadata(&upload).unwrap().permissions()
        );
        assert_eq!(s.list().unwrap(), vec![("synthetic".into(), "test".into())]);

        // Refused uploads leave nothing behind
        assert!(s.put("other", "test", body.as_slice()).is_err());
        assert!(s.put("synthetic", "v2", body.as_slice()).is_err());
        assert!(s.put("synthetic", "test", &b"hello world"[..]).is_err());
        assert!(s.put("synthetic", "test", &body[..body.len() / 2]).is_err());
        assert_eq!(fs::read(&path).unwrap(), body);
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    /// A damaged copy of an image must not take the place of a good one.
    #[test]
    fn put_refuses_damaged_images() {
        let dir = tempdir().unwrap();
        let s = Storage::new(dir.path()).unwrap();
        let path = dir.path().join("upload.gb");
        let blocks = [vec![7u8; 4096]];
        let refused = |body: &[u8]| s.put("synthetic", "test", body).unwrap_err().to_string();

        // The screenshot is the last section of the file
        build_synthetic_image_with_screenshot(&path, &blocks, 4096, None, None, Some(b"png"))
            .unwrap();
        let image = fs::read(&path).unwrap();
        s.put("synthetic", "test", image.as_slice()).unwrap();
        let error = refused(&image[..image.len() - 1]);
        assert!(error.contains("cut short"), "{error}");

        let (start, end) = ImageHandle::open(&path)
            .unwrap()
            .cluster_region_bounds()
            .unwrap();
        for offset in [start, end - 1] {
            let mut damaged = image.clone();
            damaged[offset as usize] ^= 1;
            let error = refused(&damaged);
            assert!(error.contains("damaged"), "{error}");
        }

        let stored = s.image_path("synthetic", "test").unwrap();
        assert_eq!(fs::read(&stored).unwrap(), image);

        // The directory is the last section of an encrypted image
        build_synthetic_image(&path, &blocks, 4096, Some("secret"), None).unwrap();
        let encrypted = fs::read(&path).unwrap();
        let error = refused(&encrypted[..encrypted.len() - 1]);
        assert!(error.contains("cut short"), "{error}");
        s.put("synthetic", "test", encrypted.as_slice()).unwrap();
    }

    #[test]
    fn new_removes_interrupted_uploads() {
        let dir = tempdir().unwrap();
        let partial = dir.path().join(".upload-abc");
        fs::write(&partial, b"half").unwrap();
        Storage::new(dir.path()).unwrap();
        assert!(!partial.exists());
    }

    #[test]
    fn list_skips_dot_directories() {
        let dir = tempdir().unwrap();
        let s = Storage::new(dir.path()).unwrap();
        for state in [".build", ".iso"] {
            fs::create_dir_all(dir.path().join(state)).unwrap();
            fs::write(dir.path().join(state).join("x.gb"), b"").unwrap();
        }
        assert!(s.list().unwrap().is_empty());
    }

    #[test]
    fn newest_goes_by_build_time() {
        let dir = tempdir().unwrap();
        let s = Storage::new(dir.path()).unwrap();
        assert!(s.newest("img", ImageArch::Amd64).unwrap().is_none());

        // Neither the tags nor the files' times are in the order of the builds
        fs::create_dir_all(dir.path().join("img")).unwrap();
        for (tag, timestamp) in [("b", 100u64), ("a", 300), ("c", 200)] {
            let path = s.image_path("img", tag).unwrap();
            build_synthetic_image(&path, &[vec![7u8; 4096]], 4096, None, None).unwrap();
            // After the magic, the version and the size
            let mut image = fs::read(&path).unwrap();
            image[13..21].copy_from_slice(&timestamp.to_be_bytes());
            fs::write(&path, image).unwrap();
        }
        fs::write(s.image_path("img", "broken").unwrap(), b"not an image").unwrap();

        let newest = s.newest("img", ImageArch::Amd64).unwrap().unwrap();
        assert_eq!(newest.path, s.image_path("img", "a").unwrap());
        assert_eq!(newest.primary_header.timestamp, 300);
        assert!(s.newest("img", ImageArch::Arm64).unwrap().is_none());
        assert!(s.newest("other", ImageArch::Amd64).unwrap().is_none());
    }

    #[test]
    fn adopt_and_delete() {
        let dir = tempdir().unwrap();
        let s = Storage::new(dir.path()).unwrap();

        let staged = dir.path().join("staged.gb");
        fs::write(&staged, b"image").unwrap();
        s.adopt("img", "v1", &staged).unwrap();
        assert!(!staged.exists());
        assert_eq!(s.list().unwrap(), vec![("img".into(), "v1".into())]);

        assert!(s.delete("img", "v1").unwrap());
        assert!(!s.delete("img", "v1").unwrap());
        assert!(s.list().unwrap().is_empty());
        assert!(!dir.path().join("img").exists());
    }
}
