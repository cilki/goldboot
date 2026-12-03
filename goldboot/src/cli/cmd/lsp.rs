use std::{path::PathBuf, process::ExitCode};

/// Where the last schema fetched from a registry is kept, so the LSP still
/// starts when the registry is unreachable.
fn schema_cache_path() -> PathBuf {
    PathBuf::from(std::env::var("HOME").unwrap_or_default()).join(".cache/goldboot/schema.json")
}

/// Serve the LSP on stdio. The schema describing the OS config types comes
/// from the registry, which owns those types.
pub fn run(registry: &super::RegistryArgs) -> ExitCode {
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
        Err(e) => match std::fs::read_to_string(&cache) {
            Ok(schema) => {
                eprintln!("Registry unreachable ({e:#}); using the cached schema");
                schema
            }
            Err(_) => {
                eprintln!("Failed to fetch the config schema from the registry: {e:#}");
                return ExitCode::FAILURE;
            }
        },
    };

    let rust_analyzer: roniker::RustAnalyzer = match serde_json::from_str(&schema) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("The registry returned an invalid config schema: {e}");
            return ExitCode::FAILURE;
        }
    };

    tokio::runtime::Runtime::new()
        .unwrap()
        .block_on(roniker::serve(rust_analyzer, true));
    ExitCode::FAILURE
}
