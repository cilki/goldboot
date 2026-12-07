use crate::cli::progress::{ClusterPass, cluster_progress};
use anyhow::{Context, Result, bail};
use goldboot_image::ImageHandle;
use std::{path::Path, process::ExitCode};

pub fn run(image: &str, device: &str, registry: &super::RegistryArgs) -> Result<ExitCode> {
    // Verification only needs the image's headers and digest table, so an
    // image on the registry is checked without downloading it.
    let headers = if Path::new(image).exists() {
        ImageHandle::open(image).and_then(|mut h| {
            h.load(None)?;
            match (h.protected_header, h.digest_table) {
                (Some(protected), Some(digest)) => Ok((protected, digest)),
                _ => bail!("image not loaded"),
            }
        })
    } else {
        super::registry::RemoteImage::resolve(image, registry).and_then(|remote| {
            let (_primary, protected, _directory, digest, _start) =
                remote.client.fetch_manifest(&remote.name, &remote.tag)?;
            Ok((protected, digest))
        })
    };
    let (protected_header, digest_table) =
        headers.with_context(|| format!("Failed to open image '{image}'"))?;

    let device_path = Path::new(device);
    if !device_path.exists() {
        bail!("Device '{device}' does not exist");
    }

    let progress = cluster_progress(
        ClusterPass::Verify,
        digest_table.digest_count as usize,
        protected_header.block_size as u64,
    );
    ImageHandle::verify_with(&protected_header, &digest_table, device_path, progress)
        .context("Verification failed")?;
    Ok(ExitCode::SUCCESS)
}
