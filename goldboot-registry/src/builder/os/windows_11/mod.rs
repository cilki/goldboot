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

/// Windows 11 is a major release of Microsoft's Windows NT operating system.
///
/// Upstream: https://microsoft.com
/// Maintainer: cilki
#[goldboot_macros::Os(architectures(Amd64))]
#[derive(Clone, Serialize, Deserialize, Validate, Debug, SmartDefault, goldboot_macros::Prompt)]
pub struct Windows11 {
    /// Name of the image this element is built into. Elements that share a
    /// name become one multiboot image.
    #[serde(default)]
    pub name: ImageName,

    #[serde(default)]
    pub arch: Arch,

    #[default(MinimumSize("64G".to_string()))]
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
    pub edition: Windows11Edition,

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

    /// Chocolatey packages to install (e.g. `["git", "7zip"]`)
    pub chocolatey: Option<Packages>,

    /// Run Win11Debloat (https://github.com/Raphire/Win11Debloat) to remove
    /// preinstalled apps and change settings for every user
    pub debloat: Option<Win11Debloat>,

    /// Registry values to set, after everything else is installed (e.g.
    /// `RegistryValue(key: r"HKLM\SOFTWARE\Example", name: "Enabled", value: Dword(1))`).
    /// `HKCU` values go to the default user's profile, so every user starts
    /// with them.
    pub registry: Option<WindowsRegistry>,

    /// Install media. Microsoft doesn't offer stable download links, so this
    /// is usually an ISO uploaded to the registry with `goldboot iso push`
    /// (e.g. "registry:windows-11:24h2-amd64").
    #[default(Iso {
        url: "registry:windows-11:24h2-amd64".parse().unwrap(),
        checksum: None,
    })]
    pub iso: Iso,
}

/// The name of an edition (image) on the install media, e.g. "Windows 11 Pro".
#[derive(Clone, Serialize, Deserialize, Debug, SmartDefault)]
pub struct Windows11Edition(#[default("Windows 11 Pro".to_string())] pub String);

impl Prompt for Windows11Edition {
    fn prompt(&mut self, prompter: &mut dyn Prompter) -> Result<()> {
        let editions = [
            "Windows 11 Pro",
            "Windows 11 Home",
            "Windows 11 Education",
            "Windows 11 Pro Education",
            "Windows 11 Pro for Workstations",
        ];
        self.0 = select_from(prompter, "Choose an edition", &editions)?.to_string();
        Ok(())
    }
}

impl Windows11Edition {
    /// Microsoft's generic key for the edition, if it has one.
    fn generic_key(&self) -> Option<&'static str> {
        windows::generic_key(self.0.strip_prefix("Windows 11 ")?)
    }
}

/// Requirements of Windows 11 that Setup doesn't check: the VM's firmware
/// doesn't do Secure Boot, and smaller disks are fine for images that grow on
/// deployment.
const SKIPPED_CHECKS: [(&str, &str); 2] = [
    ("BypassSecureBootCheck", "Skip the Secure Boot check"),
    ("BypassStorageCheck", "Skip the storage check"),
];

impl Windows11 {
    /// The installation these options describe.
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
            tpm: true,
            skipped_checks: &SKIPPED_CHECKS,
        }
    }
}

impl BuildImage for Windows11 {
    fn build(&self, worker: &Builder) -> Result<BuildOutput> {
        self.install().build(worker)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unattend_installs_unattended() -> Result<()> {
        let windows = Windows11 {
            hostname: Hostname("win-gb".to_string()),
            ..Default::default()
        };
        let account = r#"<LocalAccount wcm:action="add"><DisplayName>admin</DisplayName><Group>Administrators</Group><Name>admin</Name>"#;
        let xml = windows.install().generate_unattend("adminpass")?;

        for fragment in [
            // GPT for UEFI
            r#"<CreatePartition wcm:action="add"><Order>1</Order><Size>300</Size><Type>EFI</Type></CreatePartition>"#,
            r#"<Type>MSR</Type>"#,
            r#"<InstallTo><DiskID>0</DiskID><PartitionID>4</PartitionID></InstallTo>"#,
            r#"<TypeID>DE94BBA4-06D1-4D40-A16A-BFD50179D6AC</TypeID>"#,
            // The edition and its generic key
            r#"<Key>/IMAGE/NAME</Key><Value>Windows 11 Pro</Value>"#,
            r#"<Key>VK7JG-NPHTM-C97JM-9MPGT-3V66T</Key>"#,
            "<ComputerName>win-gb</ComputerName>",
            "PreventDeviceEncryption",
            // The default user, and the build's one-time logon
            account,
            "<LogonCount>1</LogonCount><Username>Administrator</Username>",
            r"%d:\goldboot-agent.cmd",
        ] {
            assert!(xml.contains(fragment), "missing {fragment} in {xml}");
        }
        windows::check_well_formed(&xml)?;
        Ok(())
    }

    #[test]
    fn unattend_escapes_values() -> Result<()> {
        let mut windows = Windows11::default();
        windows.users.0[0].password = "</Value>&\"{x}".to_string();
        let xml = windows.install().generate_unattend("adminpass")?;
        assert!(
            xml.contains("<Value>&lt;/Value&gt;&amp;&quot;{x}</Value>"),
            "{xml}"
        );
        windows::check_well_formed(&xml)?;

        // Which notices what an unescaped value would do
        assert!(windows::check_well_formed(&xml.replace("&lt;", "<")).is_err());
        assert!(windows::check_well_formed(&xml.replace("</unattend>", "")).is_err());
        Ok(())
    }

    fn parse(config: &str) -> Result<Windows11> {
        Ok(roniker::ron_options().from_str(config)?)
    }

    #[test]
    fn deserialize_options() -> Result<()> {
        use crate::builder::options::windows_registry::RegistryData;

        let windows = parse(
            r#"Windows11(
                minimum_size: "64G",
                iso: Iso(url: "file:///Win11.iso"),
                users: [
                    WindowsUser(username: "user", password: "pass", administrator: true),
                    WindowsUser(username: "guest1", password: "pass"),
                ],
                chocolatey: ["git"],
                debloat: Win11Debloat(),
                registry: [
                    RegistryValue(key: r"HKLM\SOFTWARE\Example", name: "Enabled", value: Dword(1)),
                    RegistryValue(key: r"HKCU\Software\Example", value: String("default")),
                ],
            )"#,
        )?;
        let registry = windows.registry.as_ref().unwrap();
        assert_eq!(registry.0[0].value, RegistryData::Dword(1));
        assert_eq!(registry.0[1].name, "");
        registry.check()?;
        assert_eq!(windows.users.0[0].username, "user");
        assert!(windows.users.0[0].administrator);
        assert!(!windows.users.0[1].administrator);
        windows.install().validate_users()?;
        assert_eq!(windows.chocolatey.unwrap().0, ["git"]);
        assert_eq!(windows.debloat.unwrap().parameters, ["-RunDefaults"]);
        Ok(())
    }

    #[test]
    fn vm_resources() -> Result<()> {
        use crate::builder::os::OsTrait;
        use crate::builder::resources::VmResources;

        // Windows gets more memory than the generic default, even when the
        // config leaves it out
        let windows = parse(
            r#"Windows11(
                minimum_size: "64G",
                iso: Iso(url: "file:///Win11.iso"),
                users: [WindowsUser(username: "user", password: "pass", administrator: true)],
            )"#,
        )?;
        assert_eq!(
            windows.os_resources()?,
            VmResources {
                cpus: 4,
                memory_mib: 8192
            }
        );
        assert_eq!(Windows11::default().os_resources()?.memory_mib, 8192);

        let windows = parse(
            r#"Windows11(
                minimum_size: "64G",
                cpus: 8,
                memory: "16G",
                iso: Iso(url: "file:///Win11.iso"),
                users: [WindowsUser(username: "user", password: "pass", administrator: true)],
            )"#,
        )?;
        assert_eq!(
            windows.os_resources()?,
            VmResources {
                cpus: 8,
                memory_mib: 16384
            }
        );
        Ok(())
    }

    #[test]
    fn ssh_server() -> Result<()> {
        const KEY: &str =
            "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIGbdHnB4dkn5ruS3TMDMrcY9ctFDJtl7+a3TzgTxQsvR";
        let users = format!(
            r#"users: [
                WindowsUser(username: "user", password: "pass", administrator: true, authorized_keys: ["{KEY}"]),
            ],"#
        );

        let windows = parse(&format!(
            r#"Windows11(
                minimum_size: "64G",
                iso: Iso(url: "file:///Win11.iso"),
                {users}
                ssh_server: WindowsSshServer(port: 2200, default_shell: PowerShell),
            )"#
        ))?;
        windows.install().validate_users()?;
        let server = windows.ssh_server.as_ref().unwrap();
        assert_eq!(server.port, 2200);
        assert!(!server.password_authentication);
        assert_eq!(windows.users.0[0].authorized_keys, [KEY]);

        // Keys nobody could use
        let windows = parse(&format!(
            r#"Windows11(
                minimum_size: "64G",
                iso: Iso(url: "file:///Win11.iso"),
                {users}
            )"#
        ))?;
        assert!(windows.install().validate_users().is_err());
        Ok(())
    }

    #[test]
    fn users_are_required() {
        let error = parse(
            r#"Windows11(
                minimum_size: "64G",
                iso: Iso(url: "file:///Win11.iso"),
            )"#,
        )
        .err()
        .expect("config without users was accepted");
        assert!(error.to_string().contains("users"), "{error}");
    }

    #[test]
    fn an_administrator_is_required() -> Result<()> {
        let user = |username: &str, administrator| WindowsUser {
            username: username.to_string(),
            password: "pass".to_string(),
            administrator,
            ..Default::default()
        };
        let windows = |users| Windows11 {
            users: WindowsUsers(users),
            ..Default::default()
        };

        windows(vec![user("admin", true), user("user", false)])
            .install()
            .validate_users()?;
        for users in [
            vec![],
            vec![user("user", false)],
            // The built-in account is disabled after the build
            vec![user("Administrator", true)],
            vec![user("admin", true), user("ADMIN", false)],
            // The default hostname
            vec![user("goldboot", true)],
        ] {
            assert!(
                windows(users.clone()).install().validate_users().is_err(),
                "{users:?} accepted"
            );
        }

        // The name of a computer isn't its domain name on Windows
        let mut dotted = windows(vec![user("admin", true)]);
        dotted.hostname = Hostname("web.example.com".to_string());
        assert!(dotted.install().validate_users().is_err());
        Ok(())
    }

    #[test]
    fn unknown_edition_needs_a_key() {
        let windows = Windows11 {
            edition: Windows11Edition("Windows 11 Enterprise".to_string()),
            ..Default::default()
        };
        assert!(windows.install().generate_unattend("adminpass").is_err());
    }
}
