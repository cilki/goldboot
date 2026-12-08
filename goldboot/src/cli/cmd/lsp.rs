use anyhow::{Context, Result};
use std::{path::PathBuf, process::ExitCode};

/// Where the last schema fetched from a registry is kept, so the LSP still
/// starts when the registry is unreachable.
fn schema_cache_path() -> PathBuf {
    PathBuf::from(std::env::var("HOME").unwrap_or_default()).join(".cache/goldboot/schema.json")
}

/// Serve the LSP on stdio. The schema describing the OS config types comes
/// from the registry, which owns those types. The "Encrypt secret" code action
/// encrypts to `recipients`; the server itself never decrypts.
pub fn run(registry: &super::RegistryArgs, recipients: Vec<String>) -> Result<ExitCode> {
    let cache = schema_cache_path();

    // Diagnostics go to stderr because stdout carries the LSP protocol
    let schema = match registry.client().and_then(|c| c.schema()) {
        Ok(schema) => {
            if let Some(parent) = cache.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            let _ = std::fs::write(&cache, &schema);
            schema
        }
        Err(e) => {
            let Ok(schema) = std::fs::read_to_string(&cache) else {
                return Err(e.context("Failed to fetch the config schema from the registry"));
            };
            eprintln!("Registry unreachable ({e:#}); using the cached schema");
            schema
        }
    };

    let rust_analyzer: roniker::RustAnalyzer =
        serde_json::from_str(&schema).context("The registry returned an invalid config schema")?;

    tokio::runtime::Runtime::new()?.block_on(roniker::serve(rust_analyzer, true, recipients));
    Ok(ExitCode::FAILURE)
}
