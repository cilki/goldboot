use anyhow::{Result, bail};
use rand::RngExt;
use serde::{Deserialize, Serialize};
use serde_win_unattend::*;
use smart_default::SmartDefault;
use std::collections::HashMap;
use tracing::{debug, info};
use validator::Validate;

use crate::{
    builder::{
        Builder,
        options::{
            arch::Arch,
            hostname::Hostname,
            iso::Iso,
            locale::Locale,
            minimum_size::MinimumSize,
            product_key,
            timezone::Timezone,
            unix_users::{UnixUser, UnixUsers},
        },
        prompt::{Prompt, Prompter, select_from},
        qemu::{Accel, OsCategory, QemuBuilder, WINDOWS_SSH_READY, WINDOWS_START_SSH},
    },
    key, wait_text_serial,
};

use super::{BuildImage, BuildOutput};

/// Windows 11 is a major release of Microsoft's Windows NT operating system.
///
/// Upstream: https://microsoft.com
/// Maintainer: cilki
#[goldboot_macros::Os(architectures(Amd64))]
#[derive(Clone, Serialize, Deserialize, Validate, Debug, SmartDefault, goldboot_macros::Prompt)]
pub struct Windows11 {
    #[serde(default)]
    pub arch: Arch,

    #[default(MinimumSize("64G".to_string()))]
    pub minimum_size: MinimumSize,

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

    /// Local user accounts (`sudo` makes one an administrator). Windows needs
    /// at least one to log in with.
    #[default(Some(UnixUsers(vec![UnixUser {
        username: "admin".to_string(),
        password: "admin".to_string(),
        sudo: true,
    }])))]
    pub users: Option<UnixUsers>,

    /// Windows product key. Leave unset to install with the edition's
    /// generic key, which doesn't activate Windows.
    pub product_key: Option<product_key::ProductKey>,

    /// Install media. Microsoft doesn't offer stable download links, so this
    /// is usually a local file (e.g. "file:///path/to/Win11.iso").
    #[default(Iso {
        url: "http://example.com".parse().unwrap(),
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
        self.0 = select_from(prompter, "Choose an edition", &editions, 0)?.to_string();
        Ok(())
    }
}

impl Windows11Edition {
    /// Microsoft's generic key for the edition. It selects the edition during
    /// setup but doesn't activate it.
    fn generic_key(&self) -> Option<&'static str> {
        Some(match self.0.as_str() {
            "Windows 11 Home" => "YTMG3-N6DKC-DKB77-7M9GH-8HVX7",
            "Windows 11 Home N" => "4CPRK-NM3K3-X6XXQ-RXX86-WXCHW",
            "Windows 11 Home Single Language" => "BT79Q-G7N6G-PGBYW-4YWX6-6F4BT",
            "Windows 11 Pro" => "VK7JG-NPHTM-C97JM-9MPGT-3V66T",
            "Windows 11 Pro N" => "2B87N-8KFHP-DKV6R-Y2C8J-PKCKT",
            "Windows 11 Education" => "YNMGQ-8RYV3-4PGQ3-C8XTP-7CFBY",
            "Windows 11 Education N" => "84NGF-MHBT6-FXBX8-QWJK7-DRR8H",
            "Windows 11 Pro Education" => "8PTT6-RNW4C-6V7J2-C2D3X-MHBPB",
            "Windows 11 Pro Education N" => "GJTYN-HDMQY-FRR76-HVGC7-QPF8P",
            "Windows 11 Pro for Workstations" => "DXG7C-N36C4-C4HTG-X4T3X-2YV77",
            "Windows 11 Pro N for Workstations" => "WYPNQ-8C467-V2W6J-TX4WX-WT2RQ",
            _ => return None,
        })
    }
}

/// A command run in a pass of Windows Setup.
fn run_command(order: usize, description: &str, path: &str) -> RunSynchronousCommand {
    RunSynchronousCommand {
        Path: path.to_string(),
        Description: Some(description.to_string()),
        Order: order.to_string(),
        action: Some("add".into()),
    }
}

impl Windows11 {
    /// Generate Autounattend.xml. The build logs on once as the built-in
    /// Administrator, with the given password, to start sshdog; everything
    /// after that happens over SSH.
    fn generate_unattend(&self, admin_password: &str) -> Result<String> {
        // Setup stops to ask for a key without one
        let product_key = match &self.product_key {
            Some(key) => key.0.clone(),
            None => match self.edition.generic_key() {
                Some(key) => key.to_string(),
                None => bail!(
                    "No generic key is known for edition '{}'; set product_key",
                    self.edition.0
                ),
            },
        };

        let locale_tag = locale_to_windows_tag(&self.locale);
        let international = |name: &str| Component {
            name: name.into(),
            InputLocale: Some(locale_tag.clone()),
            SystemLocale: Some(locale_tag.clone()),
            UILanguage: Some(locale_tag.clone()),
            UserLocale: Some(locale_tag.clone()),
            ..Default::default()
        };

        let local_accounts = self
            .users
            .iter()
            .flat_map(|users| &users.0)
            .map(|user| LocalAccount {
                Description: None,
                DisplayName: Some(user.username.clone()),
                Group: Some(if user.sudo { "Administrators" } else { "Users" }.into()),
                Name: user.username.clone(),
                Password: Password::plain(&user.password),
                action: Some("add".into()),
            })
            .collect();

        let unattend = UnattendXml {
            xmlns: "urn:schemas-microsoft-com:unattend".into(),
            settings: vec![
                Settings {
                    pass: "windowsPE".into(),
                    component: vec![
                        Component {
                            SetupUILanguage: Some(SetupUILanguage {
                                UILanguage: locale_tag.clone(),
                            }),
                            ..international("Microsoft-Windows-International-Core-WinPE")
                        },
                        Component {
                            name: "Microsoft-Windows-Setup".into(),
                            // The VM's firmware doesn't do Secure Boot, and
                            // smaller disks are fine for images that grow on
                            // deployment
                            RunSynchronous: Some(RunSynchronous {
                                RunSynchronousCommand: vec![
                                    run_command(
                                        1,
                                        "Skip the Secure Boot check",
                                        r#"reg add HKLM\SYSTEM\Setup\LabConfig /v BypassSecureBootCheck /t REG_DWORD /d 1 /f"#,
                                    ),
                                    run_command(
                                        2,
                                        "Skip the storage check",
                                        r#"reg add HKLM\SYSTEM\Setup\LabConfig /v BypassStorageCheck /t REG_DWORD /d 1 /f"#,
                                    ),
                                ],
                            }),
                            // GPT for UEFI: ESP, MSR, then Windows
                            DiskConfiguration: Some(DiskConfiguration {
                                WillShowUI: Some("OnError".into()),
                                Disk: Disk {
                                    CreatePartitions: CreatePartitions {
                                        CreatePartition: vec![
                                            CreatePartition {
                                                Order: "1".into(),
                                                Size: Some("300".into()),
                                                Extend: None,
                                                Type: "EFI".into(),
                                                action: Some("add".into()),
                                            },
                                            CreatePartition {
                                                Order: "2".into(),
                                                Size: Some("16".into()),
                                                Extend: None,
                                                Type: "MSR".into(),
                                                action: Some("add".into()),
                                            },
                                            CreatePartition {
                                                Order: "3".into(),
                                                Size: None,
                                                Extend: Some("true".into()),
                                                Type: "Primary".into(),
                                                action: Some("add".into()),
                                            },
                                        ],
                                    },
                                    ModifyPartitions: ModifyPartitions {
                                        ModifyPartition: vec![
                                            ModifyPartition {
                                                Active: None,
                                                Format: "FAT32".into(),
                                                Label: "System".into(),
                                                Letter: None,
                                                Order: "1".into(),
                                                PartitionID: "1".into(),
                                                TypeID: None,
                                                action: Some("add".into()),
                                            },
                                            ModifyPartition {
                                                Active: None,
                                                Format: "NTFS".into(),
                                                Label: "Windows".into(),
                                                Letter: Some("C".into()),
                                                Order: "2".into(),
                                                PartitionID: "3".into(),
                                                TypeID: None,
                                                action: Some("add".into()),
                                            },
                                        ],
                                    },
                                    WillWipeDisk: "true".into(),
                                    DiskID: "0".into(),
                                    action: Some("add".into()),
                                },
                            }),
                            ImageInstall: Some(ImageInstall {
                                OSImage: OSImage {
                                    InstallFrom: Some(InstallFrom {
                                        MetaData: vec![MetaData {
                                            Key: "/IMAGE/NAME".into(),
                                            Value: self.edition.0.clone(),
                                            action: Some("add".into()),
                                        }],
                                    }),
                                    InstallTo: Some(InstallTo {
                                        DiskID: "0".into(),
                                        PartitionID: "3".into(),
                                    }),
                                    WillShowUI: Some("OnError".into()),
                                    InstallToAvailablePartition: None,
                                },
                            }),
                            UserData: Some(UserData {
                                AcceptEula: "true".into(),
                                FullName: "goldboot".into(),
                                Organization: "goldboot".into(),
                                ProductKey: Some(ProductKey {
                                    Key: product_key,
                                    WillShowUI: Some("OnError".into()),
                                }),
                            }),
                            ..Default::default()
                        },
                    ],
                },
                Settings {
                    pass: "specialize".into(),
                    component: vec![
                        Component {
                            name: "Microsoft-Windows-Shell-Setup".into(),
                            ComputerName: Some(self.hostname.0.clone()),
                            TimeZone: Some(self.timezone.0.clone()),
                            ..Default::default()
                        },
                        Component {
                            name: "Microsoft-Windows-Deployment".into(),
                            // Windows would otherwise encrypt the disk with
                            // a key sealed to the build VM's TPM, and the
                            // image couldn't boot anywhere else
                            RunSynchronous: Some(RunSynchronous {
                                RunSynchronousCommand: vec![run_command(
                                    1,
                                    "Prevent automatic device encryption",
                                    r#"reg add HKLM\SYSTEM\CurrentControlSet\Control\BitLocker /v PreventDeviceEncryption /t REG_DWORD /d 1 /f"#,
                                )],
                            }),
                            ..Default::default()
                        },
                    ],
                },
                Settings {
                    pass: "oobeSystem".into(),
                    component: vec![
                        international("Microsoft-Windows-International-Core"),
                        Component {
                            name: "Microsoft-Windows-Shell-Setup".into(),
                            UserAccounts: Some(UserAccounts {
                                AdministratorPassword: Some(Password::plain(admin_password)),
                                LocalAccounts: Some(LocalAccounts {
                                    LocalAccount: local_accounts,
                                }),
                            }),
                            AutoLogon: Some(AutoLogon {
                                Password: Password::plain(admin_password),
                                Enabled: "true".into(),
                                LogonCount: Some("1".into()),
                                Username: "Administrator".into(),
                            }),
                            OOBE: Some(OOBE {
                                HideEULAPage: Some("true".into()),
                                HideLocalAccountScreen: Some("true".into()),
                                HideOEMRegistrationScreen: Some("true".into()),
                                HideOnlineAccountScreens: Some("true".into()),
                                HideWirelessSetupInOOBE: Some("true".into()),
                                ProtectYourPC: Some("3".into()),
                                ..Default::default()
                            }),
                            TimeZone: Some(self.timezone.0.clone()),
                            FirstLogonCommands: Some(FirstLogonCommands {
                                SynchronousCommand: vec![SynchronousCommand {
                                    CommandLine: WINDOWS_START_SSH.into(),
                                    Description: Some("Start the build's SSH server".into()),
                                    Order: "1".into(),
                                    RequiresUserInput: Some("false".into()),
                                    action: Some("add".into()),
                                }],
                            }),
                            ..Default::default()
                        },
                    ],
                },
            ],
        };

        unattend
            .to_xml()
            .map_err(|e| anyhow::anyhow!("Failed to serialize Autounattend.xml: {e}"))
    }
}

impl BuildImage for Windows11 {
    fn build(&self, worker: &Builder) -> Result<BuildOutput> {
        let users = match &self.users {
            Some(users) if !users.0.is_empty() => &users.0,
            _ => bail!("Windows needs at least one user account to log in with"),
        };
        for user in users {
            // Windows resolves the name to the computer's account instead
            if user.username.eq_ignore_ascii_case(&self.hostname.0) {
                bail!(
                    "User '{}' can't have the same name as the computer",
                    user.username
                );
            }
        }

        // Only the build uses the built-in Administrator; it's disabled again
        // before the image is finished
        let admin_password: String = rand::rng()
            .sample_iter(&rand::distr::Alphanumeric)
            .take(20)
            .map(char::from)
            .collect();
        let unattend = self.generate_unattend(&admin_password)?;
        debug!(xml = unattend, "Generated Autounattend.xml");

        let mut qemu = QemuBuilder::new(worker, OsCategory::Windows);
        if let Accel::Kvm = worker.accel {
            // Hyper-V enlightenments make Windows much faster under KVM
            qemu = qemu.cpu("host,hv_relaxed,hv_vapic,hv_spinlocks=0x1fff,hv_time");
        }
        let mut qemu = qemu
            .with_iso(&self.iso)?
            .usb_files(HashMap::from([(
                "Autounattend.xml".to_string(),
                unattend.into_bytes(),
            )]))?
            .prepare_ssh()?
            .enable_tpm()?
            .start()?;

        if !worker.has_checkpoint("install") {
            // The install media's boot loader only boots it after a key
            // press. Setup then runs unattended, and the first logon starts
            // sshdog and reports on the serial console.
            let mut install = Vec::new();
            for _ in 0..10 {
                install.push(key!("enter"));
            }
            install.push(wait_text_serial!(WINDOWS_SSH_READY));
            qemu.vnc.run(install)?;
            qemu.checkpoint("install")?;
        }

        // sshdog runs commands with cmd.exe as the built-in Administrator
        let mut ssh = qemu.ssh("Administrator")?;

        // Encryption would be sealed to this VM's TPM
        let encryption = ssh.exec_capture("manage-bde -status C:")?;
        debug!(%encryption, "BitLocker status");
        if !encryption.contains("Fully Decrypted") {
            bail!("The system drive is encrypted; images must not be");
        }

        // Setup only logs a warning when it can't add an account to a group
        let members = ssh.exec_capture("net localgroup Administrators")?;
        for user in users {
            if user.sudo && !members.lines().any(|line| line.trim() == user.username) {
                bail!("Setup didn't make '{}' an administrator", user.username);
            }
            ssh.run(&format!(
                "powershell -NoProfile -Command \"Set-LocalUser -Name '{}' -PasswordNeverExpires $true\"",
                user.username
            ))?;
        }

        info!("Finishing the installation");
        for command in [
            // The build's own access
            "net user Administrator /active:no",
            r#"reg add "HKLM\SOFTWARE\Microsoft\Windows NT\CurrentVersion\Winlogon" /v AutoAdminLogon /t REG_SZ /d 0 /f"#,
            r#"reg delete "HKLM\SOFTWARE\Microsoft\Windows NT\CurrentVersion\Winlogon" /v DefaultPassword /f 2>nul & exit /b 0"#,
            "netsh advfirewall firewall delete rule name=goldboot",
            // A temporary account of the out-of-box experience that can
            // outlive it
            r"net user defaultuser0 /delete 2>nul & exit /b 0",
            // Setup keeps copies of the answer file, which has the passwords
            r#"del /f /q C:\Windows\Panther\unattend.xml C:\Windows\Panther\Unattend\*.xml 2>nul & exit /b 0"#,
            // The hibernation file is sized to the build VM's memory
            "powercfg /hibernate off",
        ] {
            ssh.run(command)?;
        }

        ssh.shutdown("shutdown /s /t 0 /f /d p:4:1")?;
        qemu.shutdown_wait()?;
        Ok(BuildOutput::default())
    }
}

/// Convert a IETF locale (e.g. "en_US") to a Windows locale tag (e.g. "en-US").
fn locale_to_windows_tag(locale: &Locale) -> String {
    locale.language.replace('_', "-")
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
        let xml = windows.generate_unattend("adminpass")?;

        for fragment in [
            // GPT for UEFI
            r#"<CreatePartition wcm:action="add"><Order>1</Order><Size>300</Size><Type>EFI</Type></CreatePartition>"#,
            r#"<Type>MSR</Type>"#,
            r#"<InstallTo><DiskID>0</DiskID><PartitionID>3</PartitionID></InstallTo>"#,
            // The edition and its generic key
            r#"<Key>/IMAGE/NAME</Key><Value>Windows 11 Pro</Value>"#,
            r#"<Key>VK7JG-NPHTM-C97JM-9MPGT-3V66T</Key>"#,
            "<ComputerName>win-gb</ComputerName>",
            "PreventDeviceEncryption",
            // The default user, and the build's one-time logon
            account,
            "<LogonCount>1</LogonCount><Username>Administrator</Username>",
            r"%d:\goldboot\start.cmd",
        ] {
            assert!(xml.contains(fragment), "missing {fragment} in {xml}");
        }
        let _: UnattendXml = quick_xml::de::from_str(&xml)?;
        Ok(())
    }

    #[test]
    fn unknown_edition_needs_a_key() {
        let windows = Windows11 {
            edition: Windows11Edition("Windows 11 Enterprise".to_string()),
            ..Default::default()
        };
        assert!(windows.generate_unattend("adminpass").is_err());
    }
}
