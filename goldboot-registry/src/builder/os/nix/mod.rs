use crate::builder::options::vm::{Cpus, Memory};
use anyhow::{Context, Result, bail};
use goldboot_image::ImageArch;
use roniker::Secret;
use serde::{Deserialize, Serialize};
use smart_default::SmartDefault;
use std::{
    collections::HashMap,
    path::{Component, Path, PathBuf},
    time::Duration,
};
use tracing::{info, warn};
use validator::{Validate, ValidationError};
use walkdir::WalkDir;

use crate::{
    builder::{
        Builder,
        alloy::fallback_boot_file,
        options::{
            arch::Arch, image_name::ImageName, iso::Iso, minimum_size::MinimumSize,
            partition_layout::PartitionLayout,
        },
        qemu::{GuestConnection, OsCategory, QemuBuilder, serial_tty},
        sources::http_get,
        steps::{PostStep, PreStep},
    },
    enter, screenshot, wait, wait_text_ocr, wait_text_serial,
};

use super::{BuildImage, BuildOutput};
use crate::builder::prompt::{Prompt, Prompter};

/// The disk of the build VM, which is on NVMe (see `DiskBus::for_os`).
const DISK: &str = "/dev/nvme0n1";

/// Printed to the serial console once the install has succeeded.
const INSTALL_DONE: &str = "goldboot: nixos install complete";

/// How long the installed system gets to ask for the passphrase of its root
/// filesystem, which takes minutes when the build VM is emulated.
const PASSPHRASE_TIMEOUT: Duration = Duration::from_secs(10 * 60);

/// The status (stable, beta, deprecated, ...) of every NixOS channel, as shown
/// on status.nixos.org.
const CHANNEL_STATUS_URL: &str = "https://prometheus.nixos.org/api/v1/query?query=channel_revision";

/// Find the minimal ISO of the latest stable NixOS release.
fn latest_iso(arch: ImageArch) -> Result<Iso> {
    let arch = arch.gnu_name();

    // A release's channel exists while it's still in beta, so ask which one
    // is stable rather than taking the newest
    let status: serde_json::Value = serde_json::from_reader(http_get(CHANNEL_STATUS_URL)?)?;
    let channel = status["data"]["result"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|result| &result["metric"])
        .filter(|metric| metric["status"] == "stable" && metric["variant"] == "primary")
        .filter_map(|metric| metric["channel"].as_str())
        .filter(|channel| channel.starts_with("nixos-"))
        .max()
        .context("No stable NixOS channel listed")?;

    // The channel's latest link redirects to the ISO of its current revision.
    // Use that URL so the cache keeps one copy per revision.
    let url = reqwest::blocking::Client::new()
        .head(format!(
            "https://channels.nixos.org/{channel}/latest-nixos-minimal-{arch}-linux.iso"
        ))
        .send()?
        .error_for_status()?
        .url()
        .to_string();

    info!(channel, url, "Using the latest NixOS release");
    Iso::listed_in(&url, &format!("{url}.sha256"))
}

/// NixOS is a free and open source Linux distribution based on the Nix package
/// manager. NixOS uses an immutable design and an atomic update model. Its use
/// of a declarative configuration system allows reproducibility and
/// portability.
///
/// Upstream: https://www.nixos.org
/// Maintainer: cilki
#[goldboot_macros::Os(architectures(Amd64, Arm64))]
#[derive(Clone, Serialize, Deserialize, Validate, Debug, SmartDefault, goldboot_macros::Prompt)]
#[serde(default)]
#[validate(schema(function = "validate_nixos"))]
pub struct NixOs {
    /// Name of the image this element is built into. Elements that share a
    /// name become one multiboot image.
    pub name: ImageName,

    pub arch: Arch,
    pub minimum_size: MinimumSize,

    /// Virtual CPUs of the VM that builds the image
    #[serde(default)]
    pub cpus: Cpus,

    /// Memory of the VM that builds the image
    #[serde(default)]
    pub memory: Memory,

    /// Path to the configuration.nix to install, for a system that isn't
    /// built from a `flake`. Defaults to `configuration.nix`. It should
    /// import `./hardware-configuration.nix`, which `nixos-generate-config`
    /// writes during the build; without it the initrd lacks the drivers to
    /// find the root filesystem.
    pub configuration: Option<ConfigurationPath>,

    /// The flake to install the system from, as `<path>#<name>`: the
    /// directory of the flake, relative to this file, and the one of its
    /// `nixosConfigurations` to install. The directory has to be in the
    /// context directory of the build (`goldboot build -f <config>` builds a
    /// config that is further down in it).
    ///
    /// Nothing is generated for a flake, so its configuration has to mount
    /// the filesystems the build makes, by their labels (`boot_label` at
    /// `/boot` and `root_label` at `/`), and nothing is written to
    /// `/etc/nixos`. With the `UefiLuks` layout it also has to open the
    /// encrypted partition, which is labeled `luks`. The VMs that build and
    /// test images have an NVMe disk, which the initrd's default modules
    /// support.
    pub flake: Option<FlakeRef>,

    /// Label of the filesystem of the EFI system partition
    #[default(FsLabel("boot".to_string()))]
    pub boot_label: FsLabel,

    /// Label of the root filesystem
    #[default(FsLabel("nixos".to_string()))]
    pub root_label: FsLabel,

    /// Install media. Defaults to the minimal ISO of the latest stable NixOS
    /// release, looked up when the build starts.
    pub iso: Option<Iso>,

    #[validate(nested)]
    #[default(PartitionLayout::Uefi)]
    pub partition_layout: PartitionLayout,

    /// Files installed into the image outside the Nix store, readable only by
    /// root, from secret values that `goldboot edit` keeps encrypted in this
    /// file. Reference them from the configuration by path through the
    /// options that take a file (`hashedPasswordFile`, `environmentFile`,
    /// ...), so no secret ends up in the world-readable store and the same
    /// configuration works on a machine where the files got there some other
    /// way (by hand, agenix, sops-nix).
    #[serde(default)]
    pub secrets: Vec<NixSecret>,

    /// Steps that run on the host before the VM boots (e.g. rendering the
    /// configuration from a template).
    #[serde(default)]
    pub pre_steps: Vec<PreStep>,

    /// Steps that run over SSH against the installed system after the build
    /// completes. Requires the installed system to run sshd (the example's
    /// `configuration.nix` enables `services.openssh`).
    #[serde(default)]
    pub post_steps: Vec<PostStep>,
}

/// Check what `Validate` has no attribute for.
fn validate_nixos(os: &NixOs) -> std::result::Result<(), ValidationError> {
    let check = || -> Result<()> {
        if let Some(flake) = &os.flake {
            if os.configuration.is_some() {
                bail!("`configuration` and `flake` each say what to install; set only one");
            }
            flake.parse()?;
        }
        os.boot_label.check("boot_label", 11)?;
        os.root_label.check("root_label", 16)
    };
    check().map_err(|e| ValidationError::new("nixos").with_message(format!("{e:#}").into()))
}

impl BuildImage for NixOs {
    fn build(&self, worker: &Builder) -> Result<BuildOutput> {
        let has_post_steps = !self.post_steps.is_empty();

        // The config drive (/dev/vda) carries the configuration, the secrets,
        // the passphrase of an encrypted root, and the goldboot public key
        // used to reach the installed system over SSH. What comes from the
        // build context is read first, so that a missing file is noticed
        // before the install media is downloaded.
        let mut files = HashMap::new();

        // What puts the configuration in place, and what installs it
        let (configure, nixos_install) = match &self.flake {
            Some(flake) => {
                let (_, name) = flake.parse()?;
                // As an archive, since FAT has no file modes
                files.insert(
                    "flake.tar".to_string(),
                    flake.archive(
                        &worker.context_root,
                        &worker.context_dir,
                        &worker.config_path,
                    )?,
                );
                (
                    vec![
                        "mkdir /tmp/flake".to_string(),
                        "tar -xf /goldboot/flake.tar -C /tmp/flake".into(),
                    ],
                    // A system that comes from a flake has no use for the
                    // channel of the install media. Unlike for a
                    // configuration.nix, build logs are only printed on
                    // request, and without them a long build looks like a
                    // stuck one to the serial wait.
                    format!(
                        "nixos-install --no-root-passwd --no-channel-copy \
                         --log-format raw-with-logs --flake {}",
                        shell_quote(&format!("/tmp/flake#{name}"))
                    ),
                )
            }
            None => {
                let configuration = match &self.configuration {
                    Some(configuration) => configuration.clone(),
                    None => ConfigurationPath(PathBuf::from("configuration.nix")),
                };
                files.insert(
                    "configuration.nix".to_string(),
                    configuration.load(&worker.context_dir)?,
                );
                (
                    vec![
                        "nixos-generate-config --root /mnt".to_string(),
                        "cp /goldboot/configuration.nix /mnt/etc/nixos/configuration.nix".into(),
                    ],
                    "nixos-install --no-root-passwd".to_string(),
                )
            }
        };
        let mut install_secrets = Vec::new();
        for (i, nix_secret) in self.secrets.iter().enumerate() {
            // Numbered names, since FAT can't hold every file name
            let name = format!("secrets/{i}");
            files.insert(name.clone(), nix_secret.load()?);
            install_secrets.push(format!(
                "install -D -m 0400 -o root -g root /goldboot/{name} {}",
                shell_quote(&format!("/mnt{}", nix_secret.path.display()))
            ));
        }

        // A file, because typed into a command it would need quoting, and only
        // what the keyboard has could be typed
        let passphrase = self.partition_layout.passphrase();
        if let Some(passphrase) = passphrase {
            files.insert("passphrase".to_string(), passphrase.into());
        }

        let iso = match &self.iso {
            Some(iso) => iso.clone(),
            None => latest_iso(self.arch.0)?,
        };

        // TODO enable serial instead of VNC
        let qemu_builder = QemuBuilder::new(worker, OsCategory::Linux)
            .with_iso(&iso)?
            // Forward the host SSH port to the installed system's sshd so
            // post-steps can connect after the VM reboots.
            .forward_ssh(22);
        files.insert("public_key".to_string(), qemu_builder.ssh_public_key()?);
        let mut qemu = qemu_builder.drive_files(files)?.start()?;

        let mut install = vec![
            "mkdir /goldboot".to_string(),
            "mount /dev/vda /goldboot".into(),
        ];
        install.extend(self.partition_layout.mount_commands(
            DISK,
            &self.boot_label.0,
            &self.root_label.0,
            "/goldboot/passphrase",
        ));
        install.extend(configure);
        // Before the install, whose activation reads them (e.g. a user's
        // hashedPasswordFile, which only applies when the user is created)
        install.extend(install_secrets);
        install.push(nixos_install);
        if has_post_steps {
            // Authorize the goldboot key for root so post-steps can run
            // against the installed system over SSH.
            install.extend([
                "mkdir -p /mnt/root/.ssh".into(),
                "cp /goldboot/public_key /mnt/root/.ssh/authorized_keys".into(),
                "chmod 700 /mnt/root/.ssh".into(),
                "chmod 600 /mnt/root/.ssh/authorized_keys".into(),
            ]);
        }
        install.extend(["umount /goldboot".into(), format!("echo '{INSTALL_DONE}'")]);

        qemu.vnc.run(vec![
            wait!(15),
            wait_text_ocr!("nixos login: nixos .automatic login."),
            enter!("sudo su -"),
            // Run the install as one chain so it stops at the first failure,
            // and mirror its output to the serial port so we can wait for it
            // without OCR (and see why it failed).
            enter!(format!(
                "{{ {}; }} 2>&1 | tee {}",
                install.join(" && "),
                serial_tty(self.arch.0)
            )),
            wait_text_serial!(INSTALL_DONE),
            screenshot!(),
        ])?;

        if !has_post_steps {
            qemu.vnc.run(vec![enter!("poweroff")])?;
            qemu.shutdown_wait()?;
            return Ok(BuildOutput::default());
        }

        // Post-steps run against the installed system, so boot into it. The
        // install only registers a boot entry if the configuration sets
        // `boot.loader.efi.canTouchEfiVariables`, and the firmware would
        // otherwise go back to the ISO, so boot the removable-media loader
        // next
        let loader = fallback_boot_file(self.arch.0)?;
        qemu.vnc.run(vec![enter!(format!(
            "efibootmgr -n $(efibootmgr -c -d {DISK} -p 1 -L goldboot -l '\\EFI\\BOOT\\{loader}' \
             | awk '/ goldboot/{{print substr($1,5,4)}}'); reboot"
        ))])?;
        if let Some(passphrase) = passphrase {
            // A configuration can have the system find its key by itself. It
            // never asks then, and is up well before this gives up.
            if let Err(error) = qemu
                .vnc
                .answer("assphrase for", passphrase, PASSPHRASE_TIMEOUT)
            {
                warn!("The installed system didn't ask for its LUKS passphrase: {error:#}");
            }
        }

        let mut ssh = qemu.ssh("root")?;
        for step in &self.post_steps {
            step.run(&mut ssh, &worker.context_dir)?;
        }

        // The build's key must not stay authorized in the image
        ssh.run("rm -f /root/.ssh/authorized_keys")?;
        match passphrase {
            Some(_) => qemu.shutdown_live(ssh, "poweroff")?,
            None => qemu.shutdown(ssh, "poweroff")?,
        }
        Ok(BuildOutput::default())
    }
}

#[derive(Clone, Serialize, Deserialize, Debug)]
pub struct ConfigurationPath(PathBuf);

impl ConfigurationPath {
    /// Read the configuration file from the context directory (pre-steps may
    /// have rendered or modified it there).
    fn load(&self, context_dir: &Path) -> Result<Vec<u8>> {
        std::fs::read(context_dir.join(&self.0)).with_context(|| {
            format!(
                "Failed to read the NixOS configuration '{}', which has to be in the build \
                 context (its path is relative to the config)",
                self.0.display()
            )
        })
    }
}

impl Prompt for ConfigurationPath {}

/// A flake in the build context and one of its NixOS configurations, as
/// `<path>#<name>`.
#[derive(Clone, Serialize, Deserialize, Debug)]
pub struct FlakeRef(String);

impl FlakeRef {
    /// The directory of the flake, relative to the config, and the name of
    /// the NixOS configuration.
    fn parse(&self) -> Result<(&Path, &str)> {
        let Some((path, name)) = self.0.rsplit_once('#') else {
            bail!(
                "the flake '{}' doesn't name a NixOS configuration; write it as `<path>#<name>`",
                self.0
            );
        };
        // The build types the name into a shell
        if name.is_empty()
            || !name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "._-".contains(c))
        {
            bail!(
                "the NixOS configuration of the flake '{}' must be named with letters, digits, \
                 '.', '_' and '-'",
                self.0
            );
        }
        if path.contains(':') {
            bail!(
                "the flake '{}' is not a path: only a flake in the build context can be installed",
                self.0
            );
        }
        Ok((Path::new(if path.is_empty() { "." } else { path }), name))
    }

    /// Archive the directory of the flake as it is in the build's context
    /// at `context_root` (pre-steps may have changed it there). `config` is
    /// the config being built and `context_dir` its directory.
    fn archive(&self, context_root: &Path, context_dir: &Path, config: &Path) -> Result<Vec<u8>> {
        let (path, _) = self.parse()?;
        let root = context_root.canonicalize()?;
        let dir = context_dir
            .join(path)
            .canonicalize()
            .ok()
            .filter(|dir| dir.starts_with(&root))
            .with_context(|| {
                format!(
                    "the flake at '{}' is not in the build context; build from a directory that \
                     holds both it and the config, with `goldboot build -f <config>`",
                    path.display()
                )
            })?;
        if !dir.join("flake.nix").is_file() {
            bail!("there is no flake.nix at '{}'", path.display());
        }

        // The config stays out: the flake is copied into the Nix store of
        // the image, which everyone can read, and the config has its secrets
        // in plaintext
        let config = config.canonicalize().ok();

        let mut archive = tar::Builder::new(Vec::new());
        archive.follow_symlinks(false);
        // Only what a flake keeps of a file: its content and whether it's
        // executable
        archive.mode(tar::HeaderMode::Deterministic);
        append_tree(&mut archive, &dir, config.as_deref())
            .with_context(|| format!("failed to archive the flake at '{}'", path.display()))?;
        Ok(archive.into_inner()?)
    }
}

impl Prompt for FlakeRef {}

/// Add everything in a directory to an archive, except the file at `skip`.
fn append_tree(archive: &mut tar::Builder<Vec<u8>>, dir: &Path, skip: Option<&Path>) -> Result<()> {
    for entry in WalkDir::new(dir).min_depth(1).sort_by_file_name() {
        let entry = entry?;
        let path = entry.path();
        if Some(path) != skip {
            archive.append_path_with_name(path, path.strip_prefix(dir)?)?;
        }
    }
    Ok(())
}

/// The label of a filesystem the build makes.
#[derive(Clone, Serialize, Deserialize, Debug)]
pub struct FsLabel(String);

impl FsLabel {
    /// Check that the label fits its filesystem, which takes `max`
    /// characters, and the shell command that makes it.
    fn check(&self, field: &str, max: usize) -> Result<()> {
        if self.0.is_empty()
            || self.0.len() > max
            || !self
                .0
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
        {
            bail!(
                "`{field}` must be 1-{max} letters, digits, '_' and '-', but is '{}'",
                self.0
            );
        }
        Ok(())
    }
}

impl Prompt for FsLabel {}

/// A file to install into the image, from a secret value.
#[derive(Clone, Serialize, Deserialize, Debug, PartialEq)]
pub struct NixSecret {
    /// Absolute path of the file in the installed system, outside `/nix`
    pub path: PathBuf,

    /// The file's contents: `Plaintext("...")`, which `goldboot edit` turns
    /// into `Encrypted("...")`
    pub value: Secret,
}

impl NixSecret {
    /// Check the path and return the file's contents.
    fn load(&self) -> Result<Vec<u8>> {
        let path = self
            .path
            .to_str()
            .with_context(|| format!("Secret path {:?} is not UTF-8", self.path))?;
        if !self.path.is_absolute()
            || self.path.components().any(|c| c == Component::ParentDir)
            || self.path.starts_with("/nix")
            || self.path == Path::new("/")
        {
            bail!("Secret path {path:?} must be absolute, outside /nix, and without '..'");
        }
        Ok(self.value.expose().clone().into_bytes())
    }
}

impl Prompt for Vec<NixSecret> {
    fn prompt(&mut self, _: &mut dyn Prompter) -> Result<()> {
        Ok(())
    }
}

/// Quote a string for a POSIX shell.
fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn secret(path: &str, plaintext: &str) -> Result<NixSecret> {
        Ok(roniker::ron_options().from_str(&format!(
            "NixSecret(path: {path:?}, value: Plaintext({plaintext:?}))"
        ))?)
    }

    fn config(value: &str) -> Result<crate::builder::os::OsConfig> {
        crate::builder::os::os_config_from_ron(&format!(
            r#"NixOs(
                name: "nix",
                arch: Amd64,
                minimum_size: "16G",
                configuration: "configuration.nix",
                partition_layout: Uefi,
                secrets: [NixSecret(path: "/var/lib/secrets/root", value: {value})],
            )"#
        ))
    }

    /// A flake config with the given fields.
    fn flake_config(fields: &str) -> Result<crate::builder::os::OsConfig> {
        crate::builder::os::os_config_from_ron(&format!(r#"NixOs(name: "nix", {fields})"#))
    }

    #[test]
    fn flake_configs_are_checked() -> Result<()> {
        flake_config(r#"flake: "../..#host-1.example""#)?
            .0
            .os_validate()?;
        flake_config(r##"flake: "#host", boot_label: "NIXBOOT", root_label: "NIXROOT""##)?
            .0
            .os_validate()?;
        // A configuration.nix is still what's installed without one
        flake_config(r#"configuration: "other.nix""#)?
            .0
            .os_validate()?;

        for (fields, message) in [
            (
                r#"flake: ".#host", configuration: "configuration.nix""#,
                "set only one",
            ),
            (r#"flake: ".""#, "doesn't name a NixOS configuration"),
            (r#"flake: ".#""#, "must be named"),
            (r#"flake: ".#a host""#, "must be named"),
            (r#"flake: "github:example/hosts#host""#, "is not a path"),
            (r#"boot_label: "TWELVE_CHARS""#, "`boot_label` must be"),
            (r#"root_label: "two words""#, "`root_label` must be"),
            (r#"root_label: """#, "`root_label` must be"),
            (
                r#"partition_layout: UefiLuks(passphrase: "")"#,
                "LUKS passphrase must be",
            ),
        ] {
            let error = flake_config(fields)?
                .0
                .os_validate()
                .unwrap_err()
                .to_string();
            assert!(error.contains(message), "{fields}: {error}");
        }
        Ok(())
    }

    #[test]
    fn flake_is_archived_without_the_config() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;

        let context = tempfile::tempdir()?;
        let root = context.path().join("context");
        let host = root.join("hosts/one");
        std::fs::create_dir_all(&host)?;
        std::fs::write(root.join("flake.nix"), "{ }")?;
        std::fs::write(host.join("goldboot.ron"), "secrets")?;
        std::fs::write(host.join("script"), "#!/bin/sh")?;
        std::fs::set_permissions(host.join("script"), std::fs::Permissions::from_mode(0o755))?;
        std::os::unix::fs::symlink("script", host.join("link"))?;
        std::fs::write(context.path().join("flake.nix"), "{ }")?;

        let archive = |flake: &str| {
            FlakeRef(flake.to_string()).archive(&root, &host, &host.join("goldboot.ron"))
        };

        let unpacked = tempfile::tempdir()?;
        tar::Archive::new(archive("../..#one")?.as_slice()).unpack(unpacked.path())?;
        assert!(unpacked.path().join("flake.nix").is_file());
        assert!(!unpacked.path().join("hosts/one/goldboot.ron").exists());
        let script = unpacked.path().join("hosts/one/script");
        assert_eq!(script.metadata()?.permissions().mode() & 0o777, 0o755);
        assert_eq!(
            std::fs::read_link(unpacked.path().join("hosts/one/link"))?,
            Path::new("script")
        );

        // A flake has to be a directory of the context with a flake.nix
        let error = archive("../../..#one").unwrap_err().to_string();
        assert!(error.contains("not in the build context"), "{error}");
        let error = archive("missing#one").unwrap_err().to_string();
        assert!(error.contains("not in the build context"), "{error}");
        let error = archive(".#one").unwrap_err().to_string();
        assert!(error.contains("no flake.nix"), "{error}");
        Ok(())
    }

    #[test]
    fn secret_loads() -> Result<()> {
        let value = secret("/var/lib/secrets/root", "$6$hash")?.load()?;
        assert_eq!(value, b"$6$hash");
        Ok(())
    }

    #[test]
    fn secret_paths_are_checked() -> Result<()> {
        for path in ["relative", "/", "/nix/store/x", "/etc/../nix/x"] {
            assert!(secret(path, "x")?.load().is_err(), "{path}");
        }
        Ok(())
    }

    #[test]
    fn shell_quote_escapes_quotes() {
        assert_eq!(shell_quote("/mnt/a b"), "'/mnt/a b'");
        assert_eq!(shell_quote("/mnt/it's"), r"'/mnt/it'\''s'");
    }

    /// The registry writes configs out (into the record that decides whether
    /// checkpoints still apply, and into API responses), and that must never
    /// take a secret with it.
    #[test]
    fn secrets_are_not_serialized() -> Result<()> {
        let config = config(r#"Plaintext("hunter2")"#)?;
        let ron = config.0.serialize_ron(&ron::ser::PrettyConfig::default())?;
        assert!(ron.contains("/var/lib/secrets/root"), "{ron}");
        assert!(!ron.contains("hunter2"), "{ron}");
        Ok(())
    }

    /// The client decrypts a config before it uploads it, so an encrypted
    /// secret that gets here is one the registry can do nothing with.
    #[test]
    fn encrypted_secret_is_refused() {
        let err = config(r#"Encrypted("YWdlLWVuY3J5cHRpb24ub3JnL3YxCg==")"#).unwrap_err();
        assert!(err.to_string().contains("secret is encrypted"), "{err}");

        let err = config(r#""hunter2""#).unwrap_err();
        assert!(!err.to_string().contains("hunter2"), "{err}");
    }
}
