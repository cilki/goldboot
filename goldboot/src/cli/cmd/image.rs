use std::process::ExitCode;

use crate::registry::{ImageRef, host_without_scheme};
use ubyte::ToByteUnit;

use super::{RegistryArgs, registry::RemoteImage};

pub fn run(cmd: super::Commands, registry: &RegistryArgs) -> ExitCode {
    match cmd {
        super::Commands::Image { command } => match command {
            super::ImageCommands::List => list(registry),
            super::ImageCommands::Info { image } => info(image, registry),
            super::ImageCommands::Delete { images } => delete(images, registry),
            super::ImageCommands::Push { file } => super::registry::push(&file, registry),
            super::ImageCommands::Pull { reference, output } => {
                super::registry::pull(reference, output, registry)
            }
        },
        _ => panic!(),
    }
}

fn render_ref(host: Option<&str>, name: &str, tag: &str) -> String {
    let mut r = ImageRef::new(name).with_tag(tag);
    if let Some(h) = host {
        r = r.with_host(h);
    }
    r.to_string()
}

fn list(registry: &RegistryArgs) -> ExitCode {
    let images = match registry.client().and_then(|c| c.list_images()) {
        Ok(i) => i,
        Err(e) => {
            eprintln!("Failed to list registry images: {e:#}");
            return ExitCode::FAILURE;
        }
    };

    let host_display = host_without_scheme(&registry.registry);

    println!(
        "{:50} {:12} {:12} {:31} {:12}",
        "Image", "Minimum Size", "Disk Size", "Build Date", "Content ID"
    );
    for entry in images {
        println!(
            "{:50} {:12} {:12} {:31} {}",
            render_ref(Some(host_display), &entry.name, &entry.tag),
            entry.size.bytes().to_string(),
            entry.file_size.bytes().to_string(),
            chrono::DateTime::from_timestamp(entry.timestamp as i64, 0)
                .unwrap_or_default()
                .to_rfc2822(),
            &entry.id[..entry.id.len().min(12)],
        );
    }
    ExitCode::SUCCESS
}

fn info(reference: String, registry: &RegistryArgs) -> ExitCode {
    let image = match RemoteImage::resolve(&reference, registry) {
        Ok(i) => i,
        Err(e) => {
            eprintln!("{e:#}");
            return ExitCode::FAILURE;
        }
    };
    let (primary_header, ..) = match image.client.fetch_manifest(&image.name, &image.tag) {
        Ok(m) => m,
        Err(e) => {
            eprintln!("{e:#}");
            return ExitCode::FAILURE;
        }
    };

    println!(
        "Reference:   {}",
        render_ref(None, &primary_header.name_str(), &primary_header.tag_str(),)
    );
    println!("Content ID:  {}", primary_header.content_id_hex());
    println!("Size:        {}", primary_header.size.bytes());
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
            Some((_, size)) => format!("yes ({})", size.bytes()),
            None => "no".to_string(),
        }
    );
    println!("Elements:    {}", primary_header.element_count);
    for (i, element) in primary_header.elements.iter().enumerate() {
        println!("  [{}] os={} name={}", i, element.os(), element.name());
    }

    ExitCode::SUCCESS
}

fn delete(references: Vec<String>, registry: &RegistryArgs) -> ExitCode {
    let mut failed = false;
    for reference in &references {
        // A missing tag resolves to the newest matching image — delete
        // demands a concrete one.
        let result = RemoteImage::resolve(reference, registry)
            .and_then(|image| image.client.delete_image(&image.name, &image.tag));
        if let Err(e) = result {
            eprintln!("Failed to delete {reference}: {e:#}");
            failed = true;
        }
    }
    if failed {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}
