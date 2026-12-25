use anyhow::{Result, bail};
use goldboot_image::ImageArch;
use serde::{Deserialize, Serialize};
use smart_default::SmartDefault;
use std::collections::HashMap;
use strum::{Display, EnumIter, IntoEnumIterator};
use validator::{Validate, ValidationError};

use crate::{
    builder::{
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
        qemu::{OsCategory, QemuBuilder, serial_tty},
    },
    screenshot, wait_text_serial,
};

use super::{BuildImage, BuildOutput};
use crate::builder::prompt::{Prompt, Prompter, select_from};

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

/// What the installer writes to the serial console once it's done, right
/// before it powers off.
const INSTALL_DONE: &str = "goldboot: fedora installed";

/// These end up on lines of the kickstart, where a line break would start
/// another command.
fn validate_kickstart_values(os: &Fedora) -> std::result::Result<(), ValidationError> {
    let packages = os.packages.iter().flat_map(|packages| &packages.0);
    for value in packages.chain([
        &os.timezone.0,
        &os.locale.keyboard,
        &os.locale.language,
        &os.locale.encoding,
    ]) {
        if value.is_empty() || value.contains(char::is_whitespace) || value.starts_with(['%', '-'])
        {
            return Err(ValidationError::new("fedora").with_message(
                format!("{value:?} can't be a package, or a locale or timezone setting").into(),
            ));
        }
    }
    Ok(())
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

    /// Every user's password, as chpasswd reads them.
    fn passwords(&self) -> String {
        self.users
            .0
            .iter()
            .map(|user| format!("{}:{}\n", user.username, user.password.expose()))
            .collect()
    }

    /// The kickstart, which answers the installer's questions. The installer
    /// leaves a copy of it in the image, so it has no passwords in it.
    fn kickstart(&self) -> String {
        let tty = serial_tty(self.arch.0);
        let users: String = self
            .users
            .others()
            .map(|user| {
                let wheel = if user.sudo { " --groups=wheel" } else { "" };
                format!("user --name={}{wheel}\n", user.username)
            })
            .collect();
        let packages: String = self
            .packages
            .iter()
            .flat_map(|packages| &packages.0)
            .map(|package| format!("{package}\n"))
            .collect();
        let ntp = if self.ntp.0 {
            ""
        } else {
            "timesource --ntp-disable\n"
        };

        format!(
            r#"text
url --metalink=https://mirrors.fedoraproject.org/metalink?repo=fedora-$releasever&arch=$basearch
repo --name=updates --metalink=https://mirrors.fedoraproject.org/metalink?repo=updates-released-f$releasever&arch=$basearch

lang {language}.{encoding}
keyboard --vckeymap={keyboard} --xlayouts={keyboard}
timezone {timezone} --utc
{ntp}network --hostname={hostname}
firstboot --disable

ignoredisk --only-use=vda
zerombr
clearpart --all --initlabel --disklabel=gpt
part /boot/efi --fstype=efi --size=512
# Last on the disk, where it can grow after a deploy
part / --fstype=ext4 --size=1 --grow

# The passwords are set in %post
rootpw --lock
{users}
poweroff

%packages
@core
# Drivers for more hardware than the build VM's
dracut-config-generic
{packages}%end

# Shows that the install is getting somewhere
%pre
touch /tmp/anaconda.log /tmp/packaging.log /tmp/program.log
tail -qF /tmp/anaconda.log /tmp/packaging.log /tmp/program.log >{tty} 2>/dev/null &
%end

%post --nochroot --erroronfail
set -e
mkdir /tmp/goldboot
mount -o ro /dev/disk/by-label/OEMDRV /tmp/goldboot
chroot /mnt/sysimage chpasswd </tmp/goldboot/passwd
umount /tmp/goldboot
# Leaves the downloaded packages out of the image
fstrim -v /mnt/sysimage
echo '{INSTALL_DONE}' >{tty}
%end
"#,
            language = self.locale.language,
            encoding = self.locale.encoding,
            keyboard = self.locale.keyboard,
            timezone = self.timezone.0,
            hostname = self.hostname.0,
        )
    }
}

impl BuildImage for Fedora {
    fn build(&self, worker: &Builder) -> Result<BuildOutput> {
        let mut qemu = QemuBuilder::new(worker, OsCategory::Linux)
            .with_iso(&self.iso()?)?
            // The installer looks for its kickstart on a drive with this label
            .labeled_drive_files(
                *b"OEMDRV     ",
                HashMap::from([
                    ("ks.cfg".to_string(), self.kickstart().into_bytes()),
                    ("passwd".to_string(), self.passwords().into_bytes()),
                ]),
            )?
            .start()?;

        #[rustfmt::skip]
        qemu.vnc.run(vec![
            // The boot menu goes on by itself after a minute, and the
            // kickstart does the rest
            wait_text_serial!(INSTALL_DONE),
            screenshot!(),
        ])?;
        qemu.shutdown_wait()?;
        Ok(BuildOutput::default())
    }
}

#[derive(Clone, Copy, Serialize, Deserialize, Debug, Default, EnumIter, Display)]
pub enum FedoraRelease {
    #[default]
    V45,
    V44,
}

impl Prompt for FedoraRelease {
    fn prompt(&mut self, prompter: &mut dyn Prompter) -> Result<()> {
        let items: Vec<FedoraRelease> = FedoraRelease::iter().collect();
        *self = select_from(prompter, "Choose Fedora release", &items, 0)?;
        Ok(())
    }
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
        let kickstart = os.kickstart();
        for part in [
            "\nuser --name=alice --groups=wheel\n",
            "\ntmux\n@^kde-desktop\n%end\n",
            "\ntimesource --ntp-disable\n",
        ] {
            assert!(kickstart.contains(part), "no {part:?} in:\n{kickstart}");
        }
        // The installer keeps a copy of it in the image
        assert!(!kickstart.contains("a'b:c"), "{kickstart}");
        assert_eq!(os.passwords(), "root:root\nalice:a'b:c\n");
        assert!(!Fedora::default().kickstart().contains("--ntp-disable"));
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
