use crate::builder::options::vm::{Cpus, Memory};
use anyhow::{Result, bail};
use goldboot_image::ImageArch;
use serde::{Deserialize, Serialize};
use smart_default::SmartDefault;
use std::io::{BufRead, BufReader};
use strum::{Display, EnumIter, IntoEnumIterator};
use validator::Validate;

use crate::{
    builder::{
        Builder,
        http::HttpServer,
        options::{
            arch::Arch, hostname::Hostname, iso::Iso, locale::Locale, minimum_size::MinimumSize,
            ntp::Ntp, packages::Packages, root_password::RootPassword, timezone::Timezone,
            unix_users::UnixUsers,
        },
        qemu::{OsCategory, QemuBuilder},
    },
    input, key, screenshot, wait_text_ocr, wait_text_serial,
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
pub struct Ubuntu {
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
    #[serde(default)]
    pub root_password: RootPassword,

    /// Additional user accounts to create
    pub users: Option<UnixUsers>,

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

    #[default(Iso {
        url: "https://releases.ubuntu.com/noble/ubuntu-24.04.5-live-server-amd64.iso".parse().unwrap(),
        checksum: Some("sha256:97f3d7ffb032c3eb3b23d2c8be9cc76e60c2c1f2c0146ba5ba9fe01cafae0fd8".to_string()),
    })]
    pub iso: Iso,
}

/// What the installer writes to the serial console once it's done, right
/// before it reboots into the installed system.
const INSTALL_DONE: &str = "goldboot: ubuntu installed";

impl Ubuntu {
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
                .iter()
                .flat_map(|users| users.0.iter())
                .map(|u| {
                    let groups = if u.sudo { "\n        groups: [sudo]" } else { "" };
                    format!(
                        "name: {}\n        plain_text_passwd: {}\n        lock_passwd: false\n        shell: /bin/bash{groups}",
                        quote(&u.username),
                        quote(&u.password),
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
                format!("echo '{INSTALL_DONE}' > /dev/ttyS0"),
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
            root_password = quote(&self.root_password.plaintext()),
        )
    }
}

impl BuildImage for Ubuntu {
    fn build(&self, worker: &Builder) -> Result<BuildOutput> {
        // The installed system's own sshd is reached with the goldboot key,
        // which the autoinstall authorizes for root
        let qemu_builder = QemuBuilder::new(worker, OsCategory::Linux)
            .with_iso(&self.iso)?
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
            // Edit its first entry: the kernel command line is the fourth
            // line, after `setparams`, a blank line, and `set gfxpayload`.
            // It ends with the `---` that separates the installer's
            // arguments from the installed system's.
            input!("e"),
            wait_text_ocr!("setpar"),
            key!("down"),
            key!("down"),
            key!("down"),
            key!("end"),
            key!("left"),
            key!("left"),
            key!("left"),
            input!(format!(
                "autoinstall 'ds=nocloud;s=http://{}:{}/' ",
                http.address, http.port
            )),
            key!("ctrl+x"),
            // The autoinstall reports on the serial console when it's done,
            // then the installer reboots into the installed system
            wait_text_serial!(INSTALL_DONE),
        ])?;

        let ssh = qemu.ssh("root")?;
        // The installed system's console, before anything blanks it
        qemu.vnc.run(vec![screenshot!()])?;
        qemu.shutdown(ssh, "poweroff")?;
        Ok(BuildOutput::default())
    }
}

#[derive(Clone, Copy, Serialize, Deserialize, Debug, EnumIter, Display, Default)]
pub enum UbuntuRelease {
    /// 25.10 (Questing Quokka) — interim
    #[serde(rename = "25.10")]
    V25_10,
    /// 24.04 LTS (Noble Numbat)
    #[serde(rename = "24.04")]
    #[default]
    V24_04,
    /// 22.04 LTS (Jammy Jellyfish)
    #[serde(rename = "22.04")]
    V22_04,
}

impl UbuntuRelease {
    pub fn codename(&self) -> &'static str {
        match self {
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

/// Fetch live-server ISO info for a given release and arch.
pub fn fetch_ubuntu_iso(release: UbuntuRelease, arch: ImageArch) -> Result<Iso> {
    let arch_str = match arch {
        ImageArch::Amd64 => "amd64",
        ImageArch::Arm64 => "arm64",
        _ => bail!("Unsupported architecture"),
    };
    let codename = release.codename();

    let rs = reqwest::blocking::get(format!("https://releases.ubuntu.com/{codename}/SHA256SUMS"))?;
    if rs.status().is_success() {
        for line in BufReader::new(rs).lines().map_while(Result::ok) {
            if line.contains("live-server") && line.contains(arch_str) && line.ends_with(".iso") {
                let split: Vec<&str> = line.split_whitespace().collect();
                if let [hash, filename] = split[..] {
                    // SHA256SUMS uses " *filename" format — strip leading '*'
                    let filename = filename.trim_start_matches('*');
                    return Ok(Iso {
                        url: format!("https://releases.ubuntu.com/{codename}/{filename}")
                            .parse()
                            .unwrap(),
                        checksum: Some(format!("sha256:{hash}")),
                    });
                }
            }
        }
    }
    bail!("Failed to fetch Ubuntu ISO info for {codename}/{arch_str}");
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::builder::options::unix_users::UnixUser;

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
            users: Some(UnixUsers(vec![UnixUser {
                username: "alice".into(),
                password: "it's: \"quoted\"".into(),
                sudo: true,
            }])),
            ..Default::default()
        };
        let config = autoinstall(&ubuntu);
        assert_eq!(config["packages"][1], "htop");
        let alice = &config["user-data"]["users"][0];
        assert_eq!(alice["name"], "alice");
        assert_eq!(alice["plain_text_passwd"], "it's: \"quoted\"");
        assert_eq!(alice["groups"][0], "sudo");
    }
}
