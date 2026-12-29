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
    enter, key, wait, wait_text_ocr,
};

use super::{BuildImage, BuildOutput, install_from_live_system};

/// openSUSE is a community distribution sponsored by SUSE: Tumbleweed is its
/// rolling release, and Leap its regular one, made from SUSE Linux Enterprise.
///
/// The image is installed with zypper instead of openSUSE's installer, on ext4
/// instead of Btrfs with snapshots. Like a system the installer made, it
/// enforces SELinux, and starts through the boot loader that openSUSE signs for
/// Secure Boot.
///
/// Upstream: https://www.opensuse.org
/// Maintainer: cilki
#[goldboot_macros::Os(architectures(Amd64))]
#[derive(Clone, Serialize, Deserialize, Validate, Debug, SmartDefault, goldboot_macros::Prompt)]
#[serde(default)]
pub struct OpenSuse {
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

    pub release: OpenSuseRelease,

    #[serde(default)]
    pub hostname: Hostname,

    /// User accounts: `root`, whose password is set, and any others to
    /// create. The ones with `sudo` join the `wheel` group.
    #[serde(default)]
    #[validate(nested)]
    #[default(UnixUsers::with_root("root"))]
    pub users: UnixUsers,

    /// Packages to install on top of a minimal system. Patterns are packages
    /// too, e.g. `patterns-kde-kde` for a desktop.
    pub packages: Option<Packages>,

    /// System timezone
    #[serde(default)]
    pub timezone: Timezone,

    /// Locale and keyboard settings
    #[serde(default)]
    pub locale: Locale,

    /// Enable NTP time synchronization
    #[serde(default)]
    pub ntp: Ntp,

    /// Install media: a Tumbleweed `Rescue-CD` live ISO, which installs every
    /// release. Defaults to the latest one.
    pub iso: Option<Iso>,
}

impl OpenSuse {
    /// The install media: the configured ISO, or else the latest snapshot's,
    /// which is looked up because the mirrors only keep that one.
    fn iso(&self) -> Result<Iso> {
        if let Some(iso) = &self.iso {
            return Ok(iso.clone());
        }
        Iso::newest_in(
            "https://download.opensuse.org/tumbleweed/iso",
            "openSUSE-Tumbleweed-Rescue-CD-x86_64-Current.iso.sha256",
            "openSUSE-Tumbleweed-Rescue-CD-x86_64-Snapshot",
            "-Media.iso",
        )
    }
}

impl BuildImage for OpenSuse {
    fn build(&self, worker: &Builder) -> Result<BuildOutput> {
        let mut qemu = QemuBuilder::new(worker, OsCategory::Linux)
            .with_iso(&self.iso()?)?
            .prepare_agent()?
            .start()?;

        // The live system logs in to its desktop by itself. Once it's up (so
        // it no longer takes over the screen), switch to a text console,
        // where root needs no password.
        #[rustfmt::skip]
        qemu.vnc.run(vec![
            wait_text_ocr!("File System"),
            wait!(20),
            key!("ctrl+alt+f3"),
            wait_text_ocr!("login:"),
            enter!("root"),
            wait_text_ocr!("Have a lot of fun"),
            // The live system's firewall keeps the build from the agent
            enter!("systemctl stop firewalld"),
        ])?;
        let lang = format!("{}.{}", self.locale.language, self.locale.encoding);
        install_from_live_system(
            qemu,
            include_bytes!("install.sh"),
            &self.hostname,
            &self.users,
            self.packages.as_ref().map_or(&[], |p| &p.0),
            &[
                ("GB_RELEASE", &self.release.to_string()),
                ("GB_KEYBOARD", &self.locale.keyboard),
                ("GB_LANG", &lang),
                ("GB_TIMEZONE", &self.timezone.0),
                ("GB_NTP", &self.ntp.0.to_string()),
            ],
        )
    }
}

#[derive(Clone, Copy, Serialize, Deserialize, Debug, Default, Display, goldboot_macros::Prompt)]
#[prompt("Choose openSUSE release")]
pub enum OpenSuseRelease {
    /// The rolling release
    #[default]
    #[strum(serialize = "tumbleweed")]
    Tumbleweed,
    #[strum(serialize = "16.1")]
    Leap16_1,
    #[strum(serialize = "16.0")]
    Leap16_0,
}
