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

/// Fedora Linux is a distribution developed by the Fedora Project and
/// sponsored by Red Hat, with new releases about every six months.
///
/// Upstream: https://fedoraproject.org
/// Maintainer: cilki
#[goldboot_macros::Os(architectures(Amd64, Arm64))]
#[derive(Clone, Serialize, Deserialize, Validate, Debug, SmartDefault, goldboot_macros::Prompt)]
#[serde(default)]
#[validate(schema(function = "validate_kickstart_values"))]
pub struct Fedora {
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

    pub release: FedoraRelease,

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
    /// for the desktop of Fedora Workstation.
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

    /// Install media: an `Everything` network install ISO. Defaults to the
    /// one of `release` for `arch`.
    pub iso: Option<Iso>,
}

/// Where the packages come from
const SOURCES: &str = "\
url --metalink=https://mirrors.fedoraproject.org/metalink?repo=fedora-$releasever&arch=$basearch
# Not named \"updates\": the installer has a repository of that name, disabled,
# and would leave it that way
repo --name=goldboot-updates --metalink=https://mirrors.fedoraproject.org/metalink?repo=updates-released-f$releasever&arch=$basearch
";

fn validate_kickstart_values(os: &Fedora) -> std::result::Result<(), ValidationError> {
    validate_values(os.packages.as_ref(), &os.timezone, &os.locale)
}

impl Fedora {
    /// The install media: the configured ISO, or else the release's.
    fn iso(&self) -> Result<Iso> {
        if let Some(iso) = &self.iso {
            return Ok(iso.clone());
        }
        let (version, compose, amd64, arm64) = match self.release {
            FedoraRelease::V45 => (
                "45",
                "1.4",
                "42abc36792f91575b2f541db19110cc661864819031e57cd5f5c9ec764ebbddf",
                "7a49151002c0b2b2d107c6da61e55ced468b86399dc6cfe015b6f1fc9498c99e",
            ),
            FedoraRelease::V44 => (
                "44",
                "1.7",
                "bd285201494dd0ba09b54d05ac707de1401668b8512a573edb5922dcf9d7067e",
                "814801fbdda7492d9ee24dab8426c72b29f1635fe98d4ba675ede7e81189d57e",
            ),
        };
        let (arch, sha256) = match self.arch.0 {
            ImageArch::Amd64 => ("x86_64", amd64),
            ImageArch::Arm64 => ("aarch64", arm64),
            arch => bail!("goldboot can't build Fedora for {arch}"),
        };
        Ok(Iso {
            url: format!(
                "https://dl.fedoraproject.org/pub/fedora/linux/releases/{version}/Everything/{arch}/iso/Fedora-Everything-netinst-{arch}-{version}-{compose}.iso"
            )
            .parse()?,
            checksum: Some(format!("sha256:{sha256}")),
        })
    }

    fn install(&self) -> KickstartInstall<'_> {
        KickstartInstall {
            os: "fedora",
            arch: self.arch.0,
            sources: SOURCES,
            hostname: &self.hostname,
            users: &self.users,
            packages: self.packages.as_ref(),
            timezone: &self.timezone,
            locale: &self.locale,
            ntp: &self.ntp,
        }
    }
}

impl BuildImage for Fedora {
    fn build(&self, worker: &Builder) -> Result<BuildOutput> {
        self.install().build(worker, &self.iso()?)
    }
}

#[derive(Clone, Copy, Serialize, Deserialize, Debug, Default, Display, goldboot_macros::Prompt)]
#[prompt("Choose Fedora release")]
pub enum FedoraRelease {
    #[default]
    V45,
    V44,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::builder::options::unix_users::UnixUser;
    use roniker::Secret;

    #[test]
    fn kickstart_has_the_users_and_packages() {
        let mut os = Fedora {
            packages: Some(Packages(vec!["tmux".into(), "@^kde-desktop".into()])),
            ntp: Ntp(false),
            ..Default::default()
        };
        os.users.0.push(UnixUser {
            username: "alice".into(),
            password: Secret::new("a'b:c".into()),
            sudo: true,
        });
        let kickstart = os.install().kickstart();
        for part in [
            "\nuser --name=alice --groups=wheel\n",
            "\ntmux\n@^kde-desktop\n%end\n",
            "\ntimesource --ntp-disable\n",
        ] {
            assert!(kickstart.contains(part), "no {part:?} in:\n{kickstart}");
        }
        // The installer keeps a copy of it in the image
        assert!(!kickstart.contains("a'b:c"), "{kickstart}");
        assert_eq!(os.users.chpasswd_lines(), "root:root\nalice:a'b:c\n");
        assert!(
            !Fedora::default()
                .install()
                .kickstart()
                .contains("--ntp-disable")
        );
    }

    #[test]
    fn values_have_to_fit_on_a_kickstart_line() {
        let with_package = |package: &str| Fedora {
            packages: Some(Packages(vec![package.into()])),
            ..Default::default()
        };
        for package in ["tmux", "@core", "@^kde-desktop", "gcc-c++", "python3*"] {
            assert!(with_package(package).validate().is_ok(), "{package}");
        }
        for package in ["", "a b", "a\n%end", "%end", "-tmux"] {
            assert!(with_package(package).validate().is_err(), "{package}");
        }
    }
}
