use anyhow::{Result, bail};
use goldboot_image::ImageArch;
use serde::{Deserialize, Serialize};
use smart_default::SmartDefault;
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

/// Kali Linux is a rolling distribution for penetration testing, based on
/// Debian and maintained by OffSec.
///
/// Upstream: https://www.kali.org
/// Maintainer: cilki
#[goldboot_macros::Os(architectures(Amd64, Arm64))]
#[derive(Clone, Serialize, Deserialize, Validate, Debug, SmartDefault, goldboot_macros::Prompt)]
#[serde(default)]
pub struct Kali {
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

    #[serde(default)]
    pub hostname: Hostname,
    /// User accounts: `root`, whose password is set, and any others to
    /// create. The SSH server is installed but, as usual on Kali, not enabled.
    #[serde(default)]
    #[validate(nested)]
    #[default(UnixUsers::with_root("root"))]
    pub users: UnixUsers,

    /// Packages to install on top of a minimal system, e.g.
    /// `kali-linux-default` for the usual tools and `kali-desktop-xfce` for
    /// the usual desktop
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

    /// Install media. Defaults to the latest netinst ISO for `arch`.
    pub iso: Option<Iso>,
}

/// Where the packages come from
const MIRROR: &str = "\
d-i mirror/http/hostname string http.kali.org
d-i mirror/http/directory string /kali
d-i mirror/suite string kali-rolling
d-i mirror/codename string kali-rolling";

const FINAL_COMMANDS: &[&str] = &[
    // Every machine would share the host keys. The SSH server's unit only
    // checks for them, so have it make those it's missing when it starts
    "rm -f /etc/ssh/ssh_host_*",
    "mkdir -p /etc/systemd/system/ssh.service.d",
    r"printf '[Service]\nExecStartPre=\nExecStartPre=/usr/bin/ssh-keygen -A\nExecStartPre=/usr/sbin/sshd -t\n' >/etc/systemd/system/ssh.service.d/host-keys.conf",
    // As Kali has it
    "systemctl disable ssh",
];

impl Kali {
    /// The install media: the configured ISO, or else the latest netinst ISO,
    /// which is looked up because it's replaced every quarter.
    fn iso(&self) -> Result<Iso> {
        if let Some(iso) = &self.iso {
            return Ok(iso.clone());
        }
        let arch = match self.arch.0 {
            ImageArch::Amd64 => "amd64",
            ImageArch::Arm64 => "arm64",
            arch => bail!("goldboot can't build Kali for {arch}"),
        };
        Iso::newest(
            "https://cdimage.kali.org/current",
            "kali-linux-",
            &format!("-installer-netinst-{arch}.iso"),
        )
    }

    fn install(&self) -> PreseedInstall<'_> {
        PreseedInstall {
            os: "kali",
            arch: self.arch.0,
            menu: BootMenu::Grub,
            // What Kali has, which turns off predictable interface names
            kernel_args: "net.ifnames=0",
            answers: MIRROR,
            task: "standard",
            // Kali doesn't start the network services that packages install
            late_commands: &["in-target systemctl enable ssh"],
            final_commands: FINAL_COMMANDS,
            hostname: &self.hostname,
            users: &self.users,
            packages: self.packages.as_ref(),
            timezone: &self.timezone,
            locale: &self.locale,
            ntp: &self.ntp,
        }
    }
}

impl BuildImage for Kali {
    fn build(&self, worker: &Builder) -> Result<BuildOutput> {
        self.install().build(worker, &self.iso()?)
    }
}
