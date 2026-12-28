//! The install that Fedora and the distributions made from Red Hat Enterprise
//! Linux share: their installer, Anaconda, reads its answers from a kickstart.

use crate::{
    builder::{
        Builder,
        options::{
            hostname::Hostname, iso::Iso, locale::Locale, ntp::Ntp, packages::Packages,
            timezone::Timezone, unix_users::UnixUsers,
        },
        os::BuildOutput,
        qemu::{OsCategory, QemuBuilder, serial_tty},
    },
    screenshot, wait_text_serial,
};
use anyhow::Result;
use goldboot_image::ImageArch;
use std::collections::HashMap;
use validator::ValidationError;

/// An unattended install with Anaconda.
pub struct KickstartInstall<'a> {
    /// What the OS is called in the build's log
    pub os: &'a str,
    pub arch: ImageArch,
    /// The kickstart commands (`url`, `repo`) for where packages come from
    pub sources: &'a str,
    pub hostname: &'a Hostname,
    pub users: &'a UnixUsers,
    pub packages: Option<&'a Packages>,
    pub timezone: &'a Timezone,
    pub locale: &'a Locale,
    pub ntp: &'a Ntp,
}

/// Check the options that end up on lines of the kickstart, where a line break
/// would start another command.
pub fn validate_values(
    packages: Option<&Packages>,
    timezone: &Timezone,
    locale: &Locale,
) -> std::result::Result<(), ValidationError> {
    let packages = packages.into_iter().flat_map(|packages| &packages.0);
    for value in packages.chain([
        &timezone.0,
        &locale.keyboard,
        &locale.language,
        &locale.encoding,
    ]) {
        if value.is_empty() || value.contains(char::is_whitespace) || value.starts_with(['%', '-'])
        {
            return Err(ValidationError::new("kickstart").with_message(
                format!("{value:?} can't be a package, or a locale or timezone setting").into(),
            ));
        }
    }
    Ok(())
}

impl KickstartInstall<'_> {
    /// What the installer writes to the serial console once it's done, right
    /// before it powers off.
    fn install_done(&self) -> String {
        format!("goldboot: {} installed", self.os)
    }

    /// The kickstart, which answers the installer's questions. The installer
    /// leaves a copy of it in the image, so it has no passwords in it.
    pub fn kickstart(&self) -> String {
        let tty = serial_tty(self.arch);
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
{sources}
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
# The installer of CentOS Stream 10 leaves home directories with the SELinux
# type of /home, and what users create in them would get the wrong one too
chroot /mnt/sysimage restorecon -R /home
# The picture of the image: the installed system's login banner, on a free
# terminal because the installer may only be on the serial console (it is on
# arm64). agetty reads the terminal's settings from its input.
chvt 8 && chroot /mnt/sysimage agetty --show-issue </dev/tty8 >/dev/tty8 || true
# Leaves the downloaded packages out of the image
fstrim -v /mnt/sysimage
echo '{install_done}' >{tty}
%end
"#,
            sources = self.sources,
            language = self.locale.language,
            encoding = self.locale.encoding,
            keyboard = self.locale.keyboard,
            timezone = self.timezone.0,
            hostname = self.hostname.0,
            install_done = self.install_done(),
        )
    }

    /// Install the OS from its network install ISO.
    pub fn build(&self, worker: &Builder, iso: &Iso) -> Result<BuildOutput> {
        let mut qemu = QemuBuilder::new(worker, OsCategory::Linux)
            .with_iso(iso)?
            // The installer looks for its kickstart on a drive with this label
            .labeled_drive_files(
                *b"OEMDRV     ",
                HashMap::from([
                    ("ks.cfg".to_string(), self.kickstart().into_bytes()),
                    (
                        "passwd".to_string(),
                        self.users.chpasswd_lines().into_bytes(),
                    ),
                ]),
            )?
            .start()?;

        #[rustfmt::skip]
        qemu.vnc.run(vec![
            // The boot menu goes on by itself after a minute, and the
            // kickstart does the rest
            wait_text_serial!(self.install_done()),
            screenshot!(),
        ])?;
        qemu.shutdown_wait()?;
        Ok(BuildOutput::default())
    }
}
