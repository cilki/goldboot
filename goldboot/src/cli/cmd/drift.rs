use crate::cli::progress::{ClusterPass, cluster_progress};
use anyhow::{Context, Result, bail};
use std::{path::Path, process::ExitCode};

pub fn run(image: &str, device: &str, registry: &super::RegistryArgs) -> Result<ExitCode> {
    // Verification only needs the image's manifest, so an image on the
    // registry is checked without downloading it.
    let (manifest, _) = super::registry::open_manifest(image, registry)?;

    let device_path = Path::new(device);
    if !device_path.exists() {
        bail!("Device '{device}' does not exist");
    }

    let progress = cluster_progress(ClusterPass::Verify, manifest.geometry());
    manifest
        .verify(device_path, progress)
        .context("Verification failed")?;
    Ok(ExitCode::SUCCESS)
}
