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
    enter, input, key, screenshot, wait_text_ocr, wait_text_serial,
};

use super::{BuildImage, BuildOutput};
use crate::builder::prompt::{Prompt, Prompter, select_from};

/// Ubuntu is a Linux distribution derived from Debian and composed mostly of
/// free and open-source software.
///
/// Upstream: https://ubuntu.com
/// Maintainer: cilki
#[goldboot_macros::Os(architectures(Amd64, Arm64))]
#[derive(Clone, Serialize, Deserialize, Validate, Debug, SmartDefault, goldboot_macros::Prompt)]
#[serde(default)]
pub struct Ubuntu {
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

    pub release: UbuntuRelease,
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

    /// Enable NTP time synchronization
    #[serde(default)]
    pub ntp: Ntp,

    /// Install media. Defaults to the live server ISO of `release` for
    /// `arch`.
    pub iso: Option<Iso>,
}

/// The live server ISO of the default release and architecture.
fn default_iso() -> Iso {
    Iso {
        url: "https://releases.ubuntu.com/resolute/ubuntu-26.04.1-live-server-amd64.iso"
            .parse()
            .unwrap(),
        checksum: Some(
            "sha256:cc8a95cde20f6ced61a322420de00f10cc3c90ced545daa46cb9c1a117f1d927".to_string(),
        ),
    }
}

/// What the installer writes to the serial console once it's done, right
/// before it reboots into the installed system.
const INSTALL_DONE: &str = "goldboot: ubuntu installed";

impl Ubuntu {
    /// The install media: the configured ISO, or else the live server ISO of
    /// the release for the architecture, looked up for any but the default.
    fn iso(&self) -> Result<Iso> {
        match &self.iso {
            Some(iso) => Ok(iso.clone()),
            None if matches!(self.release, UbuntuRelease::V26_04)
                && self.arch.0 == ImageArch::Amd64 =>
            {
                Ok(default_iso())
            }
            None => fetch_ubuntu_iso(self.release, self.arch.0),
        }
    }

    /// Generate the autoinstall document (cloud-init user-data for the
    /// installer). `public_key` is authorized for root, so the build can
    /// reach the installed system over SSH.
    fn generate_autoinstall(&self, public_key: &str) -> String {
        // JSON strings are valid YAML, and take care of the quoting
        let quote = |s: &str| serde_json::to_string(s).unwrap();
        // A block sequence of already formatted items at the given
        // indentation, or an empty flow sequence
        let list = |indent: &str, items: Vec<String>| {
            if items.is_empty() {
                " []".to_string()
            } else {
                items
                    .iter()
                    .map(|item| format!("\n{indent}- {item}"))
                    .collect()
            }
        };

        let packages = list(
            "    ",
            self.packages
                .iter()
                .flat_map(|p| p.0.iter().map(|p| quote(p)))
                .collect(),
        );

        let users = list(
            "      ",
            self.users
                .others()
                .map(|u| {
                    let groups = if u.sudo { "\n        groups: [sudo]" } else { "" };
                    format!(
                        "name: {}\n        plain_text_passwd: {}\n        lock_passwd: false\n        shell: /bin/bash{groups}",
                        quote(&u.username),
                        quote(u.password.expose()),
                    )
                })
                .collect(),
        );

        let late_commands = list(
            "    ",
            [
                "mkdir -p /target/root/.ssh".to_string(),
                format!("echo '{public_key}' > /target/root/.ssh/authorized_keys"),
                "chmod 700 /target/root/.ssh".to_string(),
                "chmod 600 /target/root/.ssh/authorized_keys".to_string(),
                format!("echo '{INSTALL_DONE}' > {}", serial_tty(self.arch.0)),
            ]
            .iter()
            .map(|c| quote(c))
            .collect(),
        );

        format!(
            r#"#cloud-config
autoinstall:
  version: 1
  locale: {locale}
  keyboard:
    layout: {keyboard}
  timezone: {timezone}
  network:
    version: 2
    ethernets:
      any:
        match:
          name: "en*"
        dhcp4: true
  storage:
    layout:
      name: direct
  ssh:
    install-server: true
    allow-pw: true
  packages:{packages}
  user-data:
    hostname: {hostname}
    disable_root: false
    ntp:
      enabled: {ntp}
    chpasswd:
      expire: false
      users:
        - name: root
          password: {root_password}
          type: text
    users:{users}
  late-commands:{late_commands}
  shutdown: reboot
"#,
            locale = quote(&format!(
                "{}.{}",
                self.locale.language, self.locale.encoding
            )),
            keyboard = quote(&self.locale.keyboard),
            timezone = quote(&self.timezone.0),
            hostname = quote(&self.hostname.0),
            ntp = self.ntp.0,
            root_password = quote(self.users.root_password()),
        )
    }
}

impl BuildImage for Ubuntu {
    fn build(&self, worker: &Builder) -> Result<BuildOutput> {
        // The installed system's own sshd is reached with the goldboot key,
        // which the autoinstall authorizes for root
        let qemu_builder = QemuBuilder::new(worker, OsCategory::Linux)
            .with_iso(&self.iso()?)?
            .forward_ssh(22);
        let public_key = String::from_utf8(qemu_builder.ssh_public_key()?)?;
        let mut qemu = qemu_builder.start()?;

        let http = HttpServer::builder()?
            .file(
                "user-data",
                self.generate_autoinstall(public_key.trim()).into_bytes(),
            )?
            .file("meta-data", b"")?
            .serve();

        #[rustfmt::skip]
        qemu.vnc.run(vec![
            // The installer's GRUB menu, whose entries OCR reads unreliably
            wait_text_ocr!("GRUB"),
            // Edit its first entry: its `linux` command is the fourth line,
            // after `setparams`, a blank line, and `set gfxpayload`. Rather
            // than edit that line, whose spacing differs between releases,
            // add a `linux` command after it, which replaces the kernel it
            // loads. Arguments after `---` go to the installed system, so
            // ours go before it.
            input!("e"),
            wait_text_ocr!("setpar"),
            key!("down"),
            key!("down"),
            key!("down"),
            key!("end"),
            enter!(),
            input!(format!(
                "linux /casper/vmlinuz autoinstall 'ds=nocloud;s=http://{}:{}/' ---",
                http.address, http.port
            )),
            key!("ctrl+x"),
            // The autoinstall reports on the serial console when it's done,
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

#[derive(Clone, Copy, Serialize, Deserialize, Debug, EnumIter, Display, Default)]
pub enum UbuntuRelease {
    /// 26.04 LTS (Resolute Raccoon)
    #[serde(rename = "26.04")]
    #[default]
    V26_04,
    /// 25.10 (Questing Quokka) — interim
    #[serde(rename = "25.10")]
    V25_10,
    /// 24.04 LTS (Noble Numbat)
    #[serde(rename = "24.04")]
    V24_04,
    /// 22.04 LTS (Jammy Jellyfish)
    #[serde(rename = "22.04")]
    V22_04,
}

impl UbuntuRelease {
    pub fn codename(&self) -> &'static str {
        match self {
            UbuntuRelease::V26_04 => "resolute",
            UbuntuRelease::V25_10 => "questing",
            UbuntuRelease::V24_04 => "noble",
            UbuntuRelease::V22_04 => "jammy",
        }
    }
}

impl Prompt for UbuntuRelease {
    fn prompt(&mut self, prompter: &mut dyn Prompter) -> Result<()> {
        let items: Vec<UbuntuRelease> = UbuntuRelease::iter().collect();
        *self = select_from(prompter, "Choose Ubuntu release", &items, 0)?;
        Ok(())
    }
}

/// Find the live server ISO of a release's latest point release for an
/// architecture.
pub fn fetch_ubuntu_iso(release: UbuntuRelease, arch: ImageArch) -> Result<Iso> {
    let codename = release.codename();
    // Only amd64 is on the main mirror
    let (directory, arch_str) = match arch {
        ImageArch::Amd64 => (format!("https://releases.ubuntu.com/{codename}"), "amd64"),
        ImageArch::Arm64 => (
            format!("https://cdimage.ubuntu.com/releases/{codename}/release"),
            "arm64",
        ),
        _ => bail!("Unsupported architecture"),
    };

    let sums = reqwest::blocking::get(format!("{directory}/SHA256SUMS"))?
        .error_for_status()?
        .text()?;
    match find_live_server(&sums, arch_str) {
        Some((hash, filename)) => {
            info!(%release, filename, "Using the latest Ubuntu point release");
            Ok(Iso {
                url: format!("{directory}/{filename}").parse()?,
                checksum: Some(format!("sha256:{hash}")),
            })
        }
        None => bail!("No live server ISO for {arch_str} listed in {directory}/SHA256SUMS"),
    }
}

/// The hash and file name of the newest point release's live server ISO for
/// an architecture in a `SHA256SUMS`, which lists every point release.
fn find_live_server<'a>(sums: &'a str, arch: &str) -> Option<(&'a str, &'a str)> {
    let suffix = format!("-live-server-{arch}.iso");
    sums.lines()
        .filter_map(|line| line.split_once(char::is_whitespace))
        .map(|(hash, filename)| (hash, filename.trim().trim_start_matches('*')))
        .filter(|(_, filename)| filename.ends_with(&suffix))
        .max_by_key(|(_, filename)| point_release(filename))
}

/// The version numbers in an ISO's name, e.g. `[24, 4, 5]`.
fn point_release(filename: &str) -> Vec<u32> {
    filename
        .split('-')
        .nth(1)
        .unwrap_or_default()
        .split('.')
        .filter_map(|n| n.parse().ok())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::builder::options::unix_users::UnixUser;
    use roniker::Secret;

    #[test]
    fn newest_point_release_is_found() {
        let sums = "\
c3514bf0056180d09376462a7a1b4f213c1d6e8ea67fae5c25099c6fd3d8274b *ubuntu-24.04.3-live-server-amd64.iso
dba22b48348731494e4ce3925c1b1f458c62375c3f12419fc5e144542f765756 *ubuntu-24.04.10-live-server-arm64+largemem.iso
97f3d7ffb032c3eb3b23d2c8be9cc76e60c2c1f2c0146ba5ba9fe01cafae0fd8 *ubuntu-24.04.5-live-server-amd64.iso
2ee2163c9b901ff5926400e80759088ff3b879982a3956c02100495b489fd555 *ubuntu-24.04.10-live-server-arm64.iso
e907d92eeec9df64163a7e454cbc8d7755e8ddc7ed42f99dbc80c40f1a138433 *ubuntu-24.04-live-server-amd64.iso
";
        assert_eq!(
            find_live_server(sums, "amd64").map(|(_, f)| f),
            Some("ubuntu-24.04.5-live-server-amd64.iso")
        );
        assert_eq!(
            find_live_server(sums, "arm64").map(|(_, f)| f),
            Some("ubuntu-24.04.10-live-server-arm64.iso")
        );
    }

    #[test]
    fn default_release_uses_the_pinned_iso() -> Result<()> {
        assert_eq!(Ubuntu::default().iso()?.url, default_iso().url);
        Ok(())
    }

    fn autoinstall(ubuntu: &Ubuntu) -> serde_yaml_ng::Value {
        let document = ubuntu.generate_autoinstall("ssh-ed25519 AAAA key");
        assert!(document.starts_with("#cloud-config\n"));
        serde_yaml_ng::from_str::<serde_yaml_ng::Value>(&document).unwrap()["autoinstall"].clone()
    }

    #[test]
    fn autoinstall_is_valid_yaml() {
        let config = autoinstall(&Ubuntu::default());
        assert_eq!(config["version"], 1);
        assert!(config["packages"].as_sequence().unwrap().is_empty());
        assert!(
            config["user-data"]["users"]
                .as_sequence()
                .unwrap()
                .is_empty()
        );
        let commands = config["late-commands"].as_sequence().unwrap();
        assert!(
            commands[1]
                .as_str()
                .unwrap()
                .contains("ssh-ed25519 AAAA key")
        );
        assert!(
            commands
                .last()
                .unwrap()
                .as_str()
                .unwrap()
                .contains(INSTALL_DONE)
        );
    }

    #[test]
    fn users_and_packages_are_listed() {
        let ubuntu = Ubuntu {
            packages: Some(Packages(vec!["vim".into(), "htop".into()])),
            users: UnixUsers(vec![
                UnixUser {
                    username: "root".into(),
                    password: Secret::new("t'oor".into()),
                    sudo: false,
                },
                UnixUser {
                    username: "alice".into(),
                    password: Secret::new("it's: \"quoted\"".into()),
                    sudo: true,
                },
            ]),
            ..Default::default()
        };
        let config = autoinstall(&ubuntu);
        assert_eq!(config["packages"][1], "htop");
        let root = &config["user-data"]["chpasswd"]["users"][0];
        assert_eq!(root["name"], "root");
        assert_eq!(root["password"], "t'oor");
        // Root is only given its password, not created
        assert_eq!(config["user-data"]["users"].as_sequence().unwrap().len(), 1);
        let alice = &config["user-data"]["users"][0];
        assert_eq!(alice["name"], "alice");
        assert_eq!(alice["plain_text_passwd"], "it's: \"quoted\"");
        assert_eq!(alice["groups"][0], "sudo");
    }
}
