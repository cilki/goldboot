use anyhow::{Context, Result, bail};
use console::Style;
use dialoguer::{Confirm, theme::ColorfulTheme};
use indicatif::BinaryBytes;
use std::{io::IsTerminal, path::Path, process::ExitCode};
use tracing::warn;

use crate::{
    boot::register_deployed_boot_entry,
    cli::progress::{ClusterPass, cluster_progress},
    fs::{is_block_device, resize_partition_fs},
    gpt::fit_to_disk,
};

use super::registry::{RemoteImage, open_manifest};

pub fn run(
    image: &str,
    output: &Path,
    confirm: bool,
    extend_fs: bool,
    boot_entry: bool,
    registry: &super::RegistryArgs,
) -> Result<ExitCode> {
    let (manifest, remote) = open_manifest(image, registry)?;

    let block_device = is_block_device(output);

    // Refuse to deploy to a mounted block device or any of its partitions
    if block_device {
        let dev = output.to_string_lossy();
        let mounts = std::fs::read_to_string("/proc/mounts").unwrap_or_default();
        if mounts
            .lines()
            .filter_map(|line| line.split_whitespace().next())
            .any(|d| d.starts_with(dev.as_ref()))
        {
            bail!("Refusing to deploy: '{dev}' or one of its partitions is currently mounted");
        }
    }

    if output.exists() && !confirm {
        if !std::io::stderr().is_terminal() {
            bail!(
                "Output '{}' already exists; pass --confirm to overwrite",
                output.display()
            );
        }
        describe_target(output, block_device, manifest.primary_header.size);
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

    let progress = cluster_progress(ClusterPass::Write, manifest.geometry());
    match remote {
        Some(RemoteImage { client, name, tag }) => {
            client.stream_write(&name, &tag, &manifest, output, progress)
        }
        None => manifest.write_from(Path::new(image), output, progress),
    }
    .context("Failed to write image")?;

    let extended = fit_to_disk(output, extend_fs)
        .context("Failed to fit the partition table to the output")?;
    if let Some(ext) = extended {
        resize_partition_fs(output, &ext).context("Failed to resize filesystem")?;
    }

    if boot_entry {
        if block_device {
            register_deployed_boot_entry(output).with_context(|| {
                format!(
                    "The image is on {}, but the firmware has no boot entry for it; create one \
                     by hand",
                    output.display()
                )
            })?;
        } else {
            warn!("No boot entry was made, because the output is not a block device");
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
