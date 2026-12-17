use crate::builder::options::vm::{Cpus, Memory};
use anyhow::{Context, Result, bail};
use goldboot_image::ImageArch;
use roniker::Secret;
use serde::{Deserialize, Serialize};
use smart_default::SmartDefault;
use std::{
    collections::HashMap,
    path::{Component, Path, PathBuf},
};
use tracing::info;
use validator::Validate;

use crate::{
    builder::{
        Builder,
        options::{
            arch::Arch, image_name::ImageName, iso::Iso, minimum_size::MinimumSize,
            partition_layout::PartitionLayout,
        },
        qemu::{GuestConnection, OsCategory, QemuBuilder},
        steps::{PostStep, PreStep},
    },
    enter, screenshot, wait, wait_text_ocr, wait_text_serial,
};

use super::{BuildImage, BuildOutput};
use crate::builder::prompt::{Prompt, Prompter};

/// Printed to the serial console once the install has succeeded.
const INSTALL_DONE: &str = "goldboot: nixos install complete";

/// The status (stable, beta, deprecated, ...) of every NixOS channel, as shown
/// on status.nixos.org.
const CHANNEL_STATUS_URL: &str = "https://prometheus.nixos.org/api/v1/query?query=channel_revision";

/// Find the minimal ISO of the latest stable NixOS release.
fn latest_iso(arch: ImageArch) -> Result<Iso> {
    let system = match arch {
        ImageArch::Amd64 => "x86_64-linux",
        ImageArch::Arm64 => "aarch64-linux",
        _ => bail!("NixOS has no install ISO for {arch:?}"),
    };

    // A release's channel exists while it's still in beta, so ask which one
    // is stable rather than taking the newest
    let status: serde_json::Value =
        serde_json::from_reader(reqwest::blocking::get(CHANNEL_STATUS_URL)?.error_for_status()?)?;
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
            "https://channels.nixos.org/{channel}/latest-nixos-minimal-{system}.iso"
        ))
        .send()?
        .error_for_status()?
        .url()
        .to_string();

    let sums = reqwest::blocking::get(format!("{url}.sha256"))?
        .error_for_status()?
        .text()?;
    let hash = sums
        .split_whitespace()
        .next()
        .filter(|hash| hash.len() == 64 && hash.chars().all(|c| c.is_ascii_hexdigit()))
        .with_context(|| format!("Invalid checksum file for {url}"))?;

    info!(channel, url, "Using the latest NixOS release");
    Ok(Iso {
        url: url.parse()?,
        checksum: Some(format!("sha256:{hash}")),
    })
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
pub struct Nix {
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

    /// Path to configuration.nix to install. It should import
    /// `./hardware-configuration.nix`, which `nixos-generate-config` writes
    /// during the build; without it the initrd lacks the drivers to find the
    /// root filesystem.
    #[default(ConfigurationPath("configuration.nix".parse().unwrap()))]
    pub configuration: ConfigurationPath,

    /// Install media. Defaults to the minimal ISO of the latest stable NixOS
    /// release, looked up when the build starts.
    pub iso: Option<Iso>,

    #[default(PartitionLayout::Uefi)]
    pub partition_layout: PartitionLayout,

    /// Files installed into the image outside the Nix store, readable only by
    /// root, from secret values that `goldboot edit` keeps encrypted in this
    /// file. Reference them from `configuration.nix` by path through the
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

impl BuildImage for Nix {
    fn build(&self, worker: &Builder) -> Result<BuildOutput> {
        let has_post_steps = !self.post_steps.is_empty();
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
        let public_key = qemu_builder.ssh_public_key()?;

        // The config drive (/dev/vdb) carries the configuration, the secrets,
        // and the goldboot public key used to reach the installed system over
        // SSH.
        let mut files = HashMap::from([
            (
                "configuration.nix".to_string(),
                self.configuration.load(&worker.context_dir)?,
            ),
            ("public_key".to_string(), public_key),
        ]);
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
        let mut qemu = qemu_builder.drive_files(files)?.start()?;

        let mut install = vec![
            "mkdir /goldboot".to_string(),
            "mount /dev/vdb /goldboot".into(),
        ];
        install.extend(self.partition_layout.mount_commands("/dev/vda"));
        install.extend([
            "nixos-generate-config --root /mnt".into(),
            "cp /goldboot/configuration.nix /mnt/etc/nixos/configuration.nix".into(),
        ]);
        // Before the install, whose activation reads them (e.g. a user's
        // hashedPasswordFile, which only applies when the user is created)
        install.extend(install_secrets);
        install.push("nixos-install --no-root-passwd".into());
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
                "{{ {}; }} 2>&1 | tee /dev/ttyS0",
                install.join(" && ")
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
        let loader = match self.arch.0 {
            ImageArch::Arm64 => "BOOTAA64.EFI",
            _ => "BOOTX64.EFI",
        };
        qemu.vnc.run(vec![enter!(format!(
            "efibootmgr -n $(efibootmgr -c -d /dev/vda -p 1 -L goldboot -l '\\EFI\\BOOT\\{loader}' \
             | awk '/ goldboot/{{print substr($1,5,4)}}'); reboot"
        ))])?;

        let mut ssh = qemu.ssh("root")?;
        for step in &self.post_steps {
            step.run(&mut ssh, &worker.context_dir)?;
        }

        // The build's key must not stay authorized in the image
        ssh.run("rm -f /root/.ssh/authorized_keys")?;
        qemu.shutdown(ssh, "poweroff")?;
        Ok(BuildOutput::default())
    }
}

#[derive(Clone, Serialize, Deserialize, Debug)]
pub struct ConfigurationPath(PathBuf);

impl ConfigurationPath {
    /// Read the configuration file from the context directory (pre-steps may
    /// have rendered or modified it there).
    fn load(&self, context_dir: &Path) -> Result<Vec<u8>> {
        if self.0.starts_with("http") {
            todo!()
        }

        Ok(std::fs::read(context_dir.join(&self.0))?)
    }
}

impl Prompt for ConfigurationPath {
    fn prompt(&mut self, _: &mut dyn Prompter) -> Result<()> {
        todo!()
    }
}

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
        Ok(ron::from_str(&format!(
            "NixSecret(path: {path:?}, value: Plaintext({plaintext:?}))"
        ))?)
    }

    fn config(value: &str) -> Result<crate::builder::os::OsConfig> {
        crate::builder::os::os_config_from_ron(&format!(
            r#"Nix(
                name: ImageName("nix"),
                arch: Arch(Amd64),
                minimum_size: MinimumSize("16G"),
                configuration: ConfigurationPath("configuration.nix"),
                partition_layout: Uefi,
                secrets: [NixSecret(path: "/var/lib/secrets/root", value: {value})],
            )"#
        ))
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

        let json = serde_json::to_string(&config)?;
        assert!(json.contains("/var/lib/secrets/root"), "{json}");
        assert!(!json.contains("hunter2"), "{json}");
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
