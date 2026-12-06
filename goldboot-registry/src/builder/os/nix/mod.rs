use crate::builder::options::vm::{Cpus, Memory};
use anyhow::{Context, Result, bail};
use goldboot_image::ImageArch;
use serde::{Deserialize, Serialize};
use smart_default::SmartDefault;
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
};
use tracing::info;
use validator::Validate;

use crate::{
    builder::{
        Builder,
        options::{
            arch::Arch, iso::Iso, minimum_size::MinimumSize, partition_layout::PartitionLayout,
        },
        qemu::{OsCategory, QemuBuilder},
        steps::{PostStep, PreStep},
    },
    enter, wait, wait_text_ocr, wait_text_serial,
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
pub struct Nix {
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

        // The config drive (/dev/vdb) carries the configuration and the
        // goldboot public key used to reach the installed system over SSH.
        let mut qemu = qemu_builder
            .drive_files(HashMap::from([
                (
                    "configuration.nix".to_string(),
                    self.configuration.load(&worker.context_dir)?,
                ),
                ("public_key".to_string(), public_key),
            ]))?
            .start()?;

        let mut install = vec![
            "mkdir /goldboot".to_string(),
            "mount /dev/vdb /goldboot".into(),
        ];
        install.extend(self.partition_layout.mount_commands("/dev/vda"));
        install.extend([
            "nixos-generate-config --root /mnt".into(),
            "cp /goldboot/configuration.nix /mnt/etc/nixos/configuration.nix".into(),
            "nixos-install --no-root-passwd".into(),
        ]);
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
        ])?;

        if !has_post_steps {
            qemu.save_final_screenshot();
            qemu.vnc.run(vec![enter!("poweroff")])?;
            qemu.shutdown_wait()?;
            return Ok(BuildOutput::default());
        }

        // Post-steps run against the installed system, so boot into it
        qemu.vnc.run(vec![enter!("reboot")])?;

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
