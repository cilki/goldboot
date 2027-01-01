use crate::builder::options::vm::{Cpus, Memory};
use anyhow::Result;
use goldboot_image::ImageArch;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use smart_default::SmartDefault;
use strum::Display;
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
        serial::INSTALL_FAILED,
    },
    enter, input, key, screenshot, wait_text_ocr, wait_text_serial,
};

use super::{BuildImage, BuildOutput};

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
    Iso::with_sha256(
        "https://releases.ubuntu.com/resolute/ubuntu-26.04.1-live-server-amd64.iso",
        "cc8a95cde20f6ced61a322420de00f10cc3c90ced545daa46cb9c1a117f1d927",
    )
    .unwrap()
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

    /// The autoinstall config, given to the installer as cloud-init user-data.
    /// `public_key` is authorized for root, so the build can reach the
    /// installed system over SSH. The users' passwords are set that way too,
    /// because the installer and cloud-init leave copies of this in the image.
    fn autoinstall(&self, public_key: &str) -> Value {
        let users: Vec<Value> = self
            .users
            .others()
            .map(|u| {
                let mut user = json!({
                    "name": u.username,
                    "shell": "/bin/bash",
                });
                if u.sudo {
                    user["groups"] = json!(["sudo"]);
                }
                user
            })
            .collect();

        json!({
            "autoinstall": {
                "version": 1,
                "locale": format!("{}.{}", self.locale.language, self.locale.encoding),
                "keyboard": { "layout": self.locale.keyboard },
                "timezone": self.timezone.0,
                "network": {
                    "version": 2,
                    "ethernets": { "any": { "match": { "name": "en*" }, "dhcp4": true } },
                },
                "storage": { "layout": { "name": "direct" } },
                "ssh": { "install-server": true, "allow-pw": true },
                "packages": self.packages.as_ref().map_or(&[][..], |p| &p.0),
                "user-data": {
                    "hostname": self.hostname.0,
                    "disable_root": false,
                    "ntp": { "enabled": self.ntp.0 },
                    "users": users,
                },
                "late-commands": [
                    "mkdir -p /target/root/.ssh",
                    format!("echo '{public_key}' > /target/root/.ssh/authorized_keys"),
                    "chmod 700 /target/root/.ssh",
                    "chmod 600 /target/root/.ssh/authorized_keys",
                    format!("echo '{INSTALL_DONE}' > {}", serial_tty(self.arch.0)),
                ],
                // The installer shows a command before it runs it, so the
                // message that ends the build's wait is the last one's
                "error-commands": [
                    // What apt said only goes to the journal
                    format!(
                        "journalctl -b -o cat | grep '^ *E: ' | tail -n 5 > {}",
                        serial_tty(self.arch.0)
                    ),
                    format!("echo '{INSTALL_FAILED}' > {}", serial_tty(self.arch.0)),
                ],
                "shutdown": "reboot",
            },
        })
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

        let http = HttpServer::serve([
            // JSON is valid YAML, which is what cloud-init reads
            (
                "user-data",
                format!("#cloud-config\n{:#}", self.autoinstall(public_key.trim())).into_bytes(),
            ),
            ("meta-data", Vec::new()),
        ])?;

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
                HttpServer::ADDRESS, http.port
            )),
            key!("ctrl+x"),
            // The autoinstall reports on the serial console when it's done,
            // then the installer reboots into the installed system
            wait_text_serial!(INSTALL_DONE),
        ])?;

        let mut ssh = qemu.ssh("root")?;
        // The installed system's console, before anything blanks it
        qemu.vnc.run(vec![screenshot!()])?;

        // cloud-init creates the users on this first boot, which SSH doesn't
        // wait for. It exits with a nonzero code for mere warnings too; if a
        // user is missing, setting the passwords fails.
        ssh.exec("cloud-init status --wait")?;
        self.users.set_passwords(&mut ssh)?;

        // The build's key must not stay authorized in the image
        ssh.run("rm -f /root/.ssh/authorized_keys")?;
        qemu.shutdown(ssh, "poweroff")?;
        Ok(BuildOutput::default())
    }
}

#[derive(Clone, Copy, Serialize, Deserialize, Debug, Display, Default, goldboot_macros::Prompt)]
#[prompt("Choose Ubuntu release")]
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

/// Find the live server ISO of a release's latest point release for an
/// architecture.
pub fn fetch_ubuntu_iso(release: UbuntuRelease, arch: ImageArch) -> Result<Iso> {
    let codename = release.codename();
    // Only amd64 is on the main mirror
    let directory = match arch {
        ImageArch::Amd64 => format!("https://releases.ubuntu.com/{codename}"),
        _ => format!("https://cdimage.ubuntu.com/releases/{codename}/release"),
    };
    Iso::newest(
        &directory,
        "ubuntu-",
        &format!("-live-server-{}.iso", arch.debian_name()),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::builder::options::unix_users::UnixUser;
    use roniker::Secret;

    #[test]
    fn default_release_uses_the_pinned_iso() -> Result<()> {
        assert_eq!(Ubuntu::default().iso()?.url, default_iso().url);
        Ok(())
    }

    #[test]
    fn default_autoinstall() {
        let config = &Ubuntu::default().autoinstall("ssh-ed25519 AAAA key")["autoinstall"];
        assert_eq!(config["packages"], json!([]));
        assert_eq!(config["user-data"]["users"], json!([]));
        let commands = config["late-commands"].as_array().unwrap();
        assert_eq!(
            commands[1],
            "echo 'ssh-ed25519 AAAA key' > /target/root/.ssh/authorized_keys"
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
        let config = &ubuntu.autoinstall("key")["autoinstall"];
        assert_eq!(config["packages"], json!(["vim", "htop"]));
        // Root exists already, so it isn't created
        assert_eq!(
            config["user-data"]["users"],
            json!([{ "name": "alice", "shell": "/bin/bash", "groups": ["sudo"] }])
        );
        for password in ["t'oor", "quoted"] {
            assert!(!config.to_string().contains(password), "{config}");
        }
    }
}
