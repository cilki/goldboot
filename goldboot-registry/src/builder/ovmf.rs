//! UEFI firmware for build VMs.
//!
//! The registry doesn't bundle firmware; packagers provide it. It is found
//! through the QEMU firmware descriptors (QEMU's `docs/interop/firmware.json`)
//! that QEMU itself and the distro edk2 packages (`ovmf`, `aavmf`,
//! `edk2-ovmf`, ...) install under `share/qemu/firmware`. These cover every
//! architecture QEMU can emulate, so cross builds work out of the box.

use anyhow::{Context, Result, bail};
use goldboot_image::ImageArch;
use serde::Deserialize;
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};
use tracing::debug;

/// Firmware for one architecture.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Firmware {
    /// The firmware executable: a CODE image, or a combined CODE+VARS image
    /// when there's no separate variable store
    pub code: PathBuf,

    /// Template for the variable store of split firmware. Each image gets
    /// its own copy so EFI variables persist across reboots of its VM.
    pub vars_template: Option<PathBuf>,
}

/// Parse an `--ovmf-path` argument: `[ARCH=]CODE[,VARS]`. A bare path means
/// amd64.
pub fn parse_override(arg: &str) -> Result<(ImageArch, Firmware)> {
    let (arch, paths) = match arg.split_once('=') {
        Some((arch, paths)) => (
            ImageArch::try_from(arch.to_string())
                .with_context(|| format!("in --ovmf-path '{arg}'"))?,
            paths,
        ),
        None => (ImageArch::Amd64, arg),
    };
    let (code, vars) = match paths.split_once(',') {
        Some((code, vars)) => (code, Some(PathBuf::from(vars))),
        None => (paths, None),
    };
    Ok((
        arch,
        Firmware {
            code: PathBuf::from(code),
            vars_template: vars,
        },
    ))
}

/// Find the firmware for the given architecture: an explicit override first,
/// then the QEMU firmware descriptors installed on the system.
pub fn resolve(arch: ImageArch, overrides: &[(ImageArch, Firmware)]) -> Result<Firmware> {
    let firmware = match overrides.iter().find(|(a, _)| *a == arch) {
        Some((_, firmware)) => firmware.clone(),
        None => find(arch)?.ok_or_else(|| {
            anyhow::anyhow!(
                "No UEFI firmware found for {arch:?}. Install your distribution's edk2 \
                 firmware package (e.g. ovmf/edk2-ovmf for amd64, aavmf/edk2-aarch64 for \
                 arm64), or pass --ovmf-path {}=CODE[,VARS] to the registry",
                arch
            )
        })?,
    };

    if !firmware.code.is_file() {
        bail!("UEFI firmware not found at {}", firmware.code.display());
    }
    if let Some(vars) = &firmware.vars_template {
        if !vars.is_file() {
            bail!("UEFI variable store not found at {}", vars.display());
        }
    }
    Ok(firmware)
}

/// Whether an OS, by its name as recorded in an image's element headers
/// (e.g. `ReactOs`), only boots from a BIOS. Its VMs get QEMU's own (SeaBIOS)
/// in place of UEFI firmware, and its images only boot on machines that have
/// one or emulate one (a "CSM").
pub fn needs_bios(os: &str) -> bool {
    os == "ReactOs"
}

/// The firmware for VMs of the given OS: none for one that boots from the
/// BIOS, or else what [`resolve`] finds.
pub fn resolve_for(
    os: &str,
    arch: ImageArch,
    overrides: &[(ImageArch, Firmware)],
) -> Result<Option<Firmware>> {
    if needs_bios(os) {
        return Ok(None);
    }
    resolve(arch, overrides).map(Some)
}

/// QEMU's name for the architecture (as used in firmware descriptors and
/// `qemu-system-*` binaries).
pub fn qemu_arch(arch: ImageArch) -> Result<&'static str> {
    Ok(match arch {
        ImageArch::Amd64 => "x86_64",
        ImageArch::Arm64 => "aarch64",
        ImageArch::I386 => "i386",
        _ => bail!("Unsupported architecture: {arch:?}"),
    })
}

/// A versioned name of the machine type build VMs use, to match against the
/// machine globs in firmware descriptors.
fn machine(arch: ImageArch) -> &'static str {
    match arch {
        ImageArch::Arm64 => "virt-10.0",
        _ => "pc-i440fx-10.0",
    }
}

#[derive(Deserialize, Debug)]
#[serde(rename_all = "kebab-case")]
struct Descriptor {
    interface_types: Vec<String>,
    mapping: Mapping,
    targets: Vec<Target>,
    #[serde(default)]
    features: Vec<String>,
}

#[derive(Deserialize, Debug)]
#[serde(rename_all = "kebab-case")]
struct Mapping {
    device: String,
    mode: Option<String>,
    executable: Option<FlashFile>,
    nvram_template: Option<FlashFile>,
}

#[derive(Deserialize, Debug)]
struct FlashFile {
    filename: PathBuf,
    format: Option<String>,
}

#[derive(Deserialize, Debug)]
struct Target {
    architecture: String,
    #[serde(default)]
    machines: Vec<String>,
}

/// Features that rule out a firmware for build VMs: SMM needs a q35 machine
/// with SMM enabled, and the rest need setup the build VMs don't do.
const UNSUPPORTED_FEATURES: &[&str] = &[
    "requires-smm",
    "secure-boot",
    "enrolled-keys",
    "amd-sev-snp",
    "intel-tdx",
];

impl Descriptor {
    fn firmware(&self, arch: &str, machine: &str) -> Option<Firmware> {
        if !self.interface_types.iter().any(|t| t == "uefi") || self.mapping.device != "flash" {
            return None;
        }
        if self
            .features
            .iter()
            .any(|f| UNSUPPORTED_FEATURES.contains(&f.as_str()))
        {
            return None;
        }
        if !self
            .targets
            .iter()
            .any(|t| t.architecture == arch && t.machines.iter().any(|m| glob_match(m, machine)))
        {
            return None;
        }

        let raw = |file: &FlashFile| file.format.as_deref().unwrap_or("raw") == "raw";
        let code = self.mapping.executable.as_ref().filter(|f| raw(f))?;
        let vars_template = match self.mapping.mode.as_deref().unwrap_or("split") {
            "split" => Some(self.mapping.nvram_template.as_ref().filter(|f| raw(f))?),
            "combined" | "stateless" => None,
            _ => return None,
        };

        Some(Firmware {
            code: code.filename.clone(),
            vars_template: vars_template.map(|f| f.filename.clone()),
        })
    }
}

/// Match a descriptor machine glob like `pc-q35-*` (only `*` is special).
fn glob_match(pattern: &str, text: &str) -> bool {
    match pattern.split_once('*') {
        None => pattern == text,
        Some((prefix, rest)) => {
            let Some(text) = text.strip_prefix(prefix) else {
                return false;
            };
            (0..=text.len())
                .filter(|&i| text.is_char_boundary(i))
                .any(|i| glob_match(rest, &text[i..]))
        }
    }
}

/// The directories QEMU firmware descriptors are installed in, lowest
/// precedence first.
fn descriptor_dirs(arch: ImageArch) -> Vec<PathBuf> {
    let mut dirs = Vec::new();

    // QEMU's own installation prefix, for installs outside /usr (e.g. Nix)
    if let Ok(arch) = qemu_arch(arch) {
        if let Some(prefix) = which(&format!("qemu-system-{arch}"))
            .and_then(|bin| bin.canonicalize().ok())
            .and_then(|bin| bin.parent()?.parent().map(Path::to_path_buf))
        {
            dirs.push(prefix.join("share/qemu/firmware"));
        }
    }

    dirs.push(PathBuf::from("/usr/share/qemu/firmware"));
    dirs.push(PathBuf::from("/etc/qemu/firmware"));
    if let Some(config) = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".config")))
    {
        dirs.push(config.join("qemu/firmware"));
    }
    dirs
}

fn which(name: &str) -> Option<PathBuf> {
    std::env::split_paths(&std::env::var_os("PATH")?)
        .map(|dir| dir.join(name))
        .find(|path| path.is_file())
}

/// Search the QEMU firmware descriptors for a firmware usable by build VMs of
/// the given architecture.
pub fn find(arch: ImageArch) -> Result<Option<Firmware>> {
    find_in(&descriptor_dirs(arch), arch)
}

fn find_in(dirs: &[PathBuf], arch: ImageArch) -> Result<Option<Firmware>> {
    let qemu_arch = qemu_arch(arch)?;

    // Descriptors are considered in file name order; a file in a later
    // directory replaces one of the same name in an earlier directory.
    let mut descriptors = BTreeMap::new();
    for dir in dirs {
        let Ok(entries) = std::fs::read_dir(dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) == Some("json") {
                descriptors.insert(entry.file_name(), path);
            }
        }
    }

    for path in descriptors.values() {
        let descriptor: Descriptor = match std::fs::read(path)
            .map_err(anyhow::Error::from)
            .and_then(|bytes| Ok(serde_json::from_slice(&bytes)?))
        {
            Ok(d) => d,
            Err(e) => {
                debug!(path = %path.display(), error = %e, "Skipping firmware descriptor");
                continue;
            }
        };
        if let Some(firmware) = descriptor.firmware(qemu_arch, machine(arch)) {
            if firmware.code.is_file()
                && firmware.vars_template.as_ref().is_none_or(|v| v.is_file())
            {
                debug!(descriptor = %path.display(), ?firmware, "Found UEFI firmware");
                return Ok(Some(firmware));
            }
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn descriptor(dir: &Path, name: &str, arch: &str, machines: &str, features: &str) -> PathBuf {
        let code = dir.join(format!("{name}-code.fd"));
        let vars = dir.join(format!("{name}-vars.fd"));
        std::fs::write(&code, b"code").unwrap();
        std::fs::write(&vars, b"vars").unwrap();
        std::fs::write(
            dir.join(format!("{name}.json")),
            format!(
                r#"{{
                    "interface-types": ["uefi"],
                    "mapping": {{
                        "device": "flash",
                        "executable": {{"filename": "{}", "format": "raw"}},
                        "nvram-template": {{"filename": "{}", "format": "raw"}}
                    }},
                    "targets": [{{"architecture": "{arch}", "machines": [{machines}]}}],
                    "features": [{features}]
                }}"#,
                code.display(),
                vars.display()
            ),
        )
        .unwrap();
        code
    }

    #[test]
    fn finds_firmware_for_each_architecture() {
        let dir = tempfile::tempdir().unwrap();
        descriptor(
            dir.path(),
            "50-x86_64-secure",
            "x86_64",
            r#""pc-q35-*""#,
            r#""requires-smm", "secure-boot""#,
        );
        let x86 = descriptor(
            dir.path(),
            "60-x86_64",
            "x86_64",
            r#""pc-i440fx-*", "pc-q35-*""#,
            r#""acpi-s3""#,
        );
        let arm = descriptor(dir.path(), "60-aarch64", "aarch64", r#""virt-*""#, "");

        let dirs = vec![dir.path().to_path_buf()];
        assert_eq!(find_in(&dirs, ImageArch::Amd64).unwrap().unwrap().code, x86);
        assert_eq!(find_in(&dirs, ImageArch::Arm64).unwrap().unwrap().code, arm);
        assert_eq!(find_in(&dirs, ImageArch::I386).unwrap(), None);
    }

    #[test]
    fn an_os_that_boots_from_the_bios_needs_no_firmware() {
        // There's no UEFI firmware at these paths to find
        let overrides = [(
            ImageArch::I386,
            Firmware {
                code: "/nonexistent/code.fd".into(),
                vars_template: None,
            },
        )];
        assert_eq!(
            resolve_for("ReactOs", ImageArch::I386, &overrides).unwrap(),
            None
        );
        assert!(resolve_for("Windows11", ImageArch::I386, &overrides).is_err());
    }

    #[test]
    fn later_directories_override_by_file_name() {
        let system = tempfile::tempdir().unwrap();
        let local = tempfile::tempdir().unwrap();
        descriptor(system.path(), "60-x86_64", "x86_64", r#""pc-*""#, "");
        let replacement = descriptor(local.path(), "60-x86_64", "x86_64", r#""pc-*""#, "");

        let dirs = vec![system.path().to_path_buf(), local.path().to_path_buf()];
        assert_eq!(
            find_in(&dirs, ImageArch::Amd64).unwrap().unwrap().code,
            replacement
        );
    }

    #[test]
    fn parses_overrides() {
        assert_eq!(
            parse_override("/fw/OVMF.fd").unwrap(),
            (
                ImageArch::Amd64,
                Firmware {
                    code: "/fw/OVMF.fd".into(),
                    vars_template: None
                }
            )
        );
        assert_eq!(
            parse_override("arm64=/fw/code.fd,/fw/vars.fd").unwrap(),
            (
                ImageArch::Arm64,
                Firmware {
                    code: "/fw/code.fd".into(),
                    vars_template: Some("/fw/vars.fd".into())
                }
            )
        );
    }

    #[test]
    fn glob() {
        assert!(glob_match("pc-i440fx-*", "pc-i440fx-10.0"));
        assert!(glob_match("virt*", "virt-10.0"));
        assert!(!glob_match("pc-q35-*", "pc-i440fx-10.0"));
    }
}
