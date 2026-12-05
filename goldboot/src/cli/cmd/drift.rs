use crate::cli::progress::{ClusterPass, cluster_progress};
use goldboot_image::ImageHandle;
use std::{path::Path, process::ExitCode};
use tracing::error;

pub fn run(cmd: super::Commands, registry: &super::RegistryArgs) -> ExitCode {
    match cmd {
        super::Commands::Drift {
            image,
            input: device,
        } => {
            // Verification only needs the image's headers and digest table,
            // so an image on the registry is checked without downloading it.
            let headers = if Path::new(&image).exists() {
                ImageHandle::open(&image).and_then(|mut h| {
                    h.load(None)?;
                    match (h.protected_header, h.digest_table) {
                        (Some(protected), Some(digest)) => Ok((protected, digest)),
                        _ => anyhow::bail!("image not loaded"),
                    }
                })
            } else {
                super::registry::RemoteImage::resolve(&image, registry).and_then(|remote| {
                    let (_primary, protected, _directory, digest, _start) =
                        remote.client.fetch_manifest(&remote.name, &remote.tag)?;
                    Ok((protected, digest))
                })
            };
            let (protected_header, digest_table) = match headers {
                Ok(h) => h,
                Err(err) => {
                    error!("Failed to open image '{image}': {err:#}");
                    return ExitCode::FAILURE;
                }
            };

            let device_path = Path::new(&device);
            if !device_path.exists() {
                error!("Device '{}' does not exist", device);
                return ExitCode::FAILURE;
            }

            let progress = cluster_progress(
                ClusterPass::Verify,
                digest_table.digest_count as usize,
                protected_header.block_size as u64,
            );
            if let Err(err) =
                ImageHandle::verify_with(&protected_header, &digest_table, device_path, progress)
            {
                error!(error = ?err, "Verification failed");
                return ExitCode::FAILURE;
            }

            ExitCode::SUCCESS
        }
        _ => panic!(),
    }
}
