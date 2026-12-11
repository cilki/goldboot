//! Serde bindings for Microsoft Windows Autounattend.xml.
#![allow(non_snake_case)]

use anyhow::Result;
use serde::Serialize;

/// Represents an unattend.xml file.
#[derive(Clone, Serialize)]
#[serde(rename = "unattend")]
pub struct UnattendXml {
    #[serde(rename = "@xmlns")]
    pub xmlns: String,
    pub settings: Vec<Settings>,
}

impl UnattendXml {
    /// Serialize to a complete XML document.
    pub fn to_xml(&self) -> Result<String> {
        Ok(format!(
            "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n{}",
            quick_xml::se::to_string(&self)?
        ))
    }
}

#[derive(Clone, Serialize)]
#[serde(rename = "settings")]
pub struct Settings {
    pub component: Vec<Component>,
    #[serde(rename = "@pass")]
    pub pass: String,
}

#[derive(Clone, Serialize)]
#[serde(rename = "component")]
pub struct Component {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub AutoLogon: Option<AutoLogon>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ComputerName: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub DiskConfiguration: Option<DiskConfiguration>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub FirstLogonCommands: Option<FirstLogonCommands>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ImageInstall: Option<ImageInstall>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub InputLocale: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub OOBE: Option<OOBE>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub RunSynchronous: Option<RunSynchronous>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub SetupUILanguage: Option<SetupUILanguage>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub SystemLocale: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub TimeZone: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub UILanguage: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub UserAccounts: Option<UserAccounts>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub UserData: Option<UserData>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub UserLocale: Option<String>,
    #[serde(rename = "@language")]
    pub language: String,
    #[serde(rename = "@name")]
    pub name: String,
    #[serde(rename = "@processorArchitecture")]
    pub processorArchitecture: String,
    #[serde(rename = "@publicKeyToken")]
    pub publicKeyToken: String,
    #[serde(rename = "@versionScope")]
    pub versionScope: String,
    #[serde(rename = "@xmlns:wcm")]
    pub xmlns_wcm: String,
    #[serde(rename = "@xmlns:xsi")]
    pub xmlns_xsi: String,
}

impl Default for Component {
    fn default() -> Self {
        Component {
            AutoLogon: None,
            ComputerName: None,
            DiskConfiguration: None,
            FirstLogonCommands: None,
            ImageInstall: None,
            InputLocale: None,
            OOBE: None,
            RunSynchronous: None,
            SetupUILanguage: None,
            SystemLocale: None,
            TimeZone: None,
            UILanguage: None,
            UserAccounts: None,
            UserData: None,
            UserLocale: None,
            language: "neutral".into(),
            name: "".into(),
            processorArchitecture: "amd64".into(),
            publicKeyToken: "31bf3856ad364e35".into(),
            versionScope: "nonSxS".into(),
            xmlns_wcm: "http://schemas.microsoft.com/WMIConfig/2002/State".into(),
            xmlns_xsi: "http://www.w3.org/2001/XMLSchema-instance".into(),
        }
    }
}

#[derive(Clone, Serialize)]
pub struct RunSynchronous {
    pub RunSynchronousCommand: Vec<RunSynchronousCommand>,
}

#[derive(Clone, Serialize)]
pub struct RunSynchronousCommand {
    pub Path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub Description: Option<String>,
    pub Order: String,
    #[serde(rename = "@wcm:action", skip_serializing_if = "Option::is_none")]
    pub action: Option<String>,
}

#[derive(Clone, Serialize)]
pub struct SetupUILanguage {
    pub UILanguage: String,
}

#[derive(Clone, Serialize)]
pub struct UserData {
    pub AcceptEula: String,
    pub FullName: String,
    pub Organization: String,
    /// Omit to install without a key, which requires the image to be chosen
    /// with [`OSImage::InstallFrom`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ProductKey: Option<ProductKey>,
}

#[derive(Clone, Serialize)]
pub struct ProductKey {
    pub Key: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub WillShowUI: Option<String>,
}

#[derive(Clone, Serialize)]
pub struct FirstLogonCommands {
    pub SynchronousCommand: Vec<SynchronousCommand>,
}

#[derive(Clone, Serialize)]
pub struct SynchronousCommand {
    pub CommandLine: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub Description: Option<String>,
    pub Order: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub RequiresUserInput: Option<String>,
    #[serde(rename = "@wcm:action", skip_serializing_if = "Option::is_none")]
    pub action: Option<String>,
}

#[derive(Clone, Default, Serialize)]
pub struct UserAccounts {
    /// Password of the built-in Administrator account. Setting it enables
    /// the account.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub AdministratorPassword: Option<Password>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub LocalAccounts: Option<LocalAccounts>,
}

#[derive(Clone, Serialize)]
pub struct LocalAccounts {
    pub LocalAccount: Vec<LocalAccount>,
}

#[derive(Clone, Serialize)]
pub struct LocalAccount {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub DisplayName: Option<String>,
    /// Semicolon-separated local groups (e.g. "Administrators")
    #[serde(skip_serializing_if = "Option::is_none")]
    pub Group: Option<String>,
    pub Name: String,
    pub Password: Password,
    #[serde(rename = "@wcm:action", skip_serializing_if = "Option::is_none")]
    pub action: Option<String>,
}

#[derive(Clone, Serialize)]
pub struct Password {
    pub Value: String,
    pub PlainText: String,
}

impl Password {
    /// A password given in plain text.
    pub fn plain(value: impl Into<String>) -> Self {
        Password {
            Value: value.into(),
            PlainText: "true".into(),
        }
    }
}

/// Logs an account on automatically after setup.
#[derive(Clone, Serialize)]
pub struct AutoLogon {
    pub Password: Password,
    pub Enabled: String,
    /// How many times to log on automatically before turning it off
    #[serde(skip_serializing_if = "Option::is_none")]
    pub LogonCount: Option<String>,
    pub Username: String,
}

/// Controls the out-of-box experience (the first-boot setup screens).
#[derive(Clone, Default, Serialize)]
pub struct OOBE {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub HideEULAPage: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub HideLocalAccountScreen: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub HideOEMRegistrationScreen: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub HideOnlineAccountScreens: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub HideWirelessSetupInOOBE: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ProtectYourPC: Option<String>,
}

#[derive(Clone, Serialize)]
pub struct DiskConfiguration {
    pub Disk: Disk,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub WillShowUI: Option<String>,
}

#[derive(Clone, Serialize)]
pub struct Disk {
    pub CreatePartitions: CreatePartitions,
    pub DiskID: String,
    pub ModifyPartitions: ModifyPartitions,
    pub WillWipeDisk: String,
    #[serde(rename = "@wcm:action", skip_serializing_if = "Option::is_none")]
    pub action: Option<String>,
}

#[derive(Clone, Serialize)]
pub struct CreatePartitions {
    pub CreatePartition: Vec<CreatePartition>,
}

#[derive(Clone, Serialize)]
pub struct CreatePartition {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub Extend: Option<String>,
    pub Order: String,
    /// Size in MB
    #[serde(skip_serializing_if = "Option::is_none")]
    pub Size: Option<String>,
    /// "Primary", "EFI", "MSR", or "Extended"/"Logical" (MBR)
    pub Type: String,
    #[serde(rename = "@wcm:action", skip_serializing_if = "Option::is_none")]
    pub action: Option<String>,
}

#[derive(Clone, Serialize)]
pub struct ModifyPartitions {
    pub ModifyPartition: Vec<ModifyPartition>,
}

#[derive(Clone, Serialize)]
pub struct ModifyPartition {
    pub Format: String,
    pub Label: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub Letter: Option<String>,
    pub Order: String,
    pub PartitionID: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub TypeID: Option<String>,
    #[serde(rename = "@wcm:action", skip_serializing_if = "Option::is_none")]
    pub action: Option<String>,
}

#[derive(Clone, Serialize)]
pub struct ImageInstall {
    pub OSImage: OSImage,
}

#[derive(Clone, Serialize)]
pub struct OSImage {
    /// Which image to install when the install media holds several (e.g.
    /// one per edition)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub InstallFrom: Option<InstallFrom>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub InstallTo: Option<InstallTo>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub WillShowUI: Option<String>,
}

#[derive(Clone, Serialize)]
pub struct InstallFrom {
    pub MetaData: Vec<MetaData>,
}

/// Selects an image by its metadata, e.g. `/IMAGE/NAME` = "Windows 11 Pro" or
/// `/IMAGE/INDEX` = "6".
#[derive(Clone, Serialize)]
pub struct MetaData {
    pub Key: String,
    pub Value: String,
    #[serde(rename = "@wcm:action", skip_serializing_if = "Option::is_none")]
    pub action: Option<String>,
}

#[derive(Clone, Serialize)]
pub struct InstallTo {
    pub DiskID: String,
    pub PartitionID: String,
}

/// Check that every element of `xml` is closed, in order.
#[cfg(test)]
pub fn check_well_formed(xml: &str) -> Result<()> {
    use quick_xml::events::Event;

    let mut reader = quick_xml::Reader::from_str(xml);
    let mut depth = 0usize;
    loop {
        match reader.read_event()? {
            Event::Start(_) => depth += 1,
            Event::End(_) => depth -= 1,
            Event::Eof => break,
            _ => {}
        }
    }
    anyhow::ensure!(depth == 0, "{depth} elements are never closed");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_serialize() {
        let unattend = UnattendXml {
            xmlns: "urn:schemas-microsoft-com:unattend".into(),
            settings: vec![Settings {
                pass: "oobeSystem".into(),
                component: vec![Component {
                    name: "Microsoft-Windows-Shell-Setup".into(),
                    UserAccounts: Some(UserAccounts {
                        AdministratorPassword: Some(Password::plain("secret")),
                        LocalAccounts: Some(LocalAccounts {
                            LocalAccount: vec![LocalAccount {
                                DisplayName: None,
                                Group: Some("Administrators".into()),
                                Name: "alice".into(),
                                Password: Password::plain("wonderland"),
                                action: Some("add".into()),
                            }],
                        }),
                    }),
                    AutoLogon: Some(AutoLogon {
                        Password: Password::plain("secret"),
                        Enabled: "true".into(),
                        LogonCount: Some("1".into()),
                        Username: "Administrator".into(),
                    }),
                    OOBE: Some(OOBE {
                        HideEULAPage: Some("true".into()),
                        ..Default::default()
                    }),
                    TimeZone: Some("UTC".into()),
                    ..Default::default()
                }],
            }],
        };

        let xml = unattend.to_xml().unwrap();
        assert!(xml.starts_with("<?xml version=\"1.0\" encoding=\"utf-8\"?>"));
        for fragment in [
            r#"<settings pass="oobeSystem">"#,
            r#"<AdministratorPassword><Value>secret</Value><PlainText>true</PlainText></AdministratorPassword>"#,
            r#"<LocalAccounts><LocalAccount wcm:action="add"><Group>Administrators</Group><Name>alice</Name>"#,
            r#"<AutoLogon><Password><Value>secret</Value><PlainText>true</PlainText></Password><Enabled>true</Enabled><LogonCount>1</LogonCount><Username>Administrator</Username></AutoLogon>"#,
            r#"<OOBE><HideEULAPage>true</HideEULAPage></OOBE>"#,
            r#"<TimeZone>UTC</TimeZone>"#,
        ] {
            assert!(xml.contains(fragment), "missing {fragment} in {xml}");
        }

        check_well_formed(&xml).unwrap();
        for broken in [
            xml.replace("</OOBE>", ""),
            xml.replace("</unattend>", ""),
            xml.replace("<Group>", "<Grop>"),
        ] {
            assert!(check_well_formed(&broken).is_err(), "{broken}");
        }
    }
}
