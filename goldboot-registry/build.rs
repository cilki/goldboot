use std::{env, path::PathBuf};

fn main() {
    let out_dir = env::var("OUT_DIR").expect("OUT_DIR not set");

    // Generate the config schema served at /v1/schema for `goldboot lsp`
    let workspace_root = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap());
    let mut analyzer = roniker::RustAnalyzer::new();

    for entry in walkdir::WalkDir::new(workspace_root.join("src/builder/os"))
        .into_iter()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_type().is_file())
        .filter(|e| e.path().extension().and_then(|s| s.to_str()) == Some("rs"))
    {
        let _ = analyzer.add_file(entry.path());
    }

    for entry in walkdir::WalkDir::new(workspace_root.join("src/builder/options"))
        .into_iter()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_type().is_file())
        .filter(|e| e.path().extension().and_then(|s| s.to_str()) == Some("rs"))
    {
        let _ = analyzer.add_file(entry.path());
    }

    let json = serde_json::to_string(&analyzer).expect("Failed to serialize RustAnalyzer");
    let dest = PathBuf::from(&out_dir).join("rust_analyzer.json");
    std::fs::write(&dest, json).expect("Failed to write rust_analyzer.json");

    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=../models");
    println!("cargo:rerun-if-changed=src/builder/os");
    println!("cargo:rerun-if-changed=src/builder/options");
}
