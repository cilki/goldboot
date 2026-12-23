use crate::builder::options::vm::{Cpus, Memory};
use anyhow::{Result, bail};
use goldboot_image::ImageArch;
use serde::{Deserialize, Serialize};
use smart_default::SmartDefault;
use strum::{Display, EnumIter, IntoEnumIterator};
use tracing::info;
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
use crate::builder::prompt::{Prompt, Prompter, select_from};

/// Debian is a Linux distribution composed of free and open-source software and
/// optionally non-free firmware or software developed by the community-supported
/// Debian Project.
///
/// Upstream: https://www.debian.org
/// Maintainer: cilki
#[goldboot_macros::Os(architectures(Amd64, Arm64))]
#[derive(Clone, Serialize, Deserialize, Validate, Debug, SmartDefault, goldboot_macros::Prompt)]
#[serde(default)]
pub struct Debian {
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

    pub edition: DebianEdition,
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

    /// Install media. Defaults to the netinst ISO of `edition` for `arch`.
    pub iso: Option<Iso>,
}

/// The netinst ISO of the default edition and architecture.
fn default_iso() -> Iso {
    Iso {
        url: "https://cdimage.debian.org/cdimage/release/current/amd64/iso-cd/debian-13.8.0-amd64-netinst.iso".parse().unwrap(),
        checksum: Some("sha256:3770c7a54890f7574a68a8b402e553806a81d6bccfb379554caad3a9a857931e".to_string()),
    }
}

/// What the installer writes to the serial console once it's done, right
/// before it reboots into the installed system.
const INSTALL_DONE: &str = "goldboot: debian installed";

impl Debian {
    /// The install media: the configured ISO, or else the netinst ISO of the
    /// edition for the architecture, looked up for any but the default.
    fn iso(&self) -> Result<Iso> {
        match &self.iso {
            Some(iso) => Ok(iso.clone()),
            None if matches!(self.edition, DebianEdition::Trixie)
                && self.arch.0 == ImageArch::Amd64 =>
            {
                Ok(default_iso())
            }
            None => fetch_debian_iso(self.edition, self.arch.0),
        }
    }

    /// The preseed answering the installer's questions. `public_key` is
    /// authorized for root, so the build can reach the installed system over
    /// SSH.
    fn generate_preseed(&self, public_key: &str) -> String {
        let root_password = self.users.root_password();

        let extra_packages = {
            let mut pkgs = vec!["openssh-server".to_string()];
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
d-i mirror/http/hostname string http.us.debian.org
d-i mirror/http/directory string /debian
d-i mirror/http/proxy string

### Account setup
d-i passwd/root-login boolean true
d-i passwd/make-user boolean false
d-i passwd/root-password password {root_password}
d-i passwd/root-password-again password {root_password}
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
tasksel tasksel/first multiselect minimal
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
            root_password = root_password,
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
            cmds.push(format!(
                "in-target sh -c \"echo '{}:{}' | chpasswd\"",
                user.username,
                user.password.expose()
            ));
            if user.sudo {
                cmds.push(format!("in-target usermod -aG sudo {}", user.username));
            }
        }

        cmds.push(format!(
            "echo '{INSTALL_DONE}' > {}",
            serial_tty(self.arch.0)
        ));
        cmds.join("; ")
    }
}

impl BuildImage for Debian {
    fn build(&self, worker: &Builder) -> Result<BuildOutput> {
        // The installed system's own sshd is reached with the goldboot key,
        // which the preseed authorizes for root
        let qemu_builder = QemuBuilder::new(worker, OsCategory::Linux)
            .with_iso(&self.iso()?)?
            .forward_ssh(22);
        let public_key = String::from_utf8(qemu_builder.ssh_public_key()?)?;
        let mut qemu = qemu_builder.start()?;

        let http = HttpServer::builder()?
            .file(
                "preseed.cfg",
                self.generate_preseed(public_key.trim()).into_bytes(),
            )?
            .serve();

        #[rustfmt::skip]
        qemu.vnc.run(vec![
            // The installer's GRUB menu, whose entries OCR reads unreliably
            wait_text_ocr!("GRUB"),
            // Edit the text installer's entry: its kernel command line is
            // the fourth line, after `setparams`, a blank line, and `set
            // background_color`
            key!("down"),
            input!("e"),
            wait_text_ocr!("setpar"),
            key!("down"),
            key!("down"),
            key!("down"),
            key!("end"),
            // The network, and with it the hostname, is set up before the
            // preseed is fetched, so the hostname is given here too
            input!(format!(
                " auto=true priority=critical url=http://{}:{}/preseed.cfg hostname={} domain=",
                http.address, http.port, self.hostname.0
            )),
            key!("ctrl+x"),
            // The preseed reports on the serial console when it's done,
            // then the installer reboots into the installed system
            wait_text_serial!(INSTALL_DONE),
        ])?;

        let mut ssh = qemu.ssh("root")?;
        // The installed system's console, before anything blanks it
        qemu.vnc.run(vec![screenshot!()])?;

        // The build's key must not stay authorized in the image
        ssh.run("rm -f /root/.ssh/authorized_keys")?;
        qemu.shutdown(ssh, "poweroff")?;
        Ok(BuildOutput::default())
    }
}

#[derive(Clone, Copy, Serialize, Deserialize, Debug, Default, EnumIter, Display)]
pub enum DebianEdition {
    /// Trixie — current stable (Debian 13)
    #[default]
    Trixie,
    /// Bookworm — oldstable (Debian 12)
    Bookworm,
    /// Bullseye — oldoldstable (Debian 11)
    Bullseye,
    /// Forky — testing (Debian 14)
    Forky,
    /// Sid — unstable
    Sid,
}

impl Prompt for DebianEdition {
    fn prompt(&mut self, prompter: &mut dyn Prompter) -> Result<()> {
        let items: Vec<DebianEdition> = DebianEdition::iter().collect();
        *self = select_from(prompter, "Choose Debian edition", &items, 0)?;
        Ok(())
    }
}

/// Find the netinst ISO of an edition's latest point release for an
/// architecture.
pub fn fetch_debian_iso(edition: DebianEdition, arch: ImageArch) -> Result<Iso> {
    let arch_str = match arch {
        ImageArch::Amd64 => "amd64",
        ImageArch::Arm64 => "arm64",
        ImageArch::I386 => "i386",
        _ => bail!("Unsupported architecture"),
    };
    let version_path = match edition {
        DebianEdition::Bullseye => "archive/latest-oldoldstable",
        DebianEdition::Bookworm => "archive/latest-oldstable",
        DebianEdition::Trixie => "release/current",
        _ => bail!(
            "Debian has no install media of its own for {edition}; give an `iso` to install it from"
        ),
    };
    let directory = format!("https://cdimage.debian.org/cdimage/{version_path}/{arch_str}/iso-cd");

    let sums = reqwest::blocking::get(format!("{directory}/SHA256SUMS"))?
        .error_for_status()?
        .text()?;
    match find_netinst(&sums) {
        Some((hash, filename)) => {
            info!(%edition, filename, "Using the latest Debian point release");
            Ok(Iso {
                url: format!("{directory}/{filename}").parse()?,
                checksum: Some(format!("sha256:{hash}")),
            })
        }
        None => bail!("No netinst ISO listed in {directory}/SHA256SUMS"),
    }
}

/// The hash and file name of the netinst ISO in a `SHA256SUMS`, which also
/// lists variants of it (`debian-edu-`, `debian-mac-`).
fn find_netinst(sums: &str) -> Option<(&str, &str)> {
    sums.lines()
        .filter_map(|line| line.split_once(char::is_whitespace))
        .map(|(hash, filename)| (hash, filename.trim().trim_start_matches('*')))
        .find(|(_, filename)| {
            filename.ends_with("-netinst.iso")
                && filename
                    .strip_prefix("debian-")
                    .is_some_and(|version| version.starts_with(|c: char| c.is_ascii_digit()))
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn netinst_is_found_among_its_variants() {
        let sums = "\
cd4462c06aa8892e692c0c4b9c17802f38c8ab8690e85cbfb5ccaa5956e9af17  debian-edu-12.15.0-amd64-netinst.iso
f38c6942279c05c2ae6d4a4ac81c868bb65a578ee5cbd8cea49009f10c20b262  debian-12.15.0-amd64-netinst.iso
47a85c1cecb0fd1f8b2a93eaa5b0eb851a7aaf8688fe496fac6eb433c44e5b88  debian-mac-12.15.0-amd64-netinst.iso
";
        assert_eq!(
            find_netinst(sums),
            Some((
                "f38c6942279c05c2ae6d4a4ac81c868bb65a578ee5cbd8cea49009f10c20b262",
                "debian-12.15.0-amd64-netinst.iso"
            ))
        );
    }

    #[test]
    fn default_edition_uses_the_pinned_iso() -> Result<()> {
        assert_eq!(Debian::default().iso()?.url, default_iso().url);
        Ok(())
    }
}
