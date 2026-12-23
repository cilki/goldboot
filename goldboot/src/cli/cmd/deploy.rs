use anyhow::{Context, Result, bail};
use console::Style;
use dialoguer::{Confirm, theme::ColorfulTheme};
use goldboot_image::{ImageHandle, Manifest};
use indicatif::BinaryBytes;
use std::{io::IsTerminal, path::Path, process::ExitCode};
use tracing::info;

use crate::{
    boot::register_deployed_boot_entry,
    cli::progress::{ClusterPass, cluster_progress},
    fs::{is_block_device, is_in_use, resize_partition_fs},
    gpt::fit_to_disk,
};

use super::registry::RemoteImage;

/// Where the image being deployed comes from.
enum Source {
    /// A `.gb` file on this machine
    File(ImageHandle),
    /// An image streamed from the registry
    Registry {
        image: RemoteImage,
        manifest: Manifest,
    },
}

impl Source {
    fn open(image: &str, registry: &super::RegistryArgs) -> Result<Self> {
        if Path::new(image).exists() {
            let mut handle = ImageHandle::open(image)?;
            handle.load(None)?;
            return Ok(Source::File(handle));
        }

        let image = RemoteImage::resolve(image, registry)?;
        let manifest = image.client.fetch_manifest(&image.name, &image.tag)?;
        Ok(Source::Registry { image, manifest })
    }

    /// The decompressed size of the image in bytes.
    fn size(&self) -> u64 {
        match self {
            Source::File(handle) => handle.primary_header.size,
            Source::Registry { manifest, .. } => manifest.primary_header.size,
        }
    }

    /// Write the image to `dest`.
    fn write(&self, dest: &Path) -> Result<()> {
        match self {
            Source::File(handle) => {
                let (total, block_size) = handle
                    .protected_header
                    .as_ref()
                    .map(|h| (h.cluster_count as usize, h.block_size as u64))
                    .unwrap_or((0, 0));
                handle.write(
                    dest,
                    cluster_progress(ClusterPass::Write, total, block_size),
                )
            }
            Source::Registry { image, manifest } => image.client.stream_write(
                &image.name,
                &image.tag,
                manifest,
                dest,
                cluster_progress(
                    ClusterPass::Write,
                    manifest.digest_table.digest_count as usize,
                    manifest.protected_header.block_size as u64,
                ),
            ),
        }
    }
}

pub fn run(
    image: &str,
    output: &Path,
    confirm: bool,
    extend_fs: bool,
    boot_entry: bool,
    registry: &super::RegistryArgs,
) -> Result<ExitCode> {
    let source =
        Source::open(image, registry).with_context(|| format!("Failed to open image '{image}'"))?;

    let block_device = is_block_device(output);

    // A disk may be given by a link to it (e.g. one in /dev/disk/by-id), but
    // its partitions are only named after the device itself
    let output = &match block_device {
        true => output.canonicalize()?,
        false => output.to_path_buf(),
    };

    if block_device
        && is_in_use(output).with_context(|| format!("Failed to open {}", output.display()))?
    {
        bail!(
            "Refusing to deploy: '{}' or one of its partitions is in use (mounted, or part of \
             swap, LVM, RAID, or an open encrypted volume)",
            output.display()
        );
    }

    if output.exists() && !confirm {
        if !std::io::stderr().is_terminal() {
            bail!(
                "Output '{}' already exists; pass --confirm to overwrite",
                output.display()
            );
        }
        describe_target(output, block_device, source.size());
        let theme = ColorfulTheme {
            values_style: Style::new().yellow().dim(),
            ..ColorfulTheme::default()
        };
        if !Confirm::with_theme(&theme)
            .with_prompt("Overwrite this target?")
            .default(false)
            .interact()
            .unwrap_or(false)
        {
            return Ok(ExitCode::SUCCESS);
        }
    }

    source.write(output).context("Failed to write image")?;

    let extended = fit_to_disk(output, extend_fs)
        .context("Failed to fit the partition table to the output")?;
    if let Some(ext) = extended {
        resize_partition_fs(output, &ext).context("Failed to resize filesystem")?;
    }

    if boot_entry {
        if block_device {
            register_deployed_boot_entry(output);
        } else {
            info!("Skipping boot entry: output is not a block device");
        }
    }
    Ok(ExitCode::SUCCESS)
}

/// Print everything we know about the target before asking to overwrite it.
fn describe_target(output: &Path, block_device: bool, image_size: u64) {
    let bold = Style::new().bold();
    let dim = Style::new().dim();
    let warn = Style::new().yellow().bold();

    eprintln!();
    eprintln!(
        "  {} {}",
        warn.apply_to("TARGET:"),
        bold.apply_to(output.display())
    );

    if block_device {
        if let Ok(dev) = block_utils::get_device_info(output) {
            eprintln!("  {} {:?}", dim.apply_to("type:    "), dev.device_type);
            eprintln!("  {} {:?}", dim.apply_to("media:   "), dev.media_type);
            eprintln!("  {} {:?}", dim.apply_to("fs:      "), dev.fs_type);
            eprintln!(
                "  {} {}",
                dim.apply_to("capacity:"),
                BinaryBytes(dev.capacity)
            );
            if let Some(serial) = &dev.serial_number {
                eprintln!("  {} {}", dim.apply_to("serial:  "), serial);
            }
            if let Some(lbs) = dev.logical_block_size {
                eprintln!("  {} {} B", dim.apply_to("lbs:     "), lbs);
            }
        }
    } else if let Ok(meta) = std::fs::metadata(output) {
        eprintln!(
            "  {} {}",
            dim.apply_to("type:    "),
            if meta.is_file() { "file" } else { "other" }
        );
        eprintln!(
            "  {} {}",
            dim.apply_to("size:    "),
            BinaryBytes(meta.len())
        );
        if let Some(secs) = meta
            .modified()
            .ok()
            .and_then(|m| m.elapsed().ok())
            .map(|e| e.as_secs())
        {
            let age = match secs {
                0..60 => format!("{secs}s ago"),
                60..3600 => format!("{}m ago", secs / 60),
                3600..86400 => format!("{}h ago", secs / 3600),
                _ => format!("{}d ago", secs / 86400),
            };
            eprintln!("  {} {}", dim.apply_to("modified:"), age);
        }
    }

    eprintln!(
        "  {} {}",
        dim.apply_to("writes:  "),
        BinaryBytes(image_size)
    );
    eprintln!();
}
