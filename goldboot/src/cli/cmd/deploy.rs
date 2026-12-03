use anyhow::Result;
use byte_unit::{Byte, UnitType};
use console::Style;
use dialoguer::{Confirm, theme::ColorfulTheme};
use goldboot_image::{DigestTable, ImageHandle, PrimaryHeader, ProtectedHeader};
use std::{fs::OpenOptions, io::IsTerminal, path::Path, process::ExitCode};
use tracing::{error, info, warn};

use crate::{
    boot::{DEFAULT_EFI_PATH, EspInfo, register_boot_entry},
    can_preload,
    cli::progress::ProgressBar,
    fs::resize_partition_fs,
    gpt::{extend_last_partition, find_esp, fixup_backup_gpt},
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
                    ProgressBar::Write.new_write(total, block_size),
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
                    ProgressBar::Write.new_write(
                        digest_table.digest_count as usize,
                        protected_header.block_size as u64,
                    ),
                )
            }
        }
    }
}

pub fn run(cmd: super::Commands, registry: &super::RegistryArgs) -> ExitCode {
    match cmd {
        super::Commands::Deploy {
            image,
            output,
            confirm,
            extend_fs,
            boot_entry,
        } => {
            let theme = ColorfulTheme {
                values_style: Style::new().yellow().dim(),
                ..ColorfulTheme::default()
            };

            let source = match Source::open(&image, registry) {
                Ok(source) => source,
                Err(e) => {
                    error!("Failed to open image '{image}': {e:#}");
                    return ExitCode::FAILURE;
                }
            };

            let output_path = Path::new(&output);

            // Refuse to deploy to a mounted block device or any of its partitions
            if std::fs::metadata(output_path)
                .map(|m| {
                    use std::os::unix::fs::FileTypeExt;
                    m.file_type().is_block_device()
                })
                .unwrap_or(false)
            {
                let dev = output_path.to_string_lossy();
                let mounts = std::fs::read_to_string("/proc/mounts").unwrap_or_default();
                let mounted = mounts.lines().any(|line| {
                    line.split_whitespace()
                        .next()
                        .map(|d| d == dev || d.starts_with(dev.as_ref()))
                        .unwrap_or(false)
                });
                if mounted {
                    error!(
                        "Refusing to deploy: '{}' or one of its partitions is currently mounted",
                        dev
                    );
                    return ExitCode::FAILURE;
                }
            }

            if output_path.exists() && !confirm {
                if std::io::stderr().is_terminal() {
                    // Print everything we know about the target before asking.
                    let bold = Style::new().bold();
                    let dim = Style::new().dim();
                    let warn = Style::new().yellow().bold();

                    eprintln!();
                    eprintln!("  {} {}", warn.apply_to("TARGET:"), bold.apply_to(&output));

                    // Try block device info for actual block devices, fall back to file metadata.
                    let is_block_device = std::fs::metadata(output_path)
                        .map(|m| {
                            use std::os::unix::fs::FileTypeExt;
                            m.file_type().is_block_device()
                        })
                        .unwrap_or(false);
                    if is_block_device {
                        if let Ok(dev) = block_utils::get_device_info(output_path) {
                            let capacity = Byte::from_u64(dev.capacity)
                                .get_appropriate_unit(UnitType::Binary)
                                .to_string();
                            eprintln!("  {} {:?}", dim.apply_to("type:    "), dev.device_type);
                            eprintln!("  {} {:?}", dim.apply_to("media:   "), dev.media_type);
                            eprintln!("  {} {:?}", dim.apply_to("fs:      "), dev.fs_type);
                            eprintln!("  {} {}", dim.apply_to("capacity:"), capacity);
                            if let Some(serial) = &dev.serial_number {
                                eprintln!("  {} {}", dim.apply_to("serial:  "), serial);
                            }
                            if let Some(lbs) = dev.logical_block_size {
                                eprintln!("  {} {} B", dim.apply_to("lbs:     "), lbs);
                            }
                        }
                    } else if let Ok(meta) = std::fs::metadata(output_path) {
                        let size = Byte::from_u64(meta.len())
                            .get_appropriate_unit(UnitType::Binary)
                            .to_string();
                        eprintln!(
                            "  {} {}",
                            dim.apply_to("type:    "),
                            if meta.is_file() { "file" } else { "other" }
                        );
                        eprintln!("  {} {}", dim.apply_to("size:    "), size);
                        if let Ok(modified) = meta.modified() {
                            if let Ok(elapsed) = modified.elapsed() {
                                let secs = elapsed.as_secs();
                                let age = if secs < 60 {
                                    format!("{}s ago", secs)
                                } else if secs < 3600 {
                                    format!("{}m ago", secs / 60)
                                } else if secs < 86400 {
                                    format!("{}h ago", secs / 3600)
                                } else {
                                    format!("{}d ago", secs / 86400)
                                };
                                eprintln!("  {} {}", dim.apply_to("modified:"), age);
                            }
                        }
                    }

                    // Image write size for comparison.
                    let image_size = Byte::from_u64(source.size())
                        .get_appropriate_unit(UnitType::Binary)
                        .to_string();
                    eprintln!("  {} {}", dim.apply_to("writes:  "), image_size);
                    eprintln!();

                    if !Confirm::with_theme(&theme)
                        .with_prompt("Overwrite this target?")
                        .default(false)
                        .interact()
                        .unwrap_or(false)
                    {
                        std::process::exit(0);
                    }
                } else {
                    // Non-TTY: just refuse without --confirm flag.
                    error!(
                        "Output '{}' already exists; pass --confirm to overwrite",
                        output
                    );
                    return ExitCode::FAILURE;
                }
            }

            if let Err(err) = source.write(output_path) {
                error!(error = ?err, "Failed to write image");
                return ExitCode::FAILURE;
            }

            // Fixup backup GPT using the actual destination size.
            // BLKGETSIZE64 (0x80081272) is used for block devices on Linux;
            // regular files fall back to metadata.
            let mut dest_file = match OpenOptions::new().read(true).write(true).open(output_path) {
                Ok(f) => f,
                Err(err) => {
                    error!(error = ?err, "Failed to reopen output for GPT fixup");
                    return ExitCode::FAILURE;
                }
            };
            let dest_size = {
                use std::os::unix::fs::MetadataExt;
                use std::os::unix::io::AsRawFd;
                let mut size: u64 = 0;
                // BLKGETSIZE64 = 0x80081272 — returns u64 byte count
                let ret = unsafe {
                    libc::ioctl(dest_file.as_raw_fd(), 0x80081272u64, &mut size as *mut u64)
                };
                if ret == 0 && size > 0 {
                    size
                } else {
                    match dest_file.metadata() {
                        Ok(m) => m.size(),
                        Err(err) => {
                            error!(error = ?err, "Failed to get output size for GPT fixup");
                            return ExitCode::FAILURE;
                        }
                    }
                }
            };
            let extended = if extend_fs {
                match extend_last_partition(&mut dest_file, dest_size) {
                    Ok(ext) => ext,
                    Err(err) => {
                        error!(error = ?err, "Failed to extend trailing partition");
                        return ExitCode::FAILURE;
                    }
                }
            } else {
                None
            };

            if let Err(err) = fixup_backup_gpt(&mut dest_file, dest_size) {
                error!(error = ?err, "Failed to fixup backup GPT");
                return ExitCode::FAILURE;
            }
            if let Err(err) = dest_file.sync_all() {
                error!(error = ?err, "Failed to sync output to disk");
                return ExitCode::FAILURE;
            }
            drop(dest_file);

            if let Some(ext) = extended {
                if let Err(err) = resize_partition_fs(output_path, &ext) {
                    error!(error = ?err, "Failed to resize filesystem");
                    return ExitCode::FAILURE;
                }
            }

            if boot_entry {
                let is_block_device = std::fs::metadata(output_path)
                    .map(|m| {
                        use std::os::unix::fs::FileTypeExt;
                        m.file_type().is_block_device()
                    })
                    .unwrap_or(false);
                if !is_block_device {
                    info!("Skipping boot entry: output is not a block device");
                } else {
                    match find_esp(output_path) {
                        Ok(Some(esp)) => {
                            let esp_info = EspInfo {
                                partition_number: esp.index,
                                partition_start_lba: esp.first_lba,
                                partition_size_lba: esp.last_lba - esp.first_lba + 1,
                                partition_guid: esp.unique_guid,
                            };
                            if let Err(err) =
                                register_boot_entry(&esp_info, "goldboot", DEFAULT_EFI_PATH)
                            {
                                warn!(error = ?err, "Failed to register EFI boot entry");
                            }
                        }
                        Ok(None) => {
                            info!("Skipping boot entry: no ESP found in GPT");
                        }
                        Err(err) => {
                            warn!(error = ?err, "Failed to read GPT for ESP discovery");
                        }
                    }
                }
            }

            ExitCode::SUCCESS
        }
        _ => panic!(),
    }
}
