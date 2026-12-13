use std::{
    path::{Path, PathBuf},
    process::{Command, ExitStatus},
};

/// Variables the root process needs from the user's session: the display to
/// draw on, and the registry to talk to.
const PRESERVED_ENV: &[&str] = &[
    "WAYLAND_DISPLAY",
    "XDG_RUNTIME_DIR",
    "DISPLAY",
    "XAUTHORITY",
    "GOLDBOOT_REGISTRY",
    "GOLDBOOT_REGISTRY_USERNAME",
    "GOLDBOOT_REGISTRY_PASSWORD",
    "GOLDBOOT_EFI",
    "RUST_LOG",
];

/// Whether this process runs as root.
pub fn is_root() -> bool {
    // SAFETY: geteuid has no preconditions and cannot fail
    unsafe { libc::geteuid() == 0 }
}

/// Run this program again, with the same arguments, as root through sudo.
pub fn reinvoke() -> std::io::Result<ExitStatus> {
    let mut args = std::env::args_os();
    let argv0 = args.next().unwrap_or_default();
    let exe = resolve_executable(Path::new(&argv0))
        .or_else(|| std::env::current_exe().ok())
        .unwrap_or_else(|| PathBuf::from(&argv0));

    Command::new("sudo")
        .arg(format!("--preserve-env={}", PRESERVED_ENV.join(",")))
        .arg("--")
        .arg(exe)
        .args(args)
        .status()
}

/// The absolute path of the program as it was invoked. sudo resets `PATH`, so
/// a bare name must be resolved against the user's own `PATH`. This keeps a
/// wrapper script (e.g. the one the Nix package installs) in the chain, unlike
/// [`std::env::current_exe`].
fn resolve_executable(argv0: &Path) -> Option<PathBuf> {
    if argv0.as_os_str().is_empty() {
        return None;
    }
    if argv0.components().count() > 1 {
        return std::path::absolute(argv0).ok();
    }
    std::env::split_paths(&std::env::var_os("PATH")?)
        .map(|dir| dir.join(argv0))
        .find(|candidate| is_executable(candidate))
        .and_then(|path| std::path::absolute(path).ok())
}

fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_relative_and_absolute_paths() {
        let cwd = std::env::current_dir().unwrap();
        assert_eq!(
            resolve_executable(Path::new("./target/goldboot")),
            Some(cwd.join("target/goldboot"))
        );
        assert_eq!(
            resolve_executable(Path::new("/usr/bin/goldboot")),
            Some(PathBuf::from("/usr/bin/goldboot"))
        );
        assert_eq!(resolve_executable(Path::new("")), None);
    }
}
