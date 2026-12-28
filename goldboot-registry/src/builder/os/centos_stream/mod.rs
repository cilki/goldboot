use anyhow::{Context, Result, bail};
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
    sources::http_get,
};

use super::{BuildImage, BuildOutput};

/// CentOS Stream is the distribution that the next minor release of Red Hat
/// Enterprise Linux is made from. It has no point releases: a build installs
/// what the release has that day.
///
/// Release 10 only runs on x86 CPUs with the x86-64-v3 instructions (AVX2,
/// about 2013 and newer), which goes for the machine that builds the image as
/// well as those it's deployed to.
///
/// Upstream: https://www.centos.org/centos-stream
/// Maintainer: cilki
#[goldboot_macros::Os(architectures(Amd64, Arm64))]
#[derive(Clone, Serialize, Deserialize, Validate, Debug, SmartDefault, goldboot_macros::Prompt)]
#[serde(default)]
#[validate(schema(function = "validate_kickstart_values"))]
pub struct CentosStream {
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

    pub release: CentosStreamRelease,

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

    /// Install media: a `boot` ISO. Defaults to the latest one of `release`
    /// for `arch`.
    pub iso: Option<Iso>,
}

fn validate_kickstart_values(os: &CentosStream) -> std::result::Result<(), ValidationError> {
    validate_values(os.packages.as_ref(), &os.timezone, &os.locale)
}

/// The hash of a file in a `SHA256SUM` with lines like
/// `SHA256 (<name>) = <hash>`.
fn sha256_of<'a>(sums: &'a str, filename: &str) -> Option<&'a str> {
    sums.lines().find_map(|line| {
        let (name, hash) = line.strip_prefix("SHA256 (")?.split_once(") = ")?;
        (name == filename).then_some(hash.trim())
    })
}

impl CentosStream {
    /// The install media: the configured ISO, or else the release's latest.
    /// The mirror replaces it every few days, so its checksum is looked up.
    fn iso(&self) -> Result<Iso> {
        if let Some(iso) = &self.iso {
            return Ok(iso.clone());
        }
        let arch = match self.arch.0 {
            ImageArch::Amd64 => "x86_64",
            ImageArch::Arm64 => "aarch64",
            arch => bail!("goldboot can't build CentOS Stream for {arch}"),
        };
        let release = self.release;
        let filename = format!("CentOS-Stream-{release}-latest-{arch}-boot.iso");
        let url = format!(
            "https://mirror.stream.centos.org/{release}-stream/BaseOS/{arch}/iso/{filename}"
        );
        // The mirror refuses requests without a User-Agent
        let sums = http_get(&format!("{url}.SHA256SUM"))?.text()?;
        let hash = sha256_of(&sums, &filename)
            .with_context(|| format!("No {filename} listed in {url}.SHA256SUM"))?;
        Ok(Iso {
            url: url.parse()?,
            checksum: Some(format!("sha256:{hash}")),
        })
    }

    /// Where the packages come from. Updates are in the same repositories.
    fn sources(&self) -> String {
        let release = self.release;
        let metalink = |repo: &str| {
            format!(
                "--metalink=https://mirrors.centos.org/metalink?repo=centos-{repo}-{release}-stream&arch=$basearch&protocol=https,http"
            )
        };
        format!(
            "url {}\nrepo --name=goldboot-appstream {}\n",
            metalink("baseos"),
            metalink("appstream")
        )
    }

    fn install<'a>(&'a self, sources: &'a str) -> KickstartInstall<'a> {
        KickstartInstall {
            os: "centos stream",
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

impl BuildImage for CentosStream {
    fn build(&self, worker: &Builder) -> Result<BuildOutput> {
        self.install(&self.sources()).build(worker, &self.iso()?)
    }
}

#[derive(Clone, Copy, Serialize, Deserialize, Debug, Default, Display, goldboot_macros::Prompt)]
#[prompt("Choose CentOS Stream release")]
pub enum CentosStreamRelease {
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
            (
                CentosStreamRelease::V10,
                ["centos-baseos-10-stream&", "centos-appstream-10-stream&"],
            ),
            (
                CentosStreamRelease::V9,
                ["centos-baseos-9-stream&", "centos-appstream-9-stream&"],
            ),
        ] {
            let os = CentosStream {
                release,
                ..Default::default()
            };
            let kickstart = os.install(&os.sources()).kickstart();
            for repository in repositories {
                assert!(kickstart.contains(repository), "{kickstart}");
            }
        }
    }

    #[test]
    fn checksum_is_read_from_the_mirror() {
        let sums = "\
# CentOS-Stream-10-latest-x86_64-boot.iso: 989523968 bytes
SHA256 (CentOS-Stream-10-latest-x86_64-boot.iso) = 311620accec40721b3e3d57f2feec2d7c782c8581d13091db2f946c6d9438c26
";
        assert_eq!(
            sha256_of(sums, "CentOS-Stream-10-latest-x86_64-boot.iso"),
            Some("311620accec40721b3e3d57f2feec2d7c782c8581d13091db2f946c6d9438c26")
        );
        assert_eq!(
            sha256_of(sums, "CentOS-Stream-10-latest-aarch64-boot.iso"),
            None
        );
    }
}
