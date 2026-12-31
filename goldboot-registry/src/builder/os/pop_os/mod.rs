use crate::builder::options::vm::{Cpus, Memory};
use anyhow::Result;
use serde::{Deserialize, Serialize};
use smart_default::SmartDefault;
use strum::Display;
use tracing::info;
use validator::Validate;

use crate::{
    builder::{
        Builder,
        options::{
            arch::Arch, hostname::Hostname, image_name::ImageName, iso::Iso, locale::Locale,
            minimum_size::MinimumSize, ntp::Ntp, packages::Packages, timezone::Timezone,
            unix_users::UnixUsers,
        },
        qemu::{OsCategory, QemuBuilder},
        sources::http_get,
    },
    enter, input, key, wait_text_ocr,
};

use super::{BuildImage, BuildOutput, install_from_live_system};
use crate::builder::prompt::Prompt;

/// Pop!\_OS is a Linux distribution developed by System76, based on Ubuntu.
///
/// Upstream: https://pop.system76.com
/// Maintainer: cilki
#[goldboot_macros::Os(architectures(Amd64))]
#[derive(Clone, Serialize, Deserialize, Validate, Debug, SmartDefault, goldboot_macros::Prompt)]
#[serde(default)]
pub struct PopOs {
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

    pub release: PopOsRelease,
    pub edition: PopOsEdition,
    #[serde(default)]
    pub hostname: Hostname,

    /// Primary user account (required by the Pop!_OS installer)
    #[serde(default)]
    pub user: PopOsUser,

    /// User accounts: `root`, whose password is set, and any others to create
    #[serde(default)]
    #[validate(nested)]
    #[default(UnixUsers::with_root("root"))]
    pub users: UnixUsers,

    /// Packages to install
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

    /// Install media. Defaults to the latest ISO of `release` and `edition`.
    pub iso: Option<Iso>,
}

/// The latest ISO of the default release and edition.
fn default_iso() -> Iso {
    Iso::with_sha256(
        "https://iso.pop-os.org/24.04/amd64/generic/29/pop-os_24.04_amd64_generic_29.iso",
        "49567ae95aedbfc0fd238893447df9b2dde3bc6eb7f28653257785a4a067d0b7",
    )
    .unwrap()
}

impl PopOs {
    /// The install media: the configured ISO, or else the latest one of the
    /// release and edition, looked up for any but the default.
    fn iso(&self) -> Result<Iso> {
        match (&self.iso, self.release, self.edition) {
            (Some(iso), _, _) => Ok(iso.clone()),
            (None, PopOsRelease::V24_04, PopOsEdition::Generic) => Ok(default_iso()),
            (None, release, edition) => fetch_pop_os_iso(release, edition),
        }
    }
}

/// A build of an ISO, as System76's build API describes it.
#[derive(Deserialize)]
struct PopOsBuild {
    url: String,
    sha_sum: String,
}

/// Find the latest ISO of a release and edition through System76's build API.
fn fetch_pop_os_iso(release: PopOsRelease, edition: PopOsEdition) -> Result<Iso> {
    let version = match release {
        PopOsRelease::V24_04 => "24.04",
        PopOsRelease::V22_04 => "22.04",
    };
    // 22.04 has no generic ISO; its "intel" one is for any non-NVIDIA graphics
    let channel = match (release, edition) {
        (PopOsRelease::V22_04, PopOsEdition::Generic) => "intel",
        (_, PopOsEdition::Generic) => "generic",
        (_, PopOsEdition::Nvidia) => "nvidia",
    };
    let build: PopOsBuild = serde_json::from_reader(http_get(&format!(
        "https://api.pop-os.org/builds/{version}/{channel}?arch=amd64"
    ))?)?;
    info!(url = build.url, "Using the latest Pop!_OS ISO");
    Iso::with_sha256(&build.url, &build.sha_sum)
}

impl BuildImage for PopOs {
    fn build(&self, worker: &Builder) -> Result<BuildOutput> {
        let mut qemu = QemuBuilder::new(worker, OsCategory::Linux)
            .with_iso(&self.iso()?)?
            // The ISO's GRUB sets a video mode on QEMU's standard VGA card
            // that it doesn't tell the kernel about, which garbles the screen
            .vga("virtio")
            .prepare_agent()?
            .start()?;

        #[rustfmt::skip]
        qemu.vnc.run(vec![
            // The boot menu starts its only entry after ten seconds. OCR takes
            // the O in the entry's `Pop_OS` for a zero.
            wait_text_ocr!("Install Pop"),
            // Start the live system without its desktop, which can take minutes
            // to come up without a GPU and then takes over the screen. The
            // `linux` command is the fourth line, after `setparams`, a blank
            // line, and `set gfxpayload`.
            input!("e"),
            wait_text_ocr!("(?i)setpar"),
            key!("down"),
            key!("down"),
            key!("down"),
            key!("end"),
            input!(" systemd.unit=multi-user.target"),
            key!("ctrl+x"),
            // Neither the login nor sudo asks the live user for a password
            wait_text_ocr!("login:"),
            enter!("pop-os"),
            wait_text_ocr!("pop-os@pop-os"),
            enter!("sudo -i"),
            wait_text_ocr!("root@pop-os"),
        ])?;
        install_from_live_system(
            qemu,
            concat!(include_str!("../live.sh"), include_str!("install.sh")),
            &self.hostname,
            &self.users,
            self.packages.as_ref().map_or(&[], |p| &p.0),
            Some((&self.locale, &self.timezone, &self.ntp)),
            &[
                ("GB_USERNAME", &self.user.username),
                ("GB_PASSWORD", &self.user.password),
            ],
        )
    }
}

/// The primary user account created by the Pop!_OS installer.
#[derive(Clone, Serialize, Deserialize, Validate, Debug, SmartDefault)]
pub struct PopOsUser {
    #[default("user".to_string())]
    pub username: String,
    #[default("changeme".to_string())]
    pub password: String,
}

impl Prompt for PopOsUser {}

#[derive(Clone, Copy, Serialize, Deserialize, Debug, Default, Display, goldboot_macros::Prompt)]
#[prompt("Choose Pop!_OS edition")]
pub enum PopOsEdition {
    /// Generic (Intel/AMD graphics)
    #[default]
    Generic,
    /// NVIDIA proprietary drivers
    Nvidia,
}

#[derive(Clone, Copy, Serialize, Deserialize, Debug, Default, Display, goldboot_macros::Prompt)]
#[prompt("Choose Pop!_OS release")]
pub enum PopOsRelease {
    /// 24.04 LTS (current)
    #[default]
    #[serde(rename = "24.04")]
    #[strum(serialize = "24.04 LTS")]
    V24_04,
    /// 22.04 LTS
    #[serde(rename = "22.04")]
    #[strum(serialize = "22.04 LTS")]
    V22_04,
}
