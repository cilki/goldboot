//! The install that Debian and the distributions made from it share: their
//! installer reads its answers from a preseed, fetched over HTTP.

use crate::{
    builder::{
        Builder,
        http::HttpServer,
        options::iso::Iso,
        os::{BuildOutput, SystemOptions},
        qemu::{GuestConnection, OsCategory, QemuBuilder, serial_tty},
        vnc::VncCmd,
    },
    enter, input, key, screenshot, wait_text_ocr, wait_text_serial,
};
use anyhow::{Context, Result};
use goldboot_image::ImageArch;

/// The boot loader of the install media, in whose menu the build gives the
/// installer its kernel arguments.
pub enum BootMenu {
    /// GRUB, with the installer's kernel in the ISO's `install.<arch>`
    /// directory
    Grub,
    /// Syslinux, whose first entry starts the text installer
    Syslinux,
}

/// An unattended install with the Debian installer.
pub struct PreseedInstall {
    /// What the OS is called in the build's log
    pub os: &'static str,
    pub menu: BootMenu,
    /// Arguments for the installer's kernel, besides those every install needs
    pub kernel_args: &'static str,
    /// The answers that are the distribution's own: where its packages come
    /// from (`mirror/...`), and to the questions only its installer asks
    pub answers: String,
    /// The tasksel task to install
    pub task: &'static str,
    /// Run by the installer once the system is installed, where `in-target`
    /// runs a command in that system
    pub late_commands: &'static [&'static str],
    /// Run in the installed system at the very end, when the build can't log
    /// in again anymore
    pub final_commands: &'static [&'static str],
    pub system: SystemOptions,
}

/// The kernel argument that has the installer run on the VM's screen. On arm64
/// it otherwise runs on the serial port, which the kernel prefers there, and on
/// a serial port it has no languages but English: it stops to ask for another
/// one than the preseed's. It doesn't recognize `tty0`.
fn console_arg(arch: ImageArch) -> &'static str {
    match arch {
        ImageArch::Arm64 => "console=tty1 ",
        _ => "",
    }
}

/// The installer's log
const SYSLOG: &str = "/var/log/syslog";

/// Shell commands that wait for a step of the installer to fail, which leaves it
/// at a question nobody answers. Then they print the end of its log and
/// [`INSTALL_FAILED`](super::serial::INSTALL_FAILED). The log can have these
/// commands in it too, so neither their pattern nor the build may match them.
fn report_failure(log: &str) -> String {
    format!(
        "until grep -q \"Menu item '[a-z0-9-]*' failed\" {log}; do sleep 2; done; \
         grep -v ' kernel: ' {log} | tail -n 12; echo 'goldboot: install' failed"
    )
}

impl PreseedInstall {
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
        if self.system.users.others().any(|user| user.sudo) {
            packages.push("sudo");
        }
        packages.extend(self.system.packages.iter().map(String::as_str));

        format!(
            r#"#_preseed_V1
# Shows that the install is getting somewhere: the installer itself only uses
# the serial console on machines without a screen of their own
d-i preseed/early_command string tail -f {SYSLOG} </dev/null >{tty} 2>/dev/null & ({report_failure}) </dev/null >{tty} 2>/dev/null &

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
{answers}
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
            tty = serial_tty(self.system.arch),
            report_failure = report_failure(SYSLOG),
            answers = self.answers,
            task = self.task,
            language = self.system.locale.language,
            encoding = self.system.locale.encoding,
            keyboard = self.system.locale.keyboard,
            hostname = self.system.hostname.0,
            timezone = self.system.timezone.0,
            ntp = self.system.ntp.0,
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

        for user in self.system.users.others() {
            cmds.push(format!(
                "in-target useradd -m -s /bin/bash {}",
                user.username
            ));
            if user.sudo {
                cmds.push(format!("in-target usermod -aG sudo {}", user.username));
            }
        }

        cmds.extend(self.late_commands.iter().map(ToString::to_string));

        // The installer logs these commands before it runs them, and the log
        // goes to the serial console too: the quotes keep the message apart
        // from the command
        cmds.push(format!(
            "echo 'goldboot: {}' installed > {}",
            self.os,
            serial_tty(self.system.arch)
        ));
        cmds.join("; ")
    }

    /// What starts the installer with the given kernel arguments from the
    /// boot menu of the install media.
    #[rustfmt::skip]
    fn menu_steps(&self, args: &str) -> Vec<VncCmd> {
        match self.menu {
            BootMenu::Grub => {
                // Where the installer is on the ISO
                let installer = match self.system.arch {
                    ImageArch::Arm64 => "install.a64",
                    _ => "install.amd",
                };
                vec![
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
                    input!(format!("linux /{installer}/vmlinuz {args}")),
                    key!("ctrl+x"),
                ]
            }
            BootMenu::Syslinux => vec![
                // The menu waits for a choice. OCR misreads some of it.
                wait_text_ocr!("Rescue mode"),
                // Edit the command line of the first entry, the text
                // installer's, which ends with `--- quiet` like ours
                key!("tab"),
                key!("ctrl+w"),
                key!("ctrl+w"),
                enter!(args),
            ],
        }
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

        // The network, and with it the hostname, is set up before the preseed
        // is fetched. Kali's installer has a hostname of its own, which only
        // netcfg/hostname overrides. Arguments after `---` go to the installed
        // system too, so ours go before it.
        let args = format!(
            "auto=true priority=critical url=http://{}:{}/preseed.cfg netcfg/hostname={} domain= {}{} --- quiet",
            HttpServer::ADDRESS,
            http.port,
            self.system.hostname.0,
            console_arg(self.system.arch),
            self.kernel_args
        );
        let mut steps = self.menu_steps(&args);
        // The preseed reports on the serial console when it's done, then the
        // installer reboots into the installed system
        steps.push(wait_text_serial!(self.install_done()));
        qemu.vnc.run(steps)?;

        let mut ssh = qemu.ssh("root")?;
        // The installed system's console, before anything blanks it
        qemu.vnc.run(vec![screenshot!()])?;

        // The installer takes UTC for a time zone it doesn't know. Debian has the
        // tz database's older names (`US/Eastern`) in a package of their own.
        let timezone = &self.system.timezone.0;
        ssh.run(&format!("test -f /usr/share/zoneinfo/{timezone}"))
            .with_context(|| format!("{} has no time zone '{timezone}'", self.os))?;

        self.system.users.set_passwords(&mut ssh)?;

        // The build's key must not stay authorized in the image
        ssh.run("rm -f /root/.ssh/authorized_keys")?;
        for command in self.final_commands {
            ssh.run(command)?;
        }
        qemu.shutdown(ssh, "poweroff")?;
        Ok(BuildOutput::default())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::builder::{
        options::arch::Arch,
        os::{UnixOs, debian::Debian},
        serial::INSTALL_FAILED,
    };

    #[test]
    fn install_is_followed_on_the_serial_console() {
        for (arch, tty) in [
            (ImageArch::Amd64, "/dev/ttyS0"),
            (ImageArch::Arm64, "/dev/ttyAMA0"),
        ] {
            let install = PreseedInstall {
                os: "debian",
                menu: BootMenu::Grub,
                kernel_args: "",
                answers: String::new(),
                task: "minimal",
                late_commands: &[],
                final_commands: &[],
                system: Debian {
                    arch: Arch(arch),
                    ..Default::default()
                }
                .system(),
            };
            let preseed = install.preseed("key");
            assert!(
                preseed.contains(&format!("tail -f /var/log/syslog </dev/null >{tty}")),
                "{preseed}"
            );
            // The log has the commands of the preseed in it, which must not
            // pass for the message that the install is done
            assert!(preseed.contains(&format!("installed > {tty}")), "{preseed}");
            assert!(!preseed.contains(&install.install_done()), "{preseed}");
            assert!(!preseed.contains(INSTALL_FAILED), "{preseed}");
        }
    }

    #[test]
    fn a_failed_step_is_reported() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("syslog");
        let script = report_failure(log.to_str().unwrap());
        // What the log of Debian 13's installer has, after the script itself
        std::fs::write(&log, format!("preseed: running {script}\n")).unwrap();
        let mut report = std::process::Command::new("sh")
            .args(["-c", &script])
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        std::thread::sleep(std::time::Duration::from_secs(1));
        assert!(report.try_wait().unwrap().is_none(), "nothing failed yet");

        std::fs::write(
            &log,
            "Jan  1 09:38:43 in-target: E: Unable to locate package htopp\n\
             Jan  1 09:38:43 kernel: [  214.872021] ISO 9660 Extensions: RRIP_1991A\n\
             Jan  1 09:38:43 main-menu[335]: WARNING **: Configuring 'pkgsel' failed with error code 100\n\
             Jan  1 09:38:43 main-menu[335]: WARNING **: Menu item 'pkgsel' failed.\n",
        )
        .unwrap();
        let output = String::from_utf8(report.wait_with_output().unwrap().stdout).unwrap();
        assert!(
            output.contains("Unable to locate package htopp"),
            "{output}"
        );
        assert!(!output.contains("ISO 9660"), "{output}");
        assert!(output.ends_with(&format!("{INSTALL_FAILED}\n")), "{output}");
    }
}
