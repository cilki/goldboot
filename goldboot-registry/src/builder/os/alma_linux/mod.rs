use anyhow::{Result, bail};
use goldboot_image::ImageArch;
use serde::{Deserialize, Serialize};
use smart_default::SmartDefault;
use strum::Display;
use validator::{Validate, ValidationError};

use crate::builder::{
    Builder,
    kickstart::{KickstartInstall, validate_values},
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
};

use super::{BuildImage, BuildOutput};

/// AlmaLinux is a community distribution compatible with Red Hat Enterprise
/// Linux, governed by the AlmaLinux OS Foundation.
///
/// Release 10 only runs on x86 CPUs with the x86-64-v3 instructions (AVX2,
/// about 2013 and newer), which goes for the machine that builds the image as
/// well as those it's deployed to.
///
/// Upstream: https://almalinux.org
/// Maintainer: cilki
#[goldboot_macros::Os(architectures(Amd64, Arm64))]
#[derive(Clone, Serialize, Deserialize, Validate, Debug, SmartDefault, goldboot_macros::Prompt)]
#[serde(default)]
#[validate(schema(function = "validate_kickstart_values"))]
pub struct AlmaLinux {
    /// Name of the image this element is built into. Elements that share a
    /// name become one multiboot image.
    pub name: ImageName,

    #[serde(default)]
    pub arch: Arch,

    pub minimum_size: MinimumSize,

    /// Virtual CPUs of the VM that builds the image
    #[serde(default)]
    pub cpus: Cpus,

    /// Memory of the VM that builds the image
    #[serde(default)]
    pub memory: Memory,

    pub release: AlmaLinuxRelease,

    #[serde(default)]
    pub hostname: Hostname,

    /// User accounts: `root`, whose password is set, and any others to
    /// create. The ones with `sudo` join the `wheel` group.
    #[serde(default)]
    #[validate(nested)]
    #[default(UnixUsers::with_root("root"))]
    pub users: UnixUsers,

    /// Packages to install on top of a minimal system. Groups start with `@`
    /// and environments with `@^`, e.g. `@^workstation-product-environment`
    /// for a desktop.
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

    /// Install media: a `boot` ISO. Defaults to the one of the latest point
    /// release of `release` for `arch`.
    pub iso: Option<Iso>,
}

fn validate_kickstart_values(os: &AlmaLinux) -> std::result::Result<(), ValidationError> {
    validate_values(os.packages.as_ref(), &os.timezone, &os.locale)
}

impl AlmaLinux {
    /// The install media: the configured ISO, or else the release's latest,
    /// which is looked up because mirrors only keep that one.
    fn iso(&self) -> Result<Iso> {
        if let Some(iso) = &self.iso {
            return Ok(iso.clone());
        }
        let arch = match self.arch.0 {
            ImageArch::Amd64 => "x86_64",
            ImageArch::Arm64 => "aarch64",
            arch => bail!("goldboot can't build AlmaLinux for {arch}"),
        };
        Iso::newest_in(
            &format!(
                "https://repo.almalinux.org/almalinux/{}/isos/{arch}",
                self.release
            ),
            "CHECKSUM",
            "AlmaLinux-",
            &format!("-{arch}-boot.iso"),
        )
    }

    /// Where the packages come from. Updates are in the same repositories.
    fn sources(&self) -> String {
        let release = self.release;
        format!(
            "\
url --mirrorlist=https://mirrors.almalinux.org/mirrorlist/{release}/baseos
repo --name=goldboot-appstream --mirrorlist=https://mirrors.almalinux.org/mirrorlist/{release}/appstream
"
        )
    }

    fn install<'a>(&'a self, sources: &'a str) -> KickstartInstall<'a> {
        KickstartInstall {
            os: "almalinux",
            arch: self.arch.0,
            sources,
            hostname: &self.hostname,
            users: &self.users,
            packages: self.packages.as_ref(),
            timezone: &self.timezone,
            locale: &self.locale,
            ntp: &self.ntp,
        }
    }
}

impl BuildImage for AlmaLinux {
    fn build(&self, worker: &Builder) -> Result<BuildOutput> {
        self.install(&self.sources()).build(worker, &self.iso()?)
    }
}

#[derive(Clone, Copy, Serialize, Deserialize, Debug, Default, Display, goldboot_macros::Prompt)]
#[prompt("Choose AlmaLinux release")]
pub enum AlmaLinuxRelease {
    #[default]
    #[strum(serialize = "10")]
    V10,
    #[strum(serialize = "9")]
    V9,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packages_come_from_the_release() {
        for (release, repositories) in [
            (AlmaLinuxRelease::V10, ["/10/baseos\n", "/10/appstream\n"]),
            (AlmaLinuxRelease::V9, ["/9/baseos\n", "/9/appstream\n"]),
        ] {
            let os = AlmaLinux {
                release,
                ..Default::default()
            };
            let kickstart = os.install(&os.sources()).kickstart();
            for repository in repositories {
                assert!(kickstart.contains(repository), "{kickstart}");
            }
        }
    }
}
