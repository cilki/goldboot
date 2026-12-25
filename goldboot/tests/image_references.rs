#![cfg(all(feature = "cli", not(feature = "uki")))]

use std::process::Command;

/// A config is often kept in a directory called what its image is, which
/// doesn't keep the name from being looked up on the registry.
#[test]
fn directories_are_not_taken_for_image_files() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join("alpine")).unwrap();

    // Nothing listens there, so the lookup fails after it's been tried
    let registry = "127.0.0.1:1";
    for args in [
        ["deploy", "alpine", "--output", "disk.raw"].as_slice(),
        ["drift", "alpine", "--input", "disk.raw"].as_slice(),
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_goldboot"))
            .args(["--registry", registry])
            .args(args)
            .current_dir(dir.path())
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(!output.status.success());
        assert!(stderr.contains(registry), "{args:?}: {stderr}");
    }
}
