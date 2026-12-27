use std::process::ExitCode;

use crate::registry::{ImageRef, host_without_scheme};
use anyhow::{Context, Result};
use indicatif::BinaryBytes;

use super::{RegistryArgs, registry::RemoteImage};

pub fn run(command: super::ImageCommands, registry: &RegistryArgs) -> Result<ExitCode> {
    match command {
        super::ImageCommands::List => list(registry)?,
        super::ImageCommands::Info { image } => info(&image, registry)?,
        super::ImageCommands::Delete { images } => return delete(&images, registry),
        super::ImageCommands::Push { file } => super::registry::push(&file, registry)?,
        super::ImageCommands::Pull { reference, output } => {
            super::registry::pull(&reference, output, registry)?
        }
    }
    Ok(ExitCode::SUCCESS)
}

fn render_ref(host: Option<&str>, name: &str, tag: &str) -> String {
    let mut r = ImageRef::new(name).with_tag(tag);
    if let Some(h) = host {
        r = r.with_host(h);
    }
    r.to_string()
}

fn list(registry: &RegistryArgs) -> Result<()> {
    let images = registry
        .client()
        .and_then(|c| c.list_images())
        .context("Failed to list registry images")?;

    let host_display = host_without_scheme(&registry.registry);

    println!(
        "{:50} {:12} {:12} {:31} {:12}",
        "Image", "Minimum Size", "Disk Size", "Build Date", "Content ID"
    );
    for entry in &images {
        println!(
            "{:50} {:12} {:12} {:31} {}",
            render_ref(Some(host_display), &entry.name, &entry.tag),
            BinaryBytes(entry.size).to_string(),
            BinaryBytes(entry.file_size).to_string(),
            chrono::DateTime::from_timestamp(entry.timestamp as i64, 0)
                .unwrap_or_default()
                .to_rfc2822(),
            &entry.id[..entry.id.len().min(12)],
        );
    }

    // From the side of the image that's served, so each is shown once
    for entry in &images {
        for conflict in entry.netboot.iter().flat_map(|n| &n.conflicts) {
            if conflict.served {
                eprintln!(
                    "Warning: netboot conflict of {}:{}: {conflict}",
                    entry.name, entry.tag
                );
            }
        }
    }
    Ok(())
}

fn info(reference: &str, registry: &RegistryArgs) -> Result<()> {
    let image = RemoteImage::resolve(reference, registry)?;
    let primary_header = image
        .client
        .fetch_manifest(&image.name, &image.tag)?
        .primary_header;

    println!(
        "Reference:   {}",
        render_ref(None, &primary_header.name_str(), &primary_header.tag_str(),)
    );
    println!("Content ID:  {}", primary_header.content_id_hex());
    println!("Size:        {}", BinaryBytes(primary_header.size));
    println!(
        "Date:        {}",
        chrono::DateTime::from_timestamp(primary_header.timestamp as i64, 0)
            .unwrap_or_default()
            .to_rfc2822()
    );
    println!("Arch:        {:?}", primary_header.arch);
    println!("Encryption:  {:?}", primary_header.encryption_type);
    println!(
        "Netboot:     {}",
        match primary_header.netboot_region() {
            Some((_, size)) => format!("yes ({})", BinaryBytes(size)),
            None => "no".to_string(),
        }
    );
    let netboot = image
        .client
        .list_images()?
        .into_iter()
        .find(|entry| entry.name == image.name && entry.tag == image.tag)
        .and_then(|entry| entry.netboot);
    if let Some(netboot) = netboot {
        println!("  Machines:  {}", netboot.macs.join(", "));
        if netboot.superseded {
            println!("  Machines boot a newer build of this image instead");
        }
        for conflict in netboot.conflicts {
            println!("  Conflict:  {conflict}");
        }
    }
    println!("Elements:    {}", primary_header.elements.len());
    for (i, element) in primary_header.elements.iter().enumerate() {
        println!("  [{}] os={} name={}", i, element.os(), element.name());
    }
    Ok(())
}

fn delete(references: &[String], registry: &RegistryArgs) -> Result<ExitCode> {
    // A missing tag resolves to the newest matching image — delete
    // demands a concrete one.
    Ok(super::delete_each(references, |reference| {
        RemoteImage::resolve(reference, registry)
            .and_then(|image| image.client.delete_image(&image.name, &image.tag))
    }))
}
