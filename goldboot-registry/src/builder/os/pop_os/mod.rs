use crate::builder::options::vm::{Cpus, Memory};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use smart_default::SmartDefault;
use strum::{Display, EnumIter, IntoEnumIterator};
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
        qemu::{GuestConnection, OsCategory, QemuBuilder},
    },
    enter, key, wait, wait_text_ocr,
};

use super::{BuildImage, BuildOutput};
use crate::builder::prompt::{Prompt, Prompter, select_from};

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
    Iso {
        url: "https://iso.pop-os.org/24.04/amd64/generic/29/pop-os_24.04_amd64_generic_29.iso"
            .parse()
            .unwrap(),
        checksum: Some(
            "sha256:49567ae95aedbfc0fd238893447df9b2dde3bc6eb7f28653257785a4a067d0b7".to_string(),
        ),
    }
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
    let build: PopOsBuild = serde_json::from_reader(
        reqwest::blocking::get(format!(
            "https://api.pop-os.org/builds/{version}/{channel}?arch=amd64"
        ))?
        .error_for_status()?,
    )?;
    info!(url = build.url, "Using the latest Pop!_OS ISO");
    Ok(Iso {
        url: build.url.parse()?,
        checksum: Some(format!("sha256:{}", build.sha_sum)),
    })
}

impl BuildImage for PopOs {
    fn build(&self, worker: &Builder) -> Result<BuildOutput> {
        let mut qemu = QemuBuilder::new(worker, OsCategory::Linux)
            .with_iso(&self.iso()?)?
            .prepare_agent()?
            .start()?;

        // The live session logs in to its desktop by itself. Once it's up
        // (so it no longer takes over the screen), switch to a text console
        // and log in as the live user, who needs no password for sudo.
        #[rustfmt::skip]
        qemu.vnc.run(vec![
            wait!(90),
            key!("ctrl+alt+f3"),
            wait_text_ocr!("login:"),
            enter!("pop-os"),
            wait_text_ocr!("pop-os@pop-os"),
            enter!("sudo -i"),
            wait_text_ocr!("root@pop-os"),
        ])?;
        qemu.start_agent()?;
        let mut agent = qemu.agent()?;

        let users: Vec<String> = self
            .users
            .others()
            .map(|u| {
                format!(
                    "{}:{}:{}",
                    u.username,
                    u.password.expose(),
                    u8::from(u.sudo)
                )
            })
            .collect();
        let packages = self
            .packages
            .as_ref()
            .map(|p| p.0.join(" "))
            .unwrap_or_default();
        let lang = format!("{}.{}", self.locale.language, self.locale.encoding);
        agent
            .upload_run(
                include_bytes!("install.sh"),
                vec![
                    ("GB_HOSTNAME", &self.hostname.0),
                    ("GB_KEYBOARD", &self.locale.keyboard),
                    ("GB_LANG", &lang),
                    ("GB_TIMEZONE", &self.timezone.0),
                    ("GB_USERNAME", &self.user.username),
                    ("GB_PASSWORD", &self.user.password),
                    ("GB_ROOT_PASSWORD", self.users.root_password()),
                    ("GB_USERS", &users.join("\n")),
                    ("GB_PACKAGES", &packages),
                    ("GB_NTP", &self.ntp.0.to_string()),
                ],
            )
            .context("Installation failed")?;

        // The install ran from the live session, whose free space isn't the
        // image's
        qemu.shutdown_live(agent, "poweroff")?;
        Ok(BuildOutput::default())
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

#[derive(Clone, Copy, Serialize, Deserialize, Debug, Default, EnumIter, Display)]
pub enum PopOsEdition {
    /// Generic (Intel/AMD graphics)
    #[default]
    Generic,
    /// NVIDIA proprietary drivers
    Nvidia,
}

impl Prompt for PopOsEdition {
    fn prompt(&mut self, prompter: &mut dyn Prompter) -> Result<()> {
        let items: Vec<PopOsEdition> = PopOsEdition::iter().collect();
        *self = select_from(prompter, "Choose Pop!_OS edition", &items, 0)?;
        Ok(())
    }
}

#[derive(Clone, Copy, Serialize, Deserialize, Debug, EnumIter, Default)]
pub enum PopOsRelease {
    /// 24.04 LTS (current)
    #[default]
    #[serde(rename = "24.04")]
    V24_04,
    /// 22.04 LTS
    #[serde(rename = "22.04")]
    V22_04,
}

impl std::fmt::Display for PopOsRelease {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{}",
            match self {
                PopOsRelease::V24_04 => "24.04 LTS",
                PopOsRelease::V22_04 => "22.04 LTS",
            }
        )
    }
}

impl Prompt for PopOsRelease {
    fn prompt(&mut self, prompter: &mut dyn Prompter) -> Result<()> {
        let items: Vec<PopOsRelease> = PopOsRelease::iter().collect();
        *self = select_from(prompter, "Choose Pop!_OS release", &items, 0)?;
        Ok(())
    }
}
