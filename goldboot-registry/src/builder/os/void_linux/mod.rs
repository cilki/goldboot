use anyhow::Result;
use serde::{Deserialize, Serialize};
use smart_default::SmartDefault;
use strum::Display;
use validator::Validate;

use crate::{
    builder::{
        Builder,
        options::{
            hostname::Hostname,
            image_name::ImageName,
            iso::Iso,
            locale::Locale,
            minimum_size::MinimumSize,
            ntp::Ntp,
            packages::Packages,
            timezone::Timezone,
            unix_users::UnixUsers,
            vm::{Cpus, Memory},
        },
        qemu::{OsCategory, QemuBuilder},
    },
    enter, wait, wait_text_ocr,
};

use super::{BuildImage, BuildOutput, install_from_live_system};

/// Void Linux is an independent rolling distribution with the runit init
/// system and the XBPS package manager.
///
/// Upstream: https://voidlinux.org
/// Maintainer: cilki
#[goldboot_macros::Os(architectures(Amd64))]
#[derive(Clone, Serialize, Deserialize, Validate, Debug, SmartDefault, goldboot_macros::Prompt)]
#[serde(default)]
pub struct VoidLinux {
    /// Name of the image this element is built into. Elements that share a
    /// name become one multiboot image.
    pub name: ImageName,

    pub minimum_size: MinimumSize,

    /// Virtual CPUs of the VM that builds the image
    #[serde(default)]
    pub cpus: Cpus,

    /// Memory of the VM that builds the image
    #[serde(default)]
    pub memory: Memory,

    /// The C library of the installed system
    pub libc: VoidLinuxLibc,

    #[serde(default)]
    pub hostname: Hostname,

    /// User accounts: `root`, whose password is set, and any others to
    /// create. The ones with `sudo` join the `wheel` group.
    #[serde(default)]
    #[validate(nested)]
    #[default(UnixUsers::with_root("root"))]
    pub users: UnixUsers,

    /// Packages to install
    pub packages: Option<Packages>,

    /// System timezone
    #[serde(default)]
    pub timezone: Timezone,

    /// Locale and keyboard settings. With musl, only the keyboard is set.
    #[serde(default)]
    pub locale: Locale,

    /// Enable NTP time synchronization
    #[serde(default)]
    pub ntp: Ntp,

    /// Install media: a glibc `base` live ISO, which installs either libc.
    /// Defaults to the latest one.
    pub iso: Option<Iso>,
}

/// The latest live ISO. Void rarely makes new ones.
fn default_iso() -> Iso {
    Iso {
        url: "https://repo-default.voidlinux.org/live/20250202/void-live-x86_64-20250202-base.iso"
            .parse()
            .unwrap(),
        checksum: Some(
            "sha256:0f7439f500740f62dd18972cae448cec7d8a85032c7eb8f1bf946100d9a92161".to_string(),
        ),
    }
}

impl BuildImage for VoidLinux {
    fn build(&self, worker: &Builder) -> Result<BuildOutput> {
        let mut qemu = QemuBuilder::new(worker, OsCategory::Linux)
            .with_iso(&self.iso.clone().unwrap_or_else(default_iso))?
            .prepare_agent()?
            .start()?;

        #[rustfmt::skip]
        qemu.vnc.run(vec![
            // The boot menu goes on by itself
            wait_text_ocr!("login:"),
            enter!("root"),
            // OCR reads this console's font unreliably
            wait_text_ocr!("(?i)pass.*:"),
            enter!("voidlinux"),
            wait!(3),
            // Root's shell only prompts with `#`, which OCR takes for an H
            enter!("exec bash"),
            wait_text_ocr!("bash-"),
        ])?;
        let lang = format!("{}.{}", self.locale.language, self.locale.encoding);
        install_from_live_system(
            qemu,
            include_bytes!("install.sh"),
            &self.hostname,
            &self.users,
            self.packages.as_ref().map_or(&[], |p| &p.0),
            &[
                ("GB_LIBC", &self.libc.to_string()),
                ("GB_KEYBOARD", &self.locale.keyboard),
                ("GB_LANG", &lang),
                ("GB_TIMEZONE", &self.timezone.0),
                ("GB_NTP", &self.ntp.0.to_string()),
            ],
        )
    }
}

#[derive(Clone, Copy, Serialize, Deserialize, Debug, Default, Display, goldboot_macros::Prompt)]
#[prompt("Choose Void Linux C library")]
pub enum VoidLinuxLibc {
    #[default]
    #[strum(serialize = "glibc")]
    Glibc,
    #[strum(serialize = "musl")]
    Musl,
}
