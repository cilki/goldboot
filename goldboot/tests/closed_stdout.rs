#![cfg(all(feature = "cli", not(feature = "uki")))]

use std::process::Command;

/// `goldboot ... | head -1` ends quietly once `head` is gone.
#[test]
fn closed_stdout_is_not_a_panic() {
    let (reader, writer) = std::io::pipe().unwrap();
    drop(reader);

    // Prints its plan without needing a registry
    let output = Command::new(env!("CARGO_BIN_EXE_goldboot"))
        .args(["install", "--dryrun", "--dest", "/nonexistent"])
        .stdout(writer)
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(stderr, "");
    assert_eq!(output.status.code(), Some(128 + nix::libc::SIGPIPE));
}
