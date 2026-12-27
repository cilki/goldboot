//! The install that Debian and Kali share: their installer reads its answers
//! from a preseed, fetched over HTTP.

use crate::{
    builder::{
        Builder,
        http::HttpServer,
        options::{
            hostname::Hostname, iso::Iso, locale::Locale, ntp::Ntp, packages::Packages,
            timezone::Timezone, unix_users::UnixUsers,
        },
        os::BuildOutput,
        qemu::{GuestConnection, OsCategory, QemuBuilder, serial_tty},
    },
    input, key, screenshot, wait_text_ocr, wait_text_serial,
};
use anyhow::Result;
use goldboot_image::ImageArch;

/// An unattended install with the Debian installer.
pub struct PreseedInstall<'a> {
    /// What the OS is called in the build's log
    pub os: &'a str,
    pub arch: ImageArch,
    /// Arguments for the installer's kernel, besides those every install needs
    pub kernel_args: &'a str,
    /// The answers (`mirror/...`) for where packages come from
    pub mirror: &'a str,
    /// The tasksel task to install
    pub task: &'a str,
    /// Run in the installed system at the very end, when the build can't log
    /// in again anymore
    pub final_commands: &'a [&'a str],
    pub hostname: &'a Hostname,
    pub users: &'a UnixUsers,
    pub packages: Option<&'a Packages>,
    pub timezone: &'a Timezone,
    pub locale: &'a Locale,
    pub ntp: &'a Ntp,
}

impl PreseedInstall<'_> {
    /// What the installer writes to the serial console once it's done, right
    /// before it reboots into the installed system.
    fn install_done(&self) -> String {
        format!("goldboot: {} installed", self.os)
    }

    /// The preseed answering the installer's questions. `public_key` is
    /// authorized for root, so the build can reach the installed system over
    /// SSH.
    pub fn preseed(&self, public_key: &str) -> String {
        let mut packages = vec!["openssh-server"];
        // The installer leaves it out when root has a password
        if self.users.others().any(|user| user.sudo) {
            packages.push("sudo");
        }
        packages.extend(self.packages.iter().flat_map(|p| &p.0).map(String::as_str));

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
{mirror}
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
tasksel tasksel/first multiselect {task}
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
            mirror = self.mirror,
            task = self.task,
            language = self.locale.language,
            encoding = self.locale.encoding,
            keyboard = self.locale.keyboard,
            hostname = self.hostname.0,
            timezone = self.timezone.0,
            ntp = self.ntp.0,
            extra_packages = packages.join(" "),
            late_command = self.late_command(public_key),
        )
    }

    fn late_command(&self, public_key: &str) -> String {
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
            "echo '{}' > {}",
            self.install_done(),
            serial_tty(self.arch)
        ));
        cmds.join("; ")
    }

    /// Install the OS from its netinst ISO.
    pub fn build(&self, worker: &Builder, iso: &Iso) -> Result<BuildOutput> {
        // The installed system's own sshd is reached with the goldboot key,
        // which the preseed authorizes for root
        let qemu_builder = QemuBuilder::new(worker, OsCategory::Linux)
            .with_iso(iso)?
            .forward_ssh(22);
        let public_key = String::from_utf8(qemu_builder.ssh_public_key()?)?;
        let mut qemu = qemu_builder.start()?;

        let http =
            HttpServer::serve([("preseed.cfg", self.preseed(public_key.trim()).into_bytes())])?;

        // Where the installer is on the ISO
        let installer = match self.arch {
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
            // Replace the line, which on Kali has a preseed of its own for a
            // system with a desktop
            key!("ctrl+a"),
            key!("ctrl+k"),
            // The network, and with it the hostname, is set up before the
            // preseed is fetched. Kali's installer has a hostname of its own,
            // which only netcfg/hostname overrides. Arguments after `---` go to
            // the installed system too, so ours go before it.
            input!(format!(
                "linux /{installer}/vmlinuz auto=true priority=critical url=http://{}:{}/preseed.cfg netcfg/hostname={} domain= {} --- quiet",
                HttpServer::ADDRESS, http.port, self.hostname.0, self.kernel_args
            )),
            key!("ctrl+x"),
            // The preseed reports on the serial console when it's done,
            // then the installer reboots into the installed system
            wait_text_serial!(self.install_done()),
        ])?;

        let mut ssh = qemu.ssh("root")?;
        // The installed system's console, before anything blanks it
        qemu.vnc.run(vec![screenshot!()])?;

        self.users.set_passwords(&mut ssh)?;

        // The build's key must not stay authorized in the image
        ssh.run("rm -f /root/.ssh/authorized_keys")?;
        for command in self.final_commands {
            ssh.run(command)?;
        }
        qemu.shutdown(ssh, "poweroff")?;
        Ok(BuildOutput::default())
    }
}
