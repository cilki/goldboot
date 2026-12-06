use std::collections::HashMap;

use anyhow::Result;
use serde::{Deserialize, Serialize};
use smart_default::SmartDefault;
use tracing::debug;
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
            vm::{Cpus, Memory},
            windows_users::WindowsUsers,
        },
        qemu::{OsCategory, QemuBuilder},
        unattend::*,
    },
    enter, wait,
};

use super::{BuildImage, BuildOutput};

/// Windows 10 is a major release of Microsoft's Windows NT operating system.
///
/// Upstream: https://microsoft.com
/// Maintainer: cilki
#[goldboot_macros::Os(architectures(Amd64))]
#[derive(Clone, Serialize, Deserialize, Validate, Debug, SmartDefault, goldboot_macros::Prompt)]
pub struct Windows10 {
    pub arch: Arch,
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

    /// Locale and keyboard settings
    #[serde(default)]
    pub locale: Locale,

    /// System timezone in Windows format (e.g. "UTC", "Eastern Standard Time")
    #[serde(default)]
    pub timezone: Timezone,

    /// Additional local user accounts to create
    pub users: Option<WindowsUsers>,

    /// Windows product key (leave unset to use a generic/evaluation key)
    pub product_key: Option<product_key::ProductKey>,

    /// Install media. Microsoft doesn't offer stable download links, so this
    /// is usually an ISO uploaded to the registry with `goldboot iso push`
    /// (e.g. "registry:windows-10:22h2-amd64").
    #[default(Iso {
        url: "http://example.com".parse().unwrap(),
        checksum: None,
    })]
    pub iso: Iso,
}

impl Windows10 {
    fn generate_unattend(&self) -> Result<String> {
        let product_key = self
            .product_key
            .as_ref()
            .map(|k| k.0.clone())
            // Generic/KMS key for Windows 10 Pro
            .unwrap_or_else(|| "W269N-WFGWX-YVC9B-4J6C9-T83GX".to_string());

        let locale_tag = locale_to_windows_tag(&self.locale);

        let mut first_logon_commands = vec![
            // Set timezone
            SynchronousCommand {
                CommandLine: format!(
                    r#"powershell -Command "Set-TimeZone -Id '{}'""#,
                    self.timezone.0
                ),
                Description: Some("Set timezone".into()),
                Order: "1".into(),
                RequiresUserInput: None,
                action: None,
            },
        ];

        // Create extra users
        if let Some(users) = &self.users {
            for (i, user) in users.0.iter().enumerate() {
                let order = (i + 2).to_string();
                first_logon_commands.push(SynchronousCommand {
                    CommandLine: format!(
                        r#"powershell -Command "New-LocalUser -Name '{}' -Password (ConvertTo-SecureString '{}' -AsPlainText -Force) -FullName '{}' -PasswordNeverExpires""#,
                        user.username, user.password, user.username
                    ),
                    Description: Some(format!("Create user {}", user.username)),
                    Order: order.clone(),
                    RequiresUserInput: None,
                    action: None,
                });
                if user.administrator {
                    first_logon_commands.push(SynchronousCommand {
                        CommandLine: format!(
                            r#"powershell -Command "Add-LocalGroupMember -Group 'Administrators' -Member '{}'""#,
                            user.username
                        ),
                        Description: Some(format!("Add {} to Administrators", user.username)),
                        Order: format!("{}.1", order),
                        RequiresUserInput: None,
                        action: None,
                    });
                }
            }
        }

        let unattended = UnattendXml {
            xmlns: "urn:schemas-microsoft-com:unattend".into(),
            settings: vec![
                Settings {
                    pass: "windowsPE".into(),
                    component: vec![
                        Component {
                            name: "Microsoft-Windows-International-Core-WinPE".into(),
                            UILanguage: Some(locale_tag.clone()),
                            UserLocale: Some(locale_tag.clone()),
                            SystemLocale: Some(locale_tag.clone()),
                            InputLocale: Some(self.locale.keyboard.clone()),
                            SetupUILanguage: Some(SetupUILanguage {
                                UILanguage: locale_tag.clone(),
                            }),
                            ..Default::default()
                        },
                        Component {
                            name: "Microsoft-Windows-Setup".into(),
                            DiskConfiguration: Some(DiskConfiguration {
                                WillShowUI: None,
                                Disk: Disk {
                                    CreatePartitions: CreatePartitions {
                                        CreatePartition: vec![
                                            CreatePartition {
                                                Order: "1".into(),
                                                Size: Some("100".into()),
                                                Extend: None,
                                                Type: "Primary".into(),
                                                action: None,
                                            },
                                            CreatePartition {
                                                Order: "2".into(),
                                                Size: None,
                                                Extend: None,
                                                Type: "Primary".into(),
                                                action: None,
                                            },
                                        ],
                                    },
                                    ModifyPartitions: ModifyPartitions {
                                        ModifyPartition: vec![
                                            ModifyPartition {
                                                Format: "NTFS".into(),
                                                Label: "System".into(),
                                                Order: "1".into(),
                                                PartitionID: "1".into(),
                                                Active: None,
                                                TypeID: None,
                                                action: None,
                                                Letter: None,
                                            },
                                            ModifyPartition {
                                                Format: "NTFS".into(),
                                                Label: "OS".into(),
                                                Order: "2".into(),
                                                PartitionID: "2".into(),
                                                Active: None,
                                                TypeID: None,
                                                action: None,
                                                Letter: Some("C".into()),
                                            },
                                        ],
                                    },
                                    WillWipeDisk: "false".into(),
                                    action: None,
                                    DiskID: "0".into(),
                                },
                            }),
                            ImageInstall: Some(ImageInstall {
                                OSImage: OSImage {
                                    InstallFrom: None,
                                    InstallTo: Some(InstallTo {
                                        DiskID: "0".into(),
                                        PartitionID: "2".into(),
                                    }),
                                    WillShowUI: Some("Never".into()),
                                    InstallToAvailablePartition: None,
                                },
                            }),
                            UserData: Some(UserData {
                                AcceptEula: "true".into(),
                                FullName: "goldboot".into(),
                                Organization: "goldboot".into(),
                                ProductKey: Some(ProductKey {
                                    Key: product_key,
                                    WillShowUI: Some("Never".into()),
                                }),
                            }),
                            ..Default::default()
                        },
                    ],
                },
                Settings {
                    pass: "specialize".into(),
                    component: vec![Component {
                        name: "Microsoft-Windows-Shell-Setup".into(),
                        ComputerName: Some(self.hostname.0.clone()),
                        ..Default::default()
                    }],
                },
                Settings {
                    pass: "oobeSystem".into(),
                    component: vec![Component {
                        name: "Microsoft-Windows-Shell-Setup".into(),
                        FirstLogonCommands: Some(FirstLogonCommands {
                            SynchronousCommand: first_logon_commands,
                        }),
                        ..Default::default()
                    }],
                },
            ],
        };

        unattended.to_xml()
    }
}

impl BuildImage for Windows10 {
    fn build(&self, worker: &Builder) -> Result<BuildOutput> {
        let unattended_xml = self.generate_unattend()?;
        debug!(xml = unattended_xml, "Generated Autounattend.xml");

        let mut qemu = QemuBuilder::new(worker, OsCategory::Windows)
            .with_iso(&self.iso)?
            .floppy_files(HashMap::from([(
                "Autounattend.xml".to_string(),
                unattended_xml.as_bytes().to_vec(),
            )]))?
            .prepare_ssh()?
            .start()?;

        // Send boot command
        #[rustfmt::skip]
        qemu.vnc.run(vec![
            wait!(4),
            enter!(),
        ])?;

        // Wait for SSH
        // let mut ssh = qemu.ssh_wait(context.ssh_port, &self.username, &self.password)?;

        // Shutdown
        // qemu.shutdown(ssh, "shutdown /s /t 0 /f /d p:4:1")?;
        qemu.shutdown_wait()?;
        Ok(BuildOutput::default())
    }
}

/// Convert a IETF locale (e.g. "en_US") to a Windows locale tag (e.g. "en-US").
fn locale_to_windows_tag(locale: &Locale) -> String {
    locale.language.replace('_', "-")
}
