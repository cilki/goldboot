use anyhow::{Result, bail};
use goldboot_image::ImageArch;
use serde::{Deserialize, Serialize};
use smart_default::SmartDefault;
use std::collections::BTreeMap;
use strum::{Display, EnumIter, IntoEnumIterator};
use validator::{Validate, ValidationError, ValidationErrors};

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
        qemu::{OsCategory, QemuBuilder},
    },
    enter, input, wait, wait_text_ocr,
};

use super::{BuildImage, BuildOutput, install_from_live_system};
use crate::builder::prompt::{Prompt, Prompter, select_from};

/// FreeBSD is a complete Unix-like operating system, descended from BSD.
///
/// Upstream: https://www.freebsd.org
/// Maintainer: cilki
#[goldboot_macros::Os(architectures(Amd64, Arm64))]
#[derive(Clone, Serialize, Deserialize, Validate, Debug, SmartDefault, goldboot_macros::Prompt)]
#[serde(default)]
pub struct FreeBsd {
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

    pub release: FreeBsdRelease,

    #[serde(default)]
    pub hostname: Hostname,

    /// User accounts: `root`, whose password is set, and any others to
    /// create. The ones with `sudo` join the `wheel` group, and sudo is
    /// installed for them.
    #[serde(default)]
    #[validate(nested)]
    #[default(UnixUsers::with_root("root"))]
    pub users: UnixUsers,

    /// Packages to install with pkg
    pub packages: Option<Packages>,

    /// Settings for `/etc/rc.conf`, e.g. `{"sshd_enable": "YES"}` to run the
    /// SSH server
    #[serde(default)]
    #[validate(nested)]
    pub rc_conf: FreeBsdRcConf,

    /// System timezone
    #[serde(default)]
    pub timezone: Timezone,

    /// Locale and keyboard settings
    #[serde(default)]
    pub locale: Locale,

    /// Enable NTP time synchronization
    #[serde(default)]
    pub ntp: Ntp,

    /// Install media: a `disc1` or `dvd1` ISO. Defaults to the `disc1` ISO of
    /// `release` for `arch`.
    pub iso: Option<Iso>,
}

impl FreeBsd {
    /// The install media: the configured ISO, or else the release's.
    fn iso(&self) -> Result<Iso> {
        if let Some(iso) = &self.iso {
            return Ok(iso.clone());
        }
        // The directory of the architecture, and its name in the ISO's
        let (directory, arch) = match self.arch.0 {
            ImageArch::Amd64 => ("amd64/amd64", "amd64"),
            ImageArch::Arm64 => ("arm64/aarch64", "arm64-aarch64"),
            arch => bail!("goldboot can't build FreeBSD for {arch}"),
        };
        let (version, sha256) = match (self.release, self.arch.0) {
            (FreeBsdRelease::V15_2, ImageArch::Arm64) => (
                "15.2",
                "21298e234af53f6e302dd21795e22fe08e22b51a66c1bf040a3243a480de7b7e",
            ),
            (FreeBsdRelease::V15_2, _) => (
                "15.2",
                "ca434b4ab155ac8d68938ef19bcbbda18041dd7b67e3c9ce2ffa5ac2d5185b7a",
            ),
            (FreeBsdRelease::V14_5, ImageArch::Arm64) => (
                "14.5",
                "e02942ca7856c7822577d7d5cb1e8fd60b02c2936612d73f2b6f0d8423f3844b",
            ),
            (FreeBsdRelease::V14_5, _) => (
                "14.5",
                "a7f360c8dbd4727a8d3213ac85f6eb9b51ee4ed2577a2c31aaebbcae3d921d56",
            ),
        };
        Ok(Iso {
            url: format!(
                "https://download.freebsd.org/releases/{directory}/ISO-IMAGES/{version}/FreeBSD-{version}-RELEASE-{arch}-disc1.iso"
            )
            .parse()?,
            checksum: Some(format!("sha256:{sha256}")),
        })
    }
}

impl BuildImage for FreeBsd {
    fn build(&self, worker: &Builder) -> Result<BuildOutput> {
        let mut qemu = QemuBuilder::new(worker, OsCategory::FreeBsd)
            .with_iso(&self.iso()?)?
            .prepare_agent()?
            .start()?;

        #[rustfmt::skip]
        qemu.vnc.run(vec![
            wait_text_ocr!("FreeBSD Installer"),
            wait!(5),
            // Leave the installer for a shell, which says how to return to it
            input!("s"),
            wait_text_ocr!("return"),
            enter!("dhclient vtnet0"),
            wait_text_ocr!("DHCPACK"),
        ])?;
        let lang = format!("{}.{}", self.locale.language, self.locale.encoding);
        install_from_live_system(
            qemu,
            include_bytes!("install.sh"),
            &self.hostname,
            &self.users,
            self.packages.as_ref().map_or(&[], |p| &p.0),
            &[
                ("GB_KEYBOARD", &self.locale.keyboard),
                ("GB_LANG", &lang),
                ("GB_TIMEZONE", &self.timezone.0),
                ("GB_NTP", &self.ntp.0.to_string()),
                ("GB_RC_CONF", &self.rc_conf.script_lines()),
            ],
        )
    }
}

/// Settings for `/etc/rc.conf`, by name.
#[derive(Clone, Serialize, Deserialize, Debug, Default)]
pub struct FreeBsdRcConf(pub BTreeMap<String, String>);

impl Prompt for FreeBsdRcConf {}

impl FreeBsdRcConf {
    /// The settings as `install.sh` reads them: one per line as `name=value`.
    fn script_lines(&self) -> String {
        self.0
            .iter()
            .map(|(name, value)| format!("{name}={value}"))
            .collect::<Vec<_>>()
            .join("\n")
    }
}

impl Validate for FreeBsdRcConf {
    fn validate(&self) -> std::result::Result<(), ValidationErrors> {
        let mut errors = ValidationErrors::new();
        for (name, value) in &self.0 {
            // rc.conf is a shell script, so its settings are shell variables
            let valid_name = name.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
                && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
            let message = if !valid_name {
                format!("{name:?} can't be the name of an rc.conf setting")
            } else if value.contains('\n') {
                format!("The rc.conf setting {name} can't contain a line break")
            } else {
                continue;
            };
            errors.add(
                "rc_conf",
                ValidationError::new("rc_conf").with_message(message.into()),
            );
        }

        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors)
        }
    }
}

#[derive(Clone, Copy, Serialize, Deserialize, Debug, Default, EnumIter, Display)]
pub enum FreeBsdRelease {
    #[default]
    #[strum(serialize = "15.2")]
    V15_2,
    #[strum(serialize = "14.5")]
    V14_5,
}

impl Prompt for FreeBsdRelease {
    fn prompt(&mut self, prompter: &mut dyn Prompter) -> Result<()> {
        let items: Vec<FreeBsdRelease> = FreeBsdRelease::iter().collect();
        *self = select_from(prompter, "Choose FreeBSD release", &items, 0)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_release_has_media_for_each_architecture() -> Result<()> {
        for release in FreeBsdRelease::iter() {
            for (arch, name) in [
                (ImageArch::Amd64, "RELEASE-amd64-disc1.iso"),
                (ImageArch::Arm64, "RELEASE-arm64-aarch64-disc1.iso"),
            ] {
                let iso = FreeBsd {
                    release,
                    arch: Arch(arch),
                    ..Default::default()
                }
                .iso()?;
                assert!(
                    iso.url
                        .as_str()
                        .contains(&format!("FreeBSD-{release}-{name}"))
                );
            }
        }
        Ok(())
    }

    #[test]
    fn rc_conf_settings_are_checked() {
        let rc_conf =
            |ron: &str| -> FreeBsdRcConf { roniker::ron_options().from_str(ron).unwrap() };

        let settings = rc_conf(r#"{"sshd_enable": "YES", "ifconfig_em0": "DHCP mtu 9000"}"#);
        assert!(settings.validate().is_ok());
        assert_eq!(
            settings.script_lines(),
            "ifconfig_em0=DHCP mtu 9000\nsshd_enable=YES"
        );

        for bad in [
            r#"{"": "YES"}"#,
            r#"{"0_enable": "YES"}"#,
            r#"{"sshd enable": "YES"}"#,
            r#"{"sshd_enable": "YES\nfoo=1"}"#,
        ] {
            assert!(rc_conf(bad).validate().is_err(), "{bad} accepted");
        }
    }
}
