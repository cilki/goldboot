#![cfg(all(feature = "cli", not(feature = "uki")))]

use std::process::Command;

/// Warnings show without `$RUST_LOG`, and stay out of what a command prints.
#[test]
fn warnings_go_to_stderr() {
    // Nothing listens there, but the warning comes before the connection
    let output = Command::new(env!("CARGO_BIN_EXE_goldboot"))
        .args(["--registry", "http://127.0.0.1:1"])
        .args(["-u", "me", "-p", "secret", "image", "list"])
        .env_remove("RUST_LOG")
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("transmitted in plaintext"), "{stderr}");
    assert!(!stderr.contains("secret"), "{stderr}");
    assert_eq!(String::from_utf8_lossy(&output.stdout), "");
}
