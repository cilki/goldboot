use anyhow::Result;
use serde::{Deserialize, Serialize};
use smart_default::SmartDefault;
use validator::Validate;

use crate::builder::{
    Builder,
    options::{
        arch::Arch,
        hostname::Hostname,
        image_name::ImageName,
        iso::Iso,
        locale::Locale,
        minimum_size::MinimumSize,
        packages::Packages,
        product_key,
        timezone::Timezone,
        vm::{Cpus, Memory},
        win11_debloat::Win11Debloat,
        windows_registry::WindowsRegistry,
        windows_ssh_server::WindowsSshServer,
        windows_users::{WindowsUser, WindowsUsers},
    },
    prompt::{Prompt, Prompter, select_from},
    windows::{self, WindowsInstall},
};

use super::{BuildImage, BuildOutput};

/// Windows 10 is a major release of Microsoft's Windows NT operating system.
///
/// Upstream: https://microsoft.com
/// Maintainer: cilki
#[goldboot_macros::Os(architectures(Amd64))]
#[derive(Clone, Serialize, Deserialize, Validate, Debug, SmartDefault, goldboot_macros::Prompt)]
pub struct Windows10 {
    /// Name of the image this element is built into. Elements that share a
    /// name become one multiboot image.
    #[serde(default)]
    pub name: ImageName,

    #[serde(default)]
    pub arch: Arch,

    #[default(MinimumSize("32G".to_string()))]
    pub minimum_size: MinimumSize,

    /// Virtual CPUs of the VM that builds the image
    #[serde(default)]
    pub cpus: Cpus,

    /// Memory of the VM that builds the image
    #[default(Memory::windows())]
    #[serde(default = "Memory::windows")]
    pub memory: Memory,

    #[serde(default)]
    pub hostname: Hostname,

    /// Edition to install from the install media
    #[serde(default)]
    pub edition: Windows10Edition,

    /// Locale and keyboard settings
    #[serde(default)]
    pub locale: Locale,

    /// System timezone in Windows format (e.g. "UTC", "Eastern Standard Time")
    #[serde(default)]
    pub timezone: Timezone,

    /// Local user accounts. The built-in Administrator account is only used
    /// by the build and is disabled afterwards, so at least one of these must
    /// be an administrator.
    #[default(WindowsUsers(vec![WindowsUser {
        username: "admin".to_string(),
        password: "admin".to_string(),
        administrator: true,
        authorized_keys: Vec::new(),
    }]))]
    pub users: WindowsUsers,

    /// Install an SSH server that starts with Windows, which users log in to
    /// with their `authorized_keys`
    pub ssh_server: Option<WindowsSshServer>,

    /// Windows product key. Leave unset to install with the edition's
    /// generic key, which doesn't activate Windows.
    pub product_key: Option<product_key::ProductKey>,

    /// Chocolatey packages to install (e.g. `Packages(["git", "7zip"])`)
    pub chocolatey: Option<Packages>,

    /// Run Win11Debloat (https://github.com/Raphire/Win11Debloat), which
    /// also takes Windows 10, to remove preinstalled apps and change settings
    /// for every user
    pub debloat: Option<Win11Debloat>,

    /// Registry values to set, after everything else is installed (e.g.
    /// `RegistryValue(key: r"HKLM\SOFTWARE\Example", name: "Enabled", value: Dword(1))`).
    /// `HKCU` values go to the default user's profile, so every user starts
    /// with them.
    pub registry: Option<WindowsRegistry>,

    /// Install media. Microsoft doesn't offer stable download links, so this
    /// is usually an ISO uploaded to the registry with `goldboot iso push`
    /// (e.g. "registry:windows-10:22h2-amd64").
    #[default(Iso {
        url: "http://example.com".parse().unwrap(),
        checksum: None,
    })]
    pub iso: Iso,
}

/// The name of an edition (image) on the install media, e.g. "Windows 10 Pro".
#[derive(Clone, Serialize, Deserialize, Debug, SmartDefault)]
pub struct Windows10Edition(#[default("Windows 10 Pro".to_string())] pub String);

impl Prompt for Windows10Edition {
    fn prompt(&mut self, prompter: &mut dyn Prompter) -> Result<()> {
        let editions = [
            "Windows 10 Pro",
            "Windows 10 Home",
            "Windows 10 Education",
            "Windows 10 Pro Education",
            "Windows 10 Pro for Workstations",
        ];
        self.0 = select_from(prompter, "Choose an edition", &editions, 0)?.to_string();
        Ok(())
    }
}

impl Windows10Edition {
    /// Microsoft's generic key for the edition, if it has one.
    fn generic_key(&self) -> Option<&'static str> {
        windows::generic_key(self.0.strip_prefix("Windows 10 ")?)
    }
}

impl Windows10 {
    /// The installation these options describe. Unlike Windows 11, Windows
    /// 10 has no requirements that the build VM doesn't meet as it is.
    fn install(&self) -> WindowsInstall<'_> {
        WindowsInstall {
            hostname: &self.hostname,
            edition: &self.edition.0,
            generic_key: self.edition.generic_key(),
            locale: &self.locale,
            timezone: &self.timezone,
            users: &self.users,
            ssh_server: self.ssh_server.as_ref(),
            product_key: self.product_key.as_ref(),
            chocolatey: self.chocolatey.as_ref(),
            debloat: self.debloat.as_ref(),
            registry: self.registry.as_ref(),
            iso: &self.iso,
            tpm: false,
            skipped_checks: &[],
        }
    }
}

impl BuildImage for Windows10 {
    fn build(&self, worker: &Builder) -> Result<BuildOutput> {
        self.install().build(worker)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unattend_installs_unattended() -> Result<()> {
        let windows = Windows10 {
            hostname: Hostname("win-gb".to_string()),
            ..Default::default()
        };
        let install = windows.install();
        assert!(!install.tpm);
        let xml = install.generate_unattend("adminpass")?;

        for fragment in [
            // GPT for UEFI
            r#"<CreatePartition wcm:action="add"><Order>1</Order><Size>300</Size><Type>EFI</Type></CreatePartition>"#,
            r#"<InstallTo><DiskID>0</DiskID><PartitionID>4</PartitionID></InstallTo>"#,
            // The edition and its generic key
            r#"<Key>/IMAGE/NAME</Key><Value>Windows 10 Pro</Value>"#,
            r#"<Key>VK7JG-NPHTM-C97JM-9MPGT-3V66T</Key>"#,
            "<ComputerName>win-gb</ComputerName>",
            // The default user, and the build's one-time logon
            r#"<LocalAccount wcm:action="add"><DisplayName>admin</DisplayName><Group>Administrators</Group><Name>admin</Name>"#,
            "<LogonCount>1</LogonCount><Username>Administrator</Username>",
            r"%d:\goldboot-agent.cmd",
        ] {
            assert!(xml.contains(fragment), "missing {fragment} in {xml}");
        }
        // Windows 11's requirements, which Windows 10 doesn't check
        assert!(!xml.contains("LabConfig"), "{xml}");
        crate::builder::unattend::check_well_formed(&xml)?;
        Ok(())
    }

    #[test]
    fn editions_have_generic_keys() -> Result<()> {
        let key = |edition: &str| Windows10Edition(edition.to_string()).generic_key();
        assert_eq!(
            key("Windows 10 Home"),
            Some("YTMG3-N6DKC-DKB77-7M9GH-8HVX7")
        );
        assert_eq!(
            key("Windows 10 Pro N for Workstations"),
            Some("WYPNQ-8C467-V2W6J-TX4WX-WT2RQ")
        );
        for unknown in ["Windows 10 Enterprise", "Windows 11 Pro", "Pro", ""] {
            assert_eq!(key(unknown), None, "{unknown}");
        }

        let windows = Windows10 {
            edition: Windows10Edition("Windows 10 Enterprise".to_string()),
            ..Default::default()
        };
        assert!(windows.install().generate_unattend("adminpass").is_err());
        let windows = Windows10 {
            product_key: Some(product_key::ProductKey(
                "AAAAA-BBBBB-CCCCC-DDDDD-EEEEE".to_string(),
            )),
            ..windows
        };
        assert!(
            windows
                .install()
                .generate_unattend("adminpass")?
                .contains("<Key>AAAAA-BBBBB-CCCCC-DDDDD-EEEEE</Key>")
        );
        Ok(())
    }

    fn parse(config: &str) -> Result<Windows10> {
        Ok(ron::Options::default()
            .with_default_extension(ron::extensions::Extensions::IMPLICIT_SOME)
            .from_str(config)?)
    }

    #[test]
    fn deserialize_options() -> Result<()> {
        use crate::builder::options::windows_registry::RegistryData;
        use crate::builder::os::OsTrait;

        const KEY: &str =
            "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIGbdHnB4dkn5ruS3TMDMrcY9ctFDJtl7+a3TzgTxQsvR";
        let windows = parse(&format!(
            r#"Windows10(
                minimum_size: MinimumSize("40G"),
                edition: Windows10Edition("Windows 10 Home"),
                iso: Iso(url: "registry:windows-10:22h2-amd64"),
                users: WindowsUsers([
                    WindowsUser(username: "user", password: "pass", administrator: true, authorized_keys: ["{KEY}"]),
                    WindowsUser(username: "guest1", password: "pass"),
                ]),
                ssh_server: WindowsSshServer(port: 2200),
                chocolatey: Packages(["git"]),
                debloat: Win11Debloat(),
                registry: WindowsRegistry([
                    RegistryValue(key: r"HKLM\SOFTWARE\Example", name: "Enabled", value: Dword(1)),
                ]),
            )"#
        ))?;

        let install = windows.install();
        install.validate_users()?;
        assert_eq!(install.edition, "Windows 10 Home");
        assert_eq!(install.generic_key, Some("YTMG3-N6DKC-DKB77-7M9GH-8HVX7"));
        assert_eq!(install.ssh_server.unwrap().port, 2200);
        assert_eq!(install.chocolatey.unwrap().0, ["git"]);
        assert_eq!(install.debloat.unwrap().parameters, ["-RunDefaults"]);
        assert_eq!(install.registry.unwrap().0[0].value, RegistryData::Dword(1));
        // Windows gets more memory than the generic default
        assert_eq!(windows.os_resources()?.memory_mib, 8192);
        Ok(())
    }

    #[test]
    fn users_are_checked() -> Result<()> {
        // The built-in Administrator is disabled after the build
        let windows = parse(
            r#"Windows10(
                minimum_size: MinimumSize("32G"),
                iso: Iso(url: "file:///Win10.iso"),
                users: WindowsUsers([WindowsUser(username: "user", password: "pass")]),
            )"#,
        )?;
        assert!(windows.install().validate_users().is_err());

        let error = parse(
            r#"Windows10(
                minimum_size: MinimumSize("32G"),
                iso: Iso(url: "file:///Win10.iso"),
            )"#,
        )
        .err()
        .expect("config without users was accepted");
        assert!(error.to_string().contains("users"), "{error}");
        Ok(())
    }
}
