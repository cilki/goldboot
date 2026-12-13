use std::{path::Path, process::ExitCode};

use crate::{
    cli::progress::{ProgressReader, show_progress, upload_bar},
    registry::protocol::{IsoEntry, IsoRef},
};
use anyhow::{Result, bail};
use indicatif::BinaryBytes;

use super::RegistryArgs;

pub fn run(command: super::IsoCommands, registry: &RegistryArgs) -> Result<ExitCode> {
    match command {
        super::IsoCommands::List => list(registry)?,
        super::IsoCommands::Info { iso } => info(&iso, registry)?,
        super::IsoCommands::Push { file, iso, replace } => push(&file, &iso, replace, registry)?,
        super::IsoCommands::Delete { isos } => return delete(isos, registry),
    }
    Ok(ExitCode::SUCCESS)
}

fn date(timestamp: u64) -> String {
    chrono::DateTime::from_timestamp(timestamp as i64, 0)
        .unwrap_or_default()
        .to_rfc2822()
}

/// The line to put in a `goldboot.ron` to use the ISO.
fn config_line(entry: &IsoEntry) -> String {
    let url = entry.iso_ref().to_url();
    match &entry.sha256 {
        Some(sha256) => format!("Iso(url: \"{url}\", checksum: Some(\"sha256:{sha256}\"))"),
        None => format!("Iso(url: \"{url}\")"),
    }
}

fn list(registry: &RegistryArgs) -> Result<()> {
    let isos = registry.client()?.list_isos()?;

    println!("{:50} {:12} {:31} {:12}", "ISO", "Size", "Added", "SHA256");
    for entry in isos {
        let sha256 = entry.sha256.as_deref().unwrap_or("unknown");
        println!(
            "{:50} {:12} {:31} {}",
            entry.iso_ref().to_string(),
            BinaryBytes(entry.size).to_string(),
            date(entry.timestamp),
            &sha256[..sha256.len().min(12)],
        );
    }
    Ok(())
}

fn info(reference: &str, registry: &RegistryArgs) -> Result<()> {
    let iso = IsoRef::parse(reference)?;
    let entry = registry.client()?.iso_info(&iso)?;

    println!("Reference:  {}", entry.iso_ref());
    println!("Size:       {}", BinaryBytes(entry.size));
    println!("Added:      {}", date(entry.timestamp));
    println!(
        "SHA256:     {}",
        entry.sha256.as_deref().unwrap_or("unknown")
    );
    println!("Config:     {}", config_line(&entry));
    Ok(())
}

fn push(file: &Path, reference: &str, replace: bool, registry: &RegistryArgs) -> Result<()> {
    let iso = IsoRef::parse(reference)?;
    let client = registry.client()?;

    // Fail before sending gigabytes the registry would refuse
    if !replace && client.has_iso(&iso)? {
        bail!("the registry already has an ISO {iso}; pass --replace to replace it");
    }

    let handle = std::fs::File::open(file)
        .map_err(|e| anyhow::anyhow!("failed to open {}: {e}", file.display()))?;
    let len = handle.metadata()?.len();

    let entry = if show_progress() {
        let bar = upload_bar(len);
        let entry = client.push_iso(&iso, ProgressReader::new(handle, bar.clone()), len, replace);
        bar.finish_and_clear();
        entry?
    } else {
        client.push_iso(&iso, handle, len, replace)?
    };

    println!("Pushed {} ({})", entry.iso_ref(), BinaryBytes(entry.size));
    println!("Reference it with: {}", config_line(&entry));
    Ok(())
}

fn delete(references: Vec<String>, registry: &RegistryArgs) -> Result<ExitCode> {
    let client = registry.client()?;
    Ok(super::delete_each(&references, |reference| {
        IsoRef::parse(reference).and_then(|iso| client.delete_iso(&iso))
    }))
}
