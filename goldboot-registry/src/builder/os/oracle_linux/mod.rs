use anyhow::{Context, Result, bail};
use goldboot_image::ImageArch;
use serde::{Deserialize, Serialize};
use smart_default::SmartDefault;
use strum::Display;
use tracing::info;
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

/// Oracle Linux is a distribution compatible with Red Hat Enterprise Linux,
/// which Oracle gives away with its own kernel as well.
///
/// Release 10 only runs on x86 CPUs with the x86-64-v3 instructions (AVX2,
/// about 2013 and newer), which goes for the machine that builds the image as
/// well as those it's deployed to.
///
/// Upstream: https://www.oracle.com/linux
/// Maintainer: cilki
#[goldboot_macros::Os(architectures(Amd64, Arm64))]
#[derive(Clone, Serialize, Deserialize, Validate, Debug, SmartDefault, goldboot_macros::Prompt)]
#[serde(default)]
#[validate(schema(function = "validate_options"))]
pub struct OracleLinux {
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

    pub release: OracleLinuxRelease,

    /// The kernel of the installed system. Oracle Linux for arm64 only comes
    /// with `Uek`.
    pub kernel: OracleLinuxKernel,

    #[serde(default)]
    pub hostname: Hostname,

    /// User accounts: `root`, whose password is set, and any others to
    /// create. The ones with `sudo` join the `wheel` group.
    #[serde(default)]
    #[validate(nested)]
    #[default(UnixUsers::with_root("root"))]
    pub users: UnixUsers,

    /// Packages to install on top of a minimal system. Groups start with `@`
    /// and environments with `@^`, e.g. `@^graphical-server-environment` for
    /// a desktop.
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

    /// Install media: a `boot` ISO, or a `boot-uek` one for the `Uek` kernel.
    /// Defaults to the one of the latest update of `release` for `arch`.
    pub iso: Option<Iso>,
}

fn validate_options(os: &OracleLinux) -> std::result::Result<(), ValidationError> {
    if os.arch.0 == ImageArch::Arm64 && os.kernel == OracleLinuxKernel::RedHatCompatible {
        return Err(ValidationError::new("kernel")
            .with_message("Oracle Linux for arm64 only comes with the Uek kernel".into()));
    }
    validate_values(os.packages.as_ref(), &os.timezone, &os.locale)
}

/// Where Oracle lists the ISOs of every update, which it publishes no
/// directory listings of.
const ISO_LIST: &str = "https://yum.oracle.com/oracle-linux-isos.html";

/// The newest update of a release that Oracle's list of ISOs has an ISO of,
/// out of those named `OracleLinux-R<release>-U<update>-<suffix>`.
fn newest_update(list: &str, release: OracleLinuxRelease, suffix: &str) -> Option<u32> {
    list.split(&format!("OracleLinux-R{release}-U"))
        .skip(1)
        .filter_map(|rest| {
            let (update, rest) = rest.split_once('-')?;
            rest.starts_with(suffix).then(|| update.parse().ok())?
        })
        .max()
}

impl OracleLinux {
    fn rpm_arch(&self) -> Result<&'static str> {
        match self.arch.0 {
            ImageArch::Amd64 => Ok("x86_64"),
            ImageArch::Arm64 => Ok("aarch64"),
            arch => bail!("goldboot can't build Oracle Linux for {arch}"),
        }
    }

    /// The install media: the configured ISO, or else the one of the
    /// release's latest update, which is looked up.
    fn iso(&self) -> Result<Iso> {
        if let Some(iso) = &self.iso {
            return Ok(iso.clone());
        }
        let arch = self.rpm_arch()?;
        let release = self.release;
        // The installer runs the kernel it installs
        let suffix = match self.kernel {
            OracleLinuxKernel::Uek => format!("{arch}-boot-uek.iso"),
            OracleLinuxKernel::RedHatCompatible => format!("{arch}-boot.iso"),
        };
        let update =
            newest_update(&http_get(ISO_LIST)?.text()?, release, &suffix).with_context(|| {
                format!("No OracleLinux-R{release}-U*-{suffix} listed in {ISO_LIST}")
            })?;
        info!(update, "Using the latest update");
        Iso::listed_in(
            &format!(
                "https://yum.oracle.com/ISOS/OracleLinux/OL{release}/u{update}/{arch}/OracleLinux-R{release}-U{update}-{suffix}"
            ),
            &format!(
                "https://linux.oracle.com/security/gpg/checksum/OracleLinux-R{release}-U{update}-Server-{arch}.checksum"
            ),
        )
    }

    /// Where the packages come from. Updates are in the same repositories.
    fn sources(&self) -> String {
        let release = self.release;
        let repo = |path: &str| {
            format!("https://yum.oracle.com/repo/OracleLinux/OL{release}/{path}/$basearch/")
        };
        let mut sources = format!(
            "url --url={}\nrepo --name=goldboot-appstream --baseurl={}\n",
            repo("baseos/latest"),
            repo("appstream")
        );
        if self.kernel == OracleLinuxKernel::Uek {
            // The one that the installer of both releases' latest update
            // enables in the installed system
            sources += &format!("repo --name=goldboot-uek --baseurl={}\n", repo("UEKR8"));
        }
        sources
    }

    /// The packages of the configuration, and the kernel when it isn't the
    /// one the installer picks.
    fn packages(&self) -> Packages {
        let mut packages = self.packages.clone().unwrap_or_default();
        if self.kernel == OracleLinuxKernel::Uek {
            packages.0.insert(0, "kernel-uek".to_string());
        }
        packages
    }

    fn install<'a>(&'a self, sources: &'a str, packages: &'a Packages) -> KickstartInstall<'a> {
        KickstartInstall {
            os: "oracle linux",
            arch: self.arch.0,
            sources,
            hostname: &self.hostname,
            users: &self.users,
            packages: Some(packages),
            timezone: &self.timezone,
            locale: &self.locale,
            ntp: &self.ntp,
        }
    }
}

impl BuildImage for OracleLinux {
    fn build(&self, worker: &Builder) -> Result<BuildOutput> {
        self.install(&self.sources(), &self.packages())
            .build(worker, &self.iso()?)
    }
}

#[derive(Clone, Copy, Serialize, Deserialize, Debug, Default, Display, goldboot_macros::Prompt)]
#[prompt("Choose Oracle Linux release")]
pub enum OracleLinuxRelease {
    #[default]
    #[strum(serialize = "10")]
    V10,
    #[strum(serialize = "9")]
    V9,
}

#[derive(
    Clone,
    Copy,
    Serialize,
    Deserialize,
    Debug,
    Default,
    Display,
    PartialEq,
    Eq,
    goldboot_macros::Prompt,
)]
#[prompt("Choose Oracle Linux kernel")]
pub enum OracleLinuxKernel {
    /// Oracle's Unbreakable Enterprise Kernel
    #[default]
    Uek,
    /// The kernel of Red Hat Enterprise Linux
    RedHatCompatible,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packages_come_from_the_release() {
        for (release, repositories) in [
            (
                OracleLinuxRelease::V10,
                ["/OL10/baseos/latest/", "/OL10/appstream/", "/OL10/UEKR8/"],
            ),
            (
                OracleLinuxRelease::V9,
                ["/OL9/baseos/latest/", "/OL9/appstream/", "/OL9/UEKR8/"],
            ),
        ] {
            let os = OracleLinux {
                release,
                ..Default::default()
            };
            let kickstart = os.install(&os.sources(), &os.packages()).kickstart();
            for repository in repositories {
                assert!(kickstart.contains(repository), "{kickstart}");
            }
        }
    }

    #[test]
    fn only_the_uek_kernel_needs_its_repository() {
        let kickstart = |kernel| {
            let os = OracleLinux {
                kernel,
                packages: Some(Packages(vec!["htop".to_string()])),
                ..Default::default()
            };
            os.install(&os.sources(), &os.packages()).kickstart()
        };
        let uek = kickstart(OracleLinuxKernel::Uek);
        assert!(
            uek.contains("goldboot-uek") && uek.contains("\nkernel-uek\nhtop\n"),
            "{uek}"
        );

        let rhck = kickstart(OracleLinuxKernel::RedHatCompatible);
        assert!(!rhck.contains("uek") && rhck.contains("\nhtop\n"), "{rhck}");
    }

    #[test]
    fn arm64_needs_the_uek_kernel() {
        let os = |kernel| OracleLinux {
            arch: Arch(ImageArch::Arm64),
            kernel,
            ..Default::default()
        };
        assert!(os(OracleLinuxKernel::Uek).validate().is_ok());
        let e = os(OracleLinuxKernel::RedHatCompatible)
            .validate()
            .unwrap_err();
        assert!(e.to_string().contains("only comes with the Uek"), "{e}");
    }

    #[test]
    fn newest_update_is_found_per_kind_of_iso() {
        let list = r#"
<a href="https://yum.oracle.com/ISOS/OracleLinux/OL10/u3/x86_64/OracleLinux-R10-U3-x86_64-dvd.iso">
<a href="https://yum.oracle.com/ISOS/OracleLinux/OL10/u3/x86_64/OracleLinux-R10-U3-x86_64-boot-uek.iso">
<a href="https://yum.oracle.com/ISOS/OracleLinux/OL10/u2/x86_64/OracleLinux-R10-U2-x86_64-boot.iso">
<a href="https://yum.oracle.com/ISOS/OracleLinux/OL10/u2/x86_64/OracleLinux-R10-U2-x86_64-boot-uek.iso">
<a href="https://yum.oracle.com/ISOS/OracleLinux/OL9/u10/aarch64/OracleLinux-R9-U10-aarch64-boot-uek.iso">
<a href="https://yum.oracle.com/ISOS/OracleLinux/OL9/u9/aarch64/OracleLinux-R9-U9-aarch64-boot-uek.iso">
<a href="https://yum.oracle.com/ISOS/OracleLinux/OL9/u9/x86_64/OracleLinux-R9-U9-x86_64-boot.iso">
"#;
        let newest = |release, suffix| newest_update(list, release, suffix);
        assert_eq!(
            newest(OracleLinuxRelease::V10, "x86_64-boot-uek.iso"),
            Some(3)
        );
        assert_eq!(newest(OracleLinuxRelease::V10, "x86_64-boot.iso"), Some(2));
        assert_eq!(
            newest(OracleLinuxRelease::V9, "aarch64-boot-uek.iso"),
            Some(10)
        );
        assert_eq!(newest(OracleLinuxRelease::V9, "x86_64-boot.iso"), Some(9));
        assert_eq!(newest(OracleLinuxRelease::V9, "aarch64-boot.iso"), None);
    }
}
