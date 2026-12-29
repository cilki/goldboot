use anyhow::Result;
use goldboot_image::ImageArch;
use serde::{Deserialize, Serialize};
use smart_default::SmartDefault;
use strum::Display;
use validator::Validate;

use crate::builder::{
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
    preseed::{BootMenu, PreseedInstall},
};

use super::{BuildImage, BuildOutput};

/// Devuan is Debian without systemd, with a choice of other init systems.
///
/// Upstream: https://www.devuan.org
/// Maintainer: cilki
#[goldboot_macros::Os(architectures(Amd64))]
#[derive(Clone, Serialize, Deserialize, Validate, Debug, SmartDefault, goldboot_macros::Prompt)]
#[serde(default)]
pub struct Devuan {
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

    pub release: DevuanRelease,

    /// The init system of the installed system
    pub init: DevuanInit,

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

    /// Install media. Defaults to the latest netinstall ISO of `release`.
    pub iso: Option<Iso>,
}

impl Devuan {
    /// The install media: the configured ISO, or else the release's latest
    /// netinstall ISO, which is looked up because the mirror only keeps that
    /// one.
    fn iso(&self) -> Result<Iso> {
        if let Some(iso) = &self.iso {
            return Ok(iso.clone());
        }
        let release = self.release.to_string().to_lowercase();
        Iso::newest_in(
            &format!("https://files.devuan.org/devuan_{release}/installer-iso"),
            "SHA256SUMS.txt",
            &format!("devuan_{release}_"),
            "_amd64_netinstall.iso",
        )
    }

    /// Where the packages come from, and the init system, which only
    /// Devuan's installer asks for.
    fn answers(&self) -> String {
        format!(
            "\
d-i mirror/http/hostname string deb.devuan.org
d-i mirror/http/directory string /merged
d-i choose-init/select_init select {}",
            self.init
        )
    }

    fn install<'a>(&'a self, answers: &'a str) -> PreseedInstall<'a> {
        PreseedInstall {
            os: "devuan",
            arch: ImageArch::Amd64,
            menu: BootMenu::Syslinux,
            kernel_args: "",
            answers,
            task: "minimal",
            late_commands: match self.init {
                // A package only has runit start its service when runit is
                // there first, and the installer installs it last. The build
                // needs the SSH server.
                DevuanInit::Runit => &["in-target ln -s /etc/sv/ssh /etc/service/ssh"],
                _ => &[],
            },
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

impl BuildImage for Devuan {
    fn build(&self, worker: &Builder) -> Result<BuildOutput> {
        self.install(&self.answers()).build(worker, &self.iso()?)
    }
}

#[derive(Clone, Copy, Serialize, Deserialize, Debug, Default, Display, goldboot_macros::Prompt)]
#[prompt("Choose Devuan release")]
pub enum DevuanRelease {
    /// Excalibur — current stable (Devuan 6, from Debian 13)
    #[default]
    Excalibur,
    /// Daedalus — oldstable (Devuan 5, from Debian 12)
    Daedalus,
}

#[derive(Clone, Copy, Serialize, Deserialize, Debug, Default, Display, goldboot_macros::Prompt)]
#[prompt("Choose Devuan init system")]
pub enum DevuanInit {
    #[default]
    #[strum(serialize = "sysvinit")]
    Sysvinit,
    /// Manages services, with sysvinit as the first process
    #[strum(serialize = "openrc")]
    OpenRc,
    /// The installer installs it after `packages`, so it doesn't start their
    /// services until they're linked into `/etc/service`
    #[strum(serialize = "runit")]
    Runit,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preseed_names_the_init_system() {
        for (init, answer) in [
            (DevuanInit::Sysvinit, "select_init select sysvinit\n"),
            (DevuanInit::OpenRc, "select_init select openrc\n"),
            (DevuanInit::Runit, "select_init select runit\n"),
        ] {
            let os = Devuan {
                init,
                ..Default::default()
            };
            let preseed = os.install(&os.answers()).preseed("key");
            assert!(preseed.contains(answer), "{preseed}");
        }
    }
}
