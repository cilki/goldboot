use crate::registry::client::{CA_VAR, custom_ca_path};
use std::{
    ffi::OsStr,
    path::{Path, PathBuf},
    process::{Command, ExitStatus},
};

/// Variables the root process needs from the user's session: the display to
/// draw on, the registry to talk to, and where goldboot's files are.
const PRESERVED_ENV: &[&str] = &[
    "WAYLAND_DISPLAY",
    "XDG_RUNTIME_DIR",
    "DISPLAY",
    "XAUTHORITY",
    "GOLDBOOT_REGISTRY",
    "GOLDBOOT_REGISTRY_USERNAME",
    "GOLDBOOT_REGISTRY_PASSWORD",
    CA_VAR,
    "GOLDBOOT_EFI",
    "GOLDBOOT_IMAGE_DIR",
    "RUST_LOG",
];

/// Whether this process runs as root.
pub fn is_root() -> bool {
    nix::unistd::geteuid().is_root()
}

/// Run this program again with `args`, as root through sudo. `env` sets some of
/// [`PRESERVED_ENV`], or unsets those without a value.
pub fn reinvoke(
    args: impl IntoIterator<Item = impl AsRef<OsStr>>,
    env: &[(&str, Option<&str>)],
) -> std::io::Result<ExitStatus> {
    command(args, env, custom_ca_path().as_deref()).status()
}

fn command(
    args: impl IntoIterator<Item = impl AsRef<OsStr>>,
    env: &[(&str, Option<&str>)],
    ca: Option<&Path>,
) -> Command {
    let argv0 = std::env::args_os().next().unwrap_or_default();
    let exe = resolve_executable(Path::new(&argv0))
        .or_else(|| std::env::current_exe().ok())
        .unwrap_or_else(|| PathBuf::from(&argv0));

    let mut command = Command::new("sudo");
    command
        .arg(format!("--preserve-env={}", PRESERVED_ENV.join(",")))
        .arg("--")
        .arg(exe)
        .args(args);
    // It's looked up in $HOME, which is root's own under sudo
    if let Some(ca) = ca {
        command.env(CA_VAR, ca);
    }
    for (name, value) in env {
        match value {
            Some(value) => command.env(name, value),
            None => command.env_remove(name),
        };
    }
    command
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

    #[test]
    fn root_gets_the_registry_and_its_ca() {
        let command = command(
            ["--fullscreen"],
            &[
                ("GOLDBOOT_REGISTRY", Some("https://registry.lan")),
                ("GOLDBOOT_REGISTRY_PASSWORD", None),
            ],
            Some(Path::new("/home/alice/ca.pem")),
        );
        let args: Vec<_> = command.get_args().map(|a| a.to_str().unwrap()).collect();
        assert_eq!(args.last(), Some(&"--fullscreen"));
        let preserved: Vec<_> = args[0]
            .strip_prefix("--preserve-env=")
            .unwrap()
            .split(',')
            .collect();

        let env: Vec<_> = command.get_envs().collect();
        for (name, value) in [
            (CA_VAR, Some("/home/alice/ca.pem")),
            ("GOLDBOOT_REGISTRY", Some("https://registry.lan")),
            ("GOLDBOOT_REGISTRY_PASSWORD", None),
        ] {
            assert!(env.contains(&(name.as_ref(), value.map(OsStr::new))));
            // sudo drops what isn't listed
            assert!(preserved.contains(&name), "{name}");
        }
    }
}
