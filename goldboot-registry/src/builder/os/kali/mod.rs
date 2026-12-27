use crate::builder::options::vm::{Cpus, Memory};
use anyhow::{Result, bail};
use goldboot_image::ImageArch;
use serde::{Deserialize, Serialize};
use smart_default::SmartDefault;
use validator::Validate;

use crate::{
    builder::{
        Builder,
        http::HttpServer,
        options::{
            arch::Arch, hostname::Hostname, image_name::ImageName, iso::Iso, locale::Locale,
            minimum_size::MinimumSize, ntp::Ntp, packages::Packages, timezone::Timezone,
            unix_users::UnixUsers,
        },
        qemu::{GuestConnection, OsCategory, QemuBuilder, serial_tty},
    },
    input, key, screenshot, wait_text_ocr, wait_text_serial,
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

/// What the installer writes to the serial console once it's done, right
/// before it reboots into the installed system.
const INSTALL_DONE: &str = "goldboot: kali installed";

/// Has the SSH server make the host keys it's missing when it starts.
const HOST_KEYS_DROP_IN: &str = r"[Service]\nExecStartPre=\nExecStartPre=/usr/bin/ssh-keygen -A\nExecStartPre=/usr/sbin/sshd -t\n";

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

    /// The preseed answering the installer's questions. `public_key` is
    /// authorized for root, so the build can reach the installed system over
    /// SSH.
    fn generate_preseed(&self, public_key: &str) -> String {
        let extra_packages = {
            let mut pkgs = vec!["openssh-server".to_string()];
            // The installer leaves it out when root has a password
            if self.users.others().any(|user| user.sudo) {
                pkgs.push("sudo".to_string());
            }
            if let Some(packages) = &self.packages {
                pkgs.extend(packages.0.iter().cloned());
            }
            pkgs.join(" ")
        };

        let late_command = self.generate_late_command(public_key);

        format!(
            r#"#_preseed_V1
### Localization
d-i debian-installer/locale string {language}.{encoding}
d-i keyboard-configuration/xkb-keymap select {keyboard}

### Network configuration
d-i netcfg/choose_interface select auto
d-i netcfg/get_hostname string {hostname}
d-i netcfg/get_domain string
d-i netcfg/wireless_wep string

### Mirror settings
d-i mirror/country string manual
d-i mirror/http/hostname string http.kali.org
d-i mirror/http/directory string /kali
d-i mirror/suite string kali-rolling
d-i mirror/codename string kali-rolling
d-i mirror/http/proxy string

### Account setup
d-i passwd/root-login boolean true
d-i passwd/make-user boolean false
# A placeholder: the users' passwords are set over SSH, because the installer
# leaves a copy of its answers in the image
d-i passwd/root-password password goldboot
d-i passwd/root-password-again password goldboot
d-i passwd/auto-login boolean true

### Clock and time zone setup
d-i clock-setup/utc boolean true
d-i time/zone string {timezone}
d-i clock-setup/ntp boolean {ntp}

### Partitioning
d-i partman-auto/disk string /dev/vda
d-i partman-auto/method string regular
d-i partman-auto-lvm/guided_size string max
d-i partman-lvm/device_remove_lvm boolean true
d-i partman-md/device_remove_md boolean true
d-i partman-lvm/confirm boolean true
d-i partman-lvm/confirm_nooverwrite boolean true
d-i partman-auto/choose_recipe select atomic
d-i partman-partitioning/confirm_write_new_label boolean true
d-i partman/choose_partition select finish
d-i partman/confirm boolean true
d-i partman/confirm_nooverwrite boolean true
d-i partman-efi/non_efi_system boolean true
d-i partman-partitioning/choose_label select gpt
d-i partman-partitioning/default_label string gpt
d-i partman-md/confirm boolean true

### Package selection
tasksel tasksel/first multiselect standard
d-i pkgsel/include string {extra_packages}
d-i pkgsel/upgrade select safe-upgrade

### Boot loader installation
d-i grub-installer/only_debian boolean true
d-i grub-installer/with_other_os boolean true
# Deployed images start out with empty NVRAM, so the loader must be where
# firmware looks by default
d-i grub-installer/force-efi-extra-removable boolean true

### Finishing up
d-i finish-install/reboot_in_progress note
d-i preseed/late_command string {late_command}
"#,
            language = self.locale.language,
            encoding = self.locale.encoding,
            keyboard = self.locale.keyboard,
            hostname = self.hostname.0,
            timezone = self.timezone.0,
            ntp = self.ntp.0,
            extra_packages = extra_packages,
            late_command = late_command,
        )
    }

    fn generate_late_command(&self, public_key: &str) -> String {
        let mut cmds: Vec<String> = vec![
            "mkdir -p /target/root/.ssh".to_string(),
            format!("echo '{public_key}' > /target/root/.ssh/authorized_keys"),
            "chmod 700 /target/root/.ssh".to_string(),
            "chmod 600 /target/root/.ssh/authorized_keys".to_string(),
        ];

        for user in self.users.others() {
            cmds.push(format!(
                "in-target useradd -m -s /bin/bash {}",
                user.username
            ));
            if user.sudo {
                cmds.push(format!("in-target usermod -aG sudo {}", user.username));
            }
        }

        // Kali doesn't start the network services that packages install
        cmds.push("in-target systemctl enable ssh".to_string());

        cmds.push(format!(
            "echo '{INSTALL_DONE}' > {}",
            serial_tty(self.arch.0)
        ));
        cmds.join("; ")
    }
}

impl BuildImage for Kali {
    fn build(&self, worker: &Builder) -> Result<BuildOutput> {
        // The installed system's own sshd is reached with the goldboot key,
        // which the preseed authorizes for root
        let qemu_builder = QemuBuilder::new(worker, OsCategory::Linux)
            .with_iso(&self.iso()?)?
            .forward_ssh(22);
        let public_key = String::from_utf8(qemu_builder.ssh_public_key()?)?;
        let mut qemu = qemu_builder.start()?;

        let http = HttpServer::serve([(
            "preseed.cfg",
            self.generate_preseed(public_key.trim()).into_bytes(),
        )])?;

        // Where the installer is on the ISO
        let installer = match self.arch.0 {
            ImageArch::Arm64 => "install.a64",
            _ => "install.amd",
        };

        #[rustfmt::skip]
        qemu.vnc.run(vec![
            // The installer's GRUB menu, whose entries OCR reads unreliably
            wait_text_ocr!("GRUB"),
            // Edit the text installer's entry: its kernel command line is
            // the fourth line, after `setparams`, a blank line, and `set
            // background_color`
            key!("down"),
            input!("e"),
            wait_text_ocr!("(?i)setpar"),
            key!("down"),
            key!("down"),
            key!("down"),
            // Replace the line, which has a preseed of its own for a system
            // with a desktop
            key!("ctrl+a"),
            key!("ctrl+k"),
            // The network, and with it the hostname, is set up before the
            // preseed is fetched. The installer has a hostname of its own,
            // which only netcfg/hostname overrides. The interface has to be
            // called what Kali calls it, which turns off predictable names
            input!(format!(
                "linux /{installer}/vmlinuz auto=true priority=critical url=http://{}:{}/preseed.cfg netcfg/hostname={} domain= net.ifnames=0 --- quiet",
                HttpServer::ADDRESS, http.port, self.hostname.0
            )),
            key!("ctrl+x"),
            // The preseed reports on the serial console when it's done,
            // then the installer reboots into the installed system
            wait_text_serial!(INSTALL_DONE),
        ])?;

        let mut ssh = qemu.ssh("root")?;
        // The installed system's console, before anything blanks it
        qemu.vnc.run(vec![screenshot!()])?;

        self.users.set_passwords(&mut ssh)?;

        // The build's key must not stay authorized in the image
        ssh.run("rm -f /root/.ssh/authorized_keys")?;
        // Nor may the host keys, which every machine would share. The unit only
        // checks for them, so have it make them
        ssh.run("rm -f /etc/ssh/ssh_host_*")?;
        ssh.run("mkdir -p /etc/systemd/system/ssh.service.d")?;
        ssh.run(&format!(
            "printf '{HOST_KEYS_DROP_IN}' >/etc/systemd/system/ssh.service.d/host-keys.conf"
        ))?;
        // As Kali has it
        ssh.run("systemctl disable ssh")?;
        qemu.shutdown(ssh, "poweroff")?;
        Ok(BuildOutput::default())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::builder::options::unix_users::UnixUser;
    use roniker::Secret;

    #[test]
    fn sudo_is_installed_for_the_users_who_get_it() {
        let included = |sudo| {
            let mut os = Kali::default();
            os.users.0.push(UnixUser {
                username: "alice".into(),
                password: Secret::new("pw".into()),
                sudo,
            });
            let preseed = os.generate_preseed("key");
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
        let mut os = Kali {
            users: UnixUsers::with_root("hunter2"),
            ..Default::default()
        };
        os.users.0.push(UnixUser {
            username: "alice".into(),
            password: Secret::new("swordfish".into()),
            sudo: false,
        });
        let preseed = os.generate_preseed("key");
        assert!(
            preseed.contains("useradd -m -s /bin/bash alice"),
            "{preseed}"
        );
        for password in ["hunter2", "swordfish"] {
            assert!(!preseed.contains(password), "{preseed}");
        }
    }
}
