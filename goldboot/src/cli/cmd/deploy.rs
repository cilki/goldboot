use anyhow::{Context, Result, bail};
use byte_unit::{Byte, UnitType};
use console::Style;
use dialoguer::{Confirm, theme::ColorfulTheme};
use goldboot_image::{DigestTable, ImageHandle, PrimaryHeader, ProtectedHeader};
use std::{fs::OpenOptions, io::IsTerminal, path::Path, process::ExitCode};
use tracing::{error, info};

use crate::{
    boot::register_deployed_boot_entry,
    can_preload,
    cli::progress::{ClusterPass, cluster_progress},
    fs::{blkgetsize64, is_block_device, resize_partition_fs},
    gpt::{extend_last_partition, fixup_backup_gpt},
};

use super::registry::RemoteImage;

/// Where the image being deployed comes from.
enum Source {
    /// A `.gb` file on this machine
    File(ImageHandle),
    /// An image streamed from the registry
    Registry {
        image: RemoteImage,
        primary_header: PrimaryHeader,
        protected_header: ProtectedHeader,
        digest_table: DigestTable,
        cluster_start: u64,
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
        let (primary_header, protected_header, _directory, digest_table, cluster_start) =
            image.client.fetch_manifest(&image.name, &image.tag)?;
        Ok(Source::Registry {
            image,
            primary_header,
            protected_header,
            digest_table,
            cluster_start,
        })
    }

    /// The decompressed size of the image in bytes.
    fn size(&self) -> u64 {
        match self {
            Source::File(handle) => handle.primary_header.size,
            Source::Registry { primary_header, .. } => primary_header.size,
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
                    can_preload(handle.file_size),
                    cluster_progress(ClusterPass::Write, total, block_size),
                )
            }
            Source::Registry {
                image,
                primary_header,
                protected_header,
                digest_table,
                cluster_start,
            } => {
                let clusters = image
                    .client
                    .stream_clusters(&image.name, &image.tag, None)?;
                ImageHandle::stream_write(
                    primary_header,
                    protected_header,
                    digest_table,
                    clusters,
                    *cluster_start,
                    dest,
                    cluster_progress(
                        ClusterPass::Write,
                        digest_table.digest_count as usize,
                        protected_header.block_size as u64,
                    ),
                )
            }
        }
    }
}

pub fn run(cmd: super::Commands, registry: &super::RegistryArgs) -> ExitCode {
    let super::Commands::Deploy {
        image,
        output,
        confirm,
        extend_fs,
        boot_entry,
    } = cmd
    else {
        panic!()
    };
    match deploy(
        &image,
        Path::new(&output),
        confirm,
        extend_fs,
        boot_entry,
        registry,
    ) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            error!("{e:#}");
            ExitCode::FAILURE
        }
    }
}

fn deploy(
    image: &str,
    output: &Path,
    confirm: bool,
    extend_fs: bool,
    boot_entry: bool,
    registry: &super::RegistryArgs,
) -> Result<()> {
    let source =
        Source::open(image, registry).with_context(|| format!("Failed to open image '{image}'"))?;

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
            return Ok(());
        }
    }

    source.write(output).context("Failed to write image")?;

    let mut dest_file = OpenOptions::new()
        .read(true)
        .write(true)
        .open(output)
        .context("Failed to reopen output for GPT fixup")?;
    // The kernel's size for block devices, the file size otherwise
    let dest_size = match blkgetsize64(output) {
        Ok(size) if size > 0 => size,
        _ => dest_file
            .metadata()
            .context("Failed to get output size for GPT fixup")?
            .len(),
    };
    let extended = if extend_fs {
        extend_last_partition(&mut dest_file, dest_size)
            .context("Failed to extend trailing partition")?
    } else {
        None
    };
    fixup_backup_gpt(&mut dest_file, dest_size).context("Failed to fixup backup GPT")?;
    dest_file
        .sync_all()
        .context("Failed to sync output to disk")?;
    drop(dest_file);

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
    Ok(())
}

/// Print everything we know about the target before asking to overwrite it.
fn describe_target(output: &Path, block_device: bool, image_size: u64) {
    let bold = Style::new().bold();
    let dim = Style::new().dim();
    let warn = Style::new().yellow().bold();
    let human = |bytes: u64| {
        Byte::from_u64(bytes)
            .get_appropriate_unit(UnitType::Binary)
            .to_string()
    };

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
            eprintln!("  {} {}", dim.apply_to("capacity:"), human(dev.capacity));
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
        eprintln!("  {} {}", dim.apply_to("size:    "), human(meta.len()));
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

    eprintln!("  {} {}", dim.apply_to("writes:  "), human(image_size));
    eprintln!();
}
