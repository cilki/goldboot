use anyhow::{Result, bail};
use goldboot_image::ImageArch;
use serde::{Deserialize, Serialize};
use smart_default::SmartDefault;
use strum::Display;
use validator::Validate;

use crate::builder::{
    Builder,
    options::{
        arch::Arch,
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
    preseed::{BootMenu, PreseedInstall},
};

use super::{BuildImage, BuildOutput};

/// Debian is a Linux distribution composed of free and open-source software and
/// optionally non-free firmware or software developed by the community-supported
/// Debian Project.
///
/// Upstream: https://www.debian.org
/// Maintainer: cilki
#[goldboot_macros::Os(architectures(Amd64, Arm64))]
#[derive(Clone, Serialize, Deserialize, Validate, Debug, SmartDefault, goldboot_macros::Prompt)]
#[serde(default)]
pub struct Debian {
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

    pub edition: DebianEdition,
    #[serde(default)]
    pub hostname: Hostname,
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

    /// Enable NTP during install
    #[serde(default)]
    pub ntp: Ntp,

    /// Install media. Defaults to the netinst ISO of `edition` for `arch`.
    pub iso: Option<Iso>,
}

/// The netinst ISO of the default edition and architecture.
fn default_iso() -> Iso {
    Iso::with_sha256(
        "https://cdimage.debian.org/cdimage/release/current/amd64/iso-cd/debian-13.8.0-amd64-netinst.iso",
        "3770c7a54890f7574a68a8b402e553806a81d6bccfb379554caad3a9a857931e",
    )
    .unwrap()
}

/// Where the packages come from
const MIRROR: &str = "\
d-i mirror/http/hostname string http.us.debian.org
d-i mirror/http/directory string /debian";

impl Debian {
    /// The install media: the configured ISO, or else the netinst ISO of the
    /// edition for the architecture, looked up for any but the default.
    fn iso(&self) -> Result<Iso> {
        match &self.iso {
            Some(iso) => Ok(iso.clone()),
            None if matches!(self.edition, DebianEdition::Trixie)
                && self.arch.0 == ImageArch::Amd64 =>
            {
                Ok(default_iso())
            }
            None => fetch_debian_iso(self.edition, self.arch.0),
        }
    }

    fn install(&self) -> PreseedInstall<'_> {
        PreseedInstall {
            os: "debian",
            arch: self.arch.0,
            menu: BootMenu::Grub,
            kernel_args: "",
            answers: MIRROR,
            task: "minimal",
            late_commands: &[],
            final_commands: &[],
            hostname: &self.hostname,
            users: &self.users,
            packages: self.packages.as_ref(),
            timezone: &self.timezone,
            locale: &self.locale,
            ntp: &self.ntp,
        }
    }
}

impl BuildImage for Debian {
    fn build(&self, worker: &Builder) -> Result<BuildOutput> {
        self.install().build(worker, &self.iso()?)
    }
}

#[derive(Clone, Copy, Serialize, Deserialize, Debug, Default, Display, goldboot_macros::Prompt)]
#[prompt("Choose Debian edition")]
pub enum DebianEdition {
    /// Trixie — current stable (Debian 13)
    #[default]
    Trixie,
    /// Bookworm — oldstable (Debian 12)
    Bookworm,
    /// Bullseye — oldoldstable (Debian 11)
    Bullseye,
    /// Forky — testing (Debian 14)
    Forky,
    /// Sid — unstable
    Sid,
}

/// Find the netinst ISO of an edition's latest point release for an
/// architecture.
pub fn fetch_debian_iso(edition: DebianEdition, arch: ImageArch) -> Result<Iso> {
    let arch_str = match arch {
        ImageArch::Amd64 => "amd64",
        ImageArch::Arm64 => "arm64",
        ImageArch::I386 => "i386",
        _ => bail!("Unsupported architecture"),
    };
    let version_path = match edition {
        DebianEdition::Bullseye => "archive/latest-oldoldstable",
        DebianEdition::Bookworm => "archive/latest-oldstable",
        DebianEdition::Trixie => "release/current",
        _ => bail!(
            "Debian has no install media of its own for {edition}; give an `iso` to install it from"
        ),
    };
    let directory = format!("https://cdimage.debian.org/cdimage/{version_path}/{arch_str}/iso-cd");
    Iso::newest(&directory, "debian-", &format!("-{arch_str}-netinst.iso"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::builder::options::unix_users::UnixUser;
    use roniker::Secret;

    #[test]
    fn default_edition_uses_the_pinned_iso() -> Result<()> {
        assert_eq!(Debian::default().iso()?.url, default_iso().url);
        Ok(())
    }

    #[test]
    fn sudo_is_installed_for_the_users_who_get_it() {
        let included = |sudo| {
            let mut os = Debian::default();
            os.users.0.push(UnixUser {
                username: "alice".into(),
                password: Secret::new("pw".into()),
                sudo,
            });
            let preseed = os.install().preseed("key");
            preseed
                .lines()
                .find_map(|line| line.strip_prefix("d-i pkgsel/include string "))
                .unwrap()
                .to_string()
        };
        assert_eq!(included(true), "openssh-server sudo");
        assert_eq!(included(false), "openssh-server");
    }

    #[test]
    fn preseed_has_no_passwords() {
        let mut os = Debian {
            users: UnixUsers::with_root("hunter2"),
            ..Default::default()
        };
        os.users.0.push(UnixUser {
            username: "alice".into(),
            password: Secret::new("swordfish".into()),
            sudo: false,
        });
        let preseed = os.install().preseed("key");
        assert!(
            preseed.contains("useradd -m -s /bin/bash alice"),
            "{preseed}"
        );
        for password in ["hunter2", "swordfish"] {
            assert!(!preseed.contains(password), "{preseed}");
        }
    }
}
