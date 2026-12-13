//! What the Windows builders have in common: Setup installs Windows
//! unattended from an answer file, and the first logon starts goldboot-agent,
//! which the rest of the configuration goes through.

use anyhow::{Context, Result, bail};
use rand::RngExt;
use std::collections::HashMap;
use tracing::{debug, info};
use validator::Validate;

use crate::{
    builder::{
        Builder,
        agent::AgentConnection,
        options::{
            hostname::Hostname,
            iso::Iso,
            locale::Locale,
            packages::Packages,
            product_key,
            timezone::Timezone,
            win11_debloat::{DEBLOAT_LOG_DIR, Win11Debloat},
            windows_registry::WindowsRegistry,
            windows_ssh_server::WindowsSshServer,
            windows_users::WindowsUsers,
        },
        os::BuildOutput,
        qemu::{
            AGENT_PORT, AGENT_READY, Accel, DriveBus, GuestConnection, OsCategory, QemuBuilder,
            WINDOWS_START_AGENT,
        },
        unattend::*,
        vnc::DEFAULT_SERIAL_IDLE_TIMEOUT,
    },
    key, screenshot, wait_text_serial,
};

/// Microsoft's generic key for an edition of Windows 10 or 11, which share
/// them, by the edition's name without the release (e.g. "Pro"). It selects
/// the edition during setup but doesn't activate it.
pub fn generic_key(edition: &str) -> Option<&'static str> {
    Some(match edition {
        "Home" => "YTMG3-N6DKC-DKB77-7M9GH-8HVX7",
        "Home N" => "4CPRK-NM3K3-X6XXQ-RXX86-WXCHW",
        "Home Single Language" => "BT79Q-G7N6G-PGBYW-4YWX6-6F4BT",
        "Pro" => "VK7JG-NPHTM-C97JM-9MPGT-3V66T",
        "Pro N" => "2B87N-8KFHP-DKV6R-Y2C8J-PKCKT",
        "Education" => "YNMGQ-8RYV3-4PGQ3-C8XTP-7CFBY",
        "Education N" => "84NGF-MHBT6-FXBX8-QWJK7-DRR8H",
        "Pro Education" => "8PTT6-RNW4C-6V7J2-C2D3X-MHBPB",
        "Pro Education N" => "GJTYN-HDMQY-FRR76-HVGC7-QPF8P",
        "Pro for Workstations" => "DXG7C-N36C4-C4HTG-X4T3X-2YV77",
        "Pro N for Workstations" => "WYPNQ-8C467-V2W6J-TX4WX-WT2RQ",
        _ => return None,
    })
}

/// Where Chocolatey installs itself.
const CHOCO: &str = r"C:\ProgramData\chocolatey\bin\choco.exe";

/// The commands that install Chocolatey and then the given packages.
fn chocolatey_commands(packages: &Packages) -> Result<Vec<String>> {
    for package in &packages.0 {
        if package.is_empty()
            || !package
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
        {
            bail!("Invalid Chocolatey package name: '{package}'");
        }
    }

    Ok(vec![
        "powershell -NoProfile -ExecutionPolicy Bypass -Command \"[Net.ServicePointManager]::SecurityProtocol = [Net.ServicePointManager]::SecurityProtocol -bor 3072; iex ((New-Object Net.WebClient).DownloadString('https://community.chocolatey.org/install.ps1'))\"".to_string(),
        format!("{CHOCO} install -y --no-progress {}", packages.0.join(" ")),
    ])
}

/// Where Windows installs the OpenSSH Server.
const SSHD: &str = r"C:\Windows\System32\OpenSSH\sshd.exe";

/// Install Windows' own OpenSSH Server and set it up to start with Windows.
fn install_ssh_server(
    ssh: &mut AgentConnection,
    server: &WindowsSshServer,
    users: &WindowsUsers,
) -> Result<()> {
    // A Feature on Demand, which comes from Windows Update
    ssh.run(
        "powershell -NoProfile -Command \"$ErrorActionPreference = 'Stop'; \
         $c = Get-WindowsCapability -Online -Name 'OpenSSH.Server*' | Select-Object -First 1; \
         if (-not $c) { throw 'Windows does not offer the OpenSSH Server' }; \
         if ($c.State -ne 'Installed') { Add-WindowsCapability -Online -Name $c.Name | Out-Null }; \
         if ((Get-WindowsCapability -Online -Name $c.Name).State -ne 'Installed') { throw 'The OpenSSH Server did not install; is Windows Update reachable?' }\"",
    )?;

    ssh.upload(
        server.setup_script(users).as_bytes(),
        "C:/Windows/Temp/goldboot-sshd.ps1",
    )?;
    ssh.run(
        r"powershell -NoProfile -ExecutionPolicy Bypass -File C:\Windows\Temp\goldboot-sshd.ps1",
    )?;
    ssh.run(r"del C:\Windows\Temp\goldboot-sshd.ps1")?;

    // Starting it once checks the configuration
    if ssh.exec("net start sshd")? != 0 {
        // Its own check says what's wrong
        ssh.exec(&format!("{SSHD} -t"))?;
        bail!("The SSH server didn't start; see its configuration check above");
    }
    // The build's agent holds that port until the build is done
    if server.port != AGENT_PORT {
        ssh.run(&format!(
            "powershell -NoProfile -Command \"foreach ($i in 1..10) {{ \
             if (Get-NetTCPConnection -LocalPort {port} -State Listen -ErrorAction SilentlyContinue) {{ exit 0 }}; \
             Start-Sleep 1 }}; exit 1\"",
            port = server.port
        ))
        .with_context(|| format!("The SSH server isn't listening on port {}", server.port))?;
    }
    ssh.run("net stop sshd")?;

    // It made host keys when it started. Every machine deployed from the
    // image makes its own instead when sshd first starts there.
    ssh.run(
        r"del /f /q C:\ProgramData\ssh\ssh_host_* & if exist C:\ProgramData\ssh\ssh_host_* (exit /b 1) else (exit /b 0)",
    )
    .context("Failed to delete the SSH server's host keys")?;
    Ok(())
}

/// Quote a string for PowerShell, which also takes the typographic single
/// quotes as the end of a string.
pub fn ps_quote(value: &str) -> String {
    let mut quoted = String::from("'");
    for c in value.chars() {
        if matches!(c, '\'' | '\u{2018}' | '\u{2019}' | '\u{201a}' | '\u{201b}') {
            quoted.push(c);
        }
        quoted.push(c);
    }
    quoted.push('\'');
    quoted
}

/// Quote a string for PowerShell in a command run from a batch file, where %
/// starts a variable.
pub fn powershell_string(value: &str) -> String {
    ps_quote(value).replace('%', "%%")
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

/// An installation of Windows 10 or 11, from the options of its builder.
pub struct WindowsInstall<'a> {
    pub hostname: &'a Hostname,
    /// Name of the edition (image) on the install media, e.g. "Windows 11 Pro"
    pub edition: &'a str,
    /// The edition's [`generic_key`], if it has one
    pub generic_key: Option<&'static str>,
    pub locale: &'a Locale,
    pub timezone: &'a Timezone,
    pub users: &'a WindowsUsers,
    pub ssh_server: Option<&'a WindowsSshServer>,
    pub product_key: Option<&'a product_key::ProductKey>,
    pub chocolatey: Option<&'a Packages>,
    pub debloat: Option<&'a Win11Debloat>,
    pub registry: Option<&'a WindowsRegistry>,
    pub iso: &'a Iso,
    /// Emulate a TPM, which Windows 11 requires
    pub tpm: bool,
    /// Requirements that Setup shouldn't check because the build VM doesn't
    /// meet them: values of `HKLM\SYSTEM\Setup\LabConfig` (e.g.
    /// "BypassSecureBootCheck"), each with a description of what it skips
    pub skipped_checks: &'a [(&'a str, &'a str)],
}

impl WindowsInstall<'_> {
    /// Check the user accounts, and the name of the computer they're on,
    /// before anything is installed.
    pub fn validate_users(&self) -> Result<()> {
        if self.hostname.0.contains('.') {
            bail!(
                "The hostname '{}' can't have dots in it on Windows",
                self.hostname.0
            );
        }

        self.users
            .validate()
            .map_err(|errors| anyhow::anyhow!("Invalid users: {errors}"))?;

        // The build disables the built-in Administrator when it finishes, and
        // nobody could administer the image without another
        if self.users.administrators().next().is_none() {
            bail!(
                "At least one user must be an administrator (`administrator: true`); the built-in Administrator account is disabled after the build"
            );
        }

        for user in &self.users.0 {
            // Windows resolves the name to the computer's account instead
            if user.username.eq_ignore_ascii_case(&self.hostname.0) {
                bail!(
                    "User '{}' can't have the same name as the computer",
                    user.username
                );
            }
        }

        match &self.ssh_server {
            Some(server) => server.check(&self.users)?,
            None => {
                if let Some(user) = self.users.0.iter().find(|u| !u.authorized_keys.is_empty()) {
                    bail!(
                        "User '{}' has authorized_keys, but there's no ssh_server to use them",
                        user.username
                    );
                }
            }
        }
        Ok(())
    }

    /// Generate Autounattend.xml. The build logs on once as the built-in
    /// Administrator, with the given password, to start goldboot-agent;
    /// everything after that goes through it.
    pub fn generate_unattend(&self, admin_password: &str) -> Result<String> {
        // Setup stops to ask for a key without one
        let product_key = match &self.product_key {
            Some(key) => key.0.clone(),
            None => match self.generic_key {
                Some(key) => key.to_string(),
                None => bail!(
                    "No generic key is known for edition '{}'; set product_key",
                    self.edition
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

        let skipped_checks = (!self.skipped_checks.is_empty()).then(|| RunSynchronous {
            RunSynchronousCommand: self
                .skipped_checks
                .iter()
                .enumerate()
                .map(|(i, (value, description))| {
                    run_command(
                        i + 1,
                        description,
                        &format!(
                            r"reg add HKLM\SYSTEM\Setup\LabConfig /v {value} /t REG_DWORD /d 1 /f"
                        ),
                    )
                })
                .collect(),
        });

        let local_accounts = self
            .users
            .0
            .iter()
            .map(|user| LocalAccount {
                DisplayName: Some(user.username.clone()),
                Group: Some(
                    if user.administrator {
                        "Administrators"
                    } else {
                        "Users"
                    }
                    .into(),
                ),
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
                            RunSynchronous: skipped_checks,
                            // GPT for UEFI: ESP, MSR, recovery, then Windows. Without
                            // a recovery partition, Setup carves one out after
                            // Windows, and deploying would grow that one instead
                            // of Windows (it grows the last partition).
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
                                                Size: Some("1000".into()),
                                                Extend: None,
                                                Type: "Primary".into(),
                                                action: Some("add".into()),
                                            },
                                            CreatePartition {
                                                Order: "4".into(),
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
                                                Format: "FAT32".into(),
                                                Label: "System".into(),
                                                Letter: None,
                                                Order: "1".into(),
                                                PartitionID: "1".into(),
                                                TypeID: None,
                                                action: Some("add".into()),
                                            },
                                            ModifyPartition {
                                                Format: "NTFS".into(),
                                                Label: "Recovery".into(),
                                                Letter: None,
                                                Order: "2".into(),
                                                PartitionID: "3".into(),
                                                TypeID: Some(
                                                    "DE94BBA4-06D1-4D40-A16A-BFD50179D6AC".into(),
                                                ),
                                                action: Some("add".into()),
                                            },
                                            ModifyPartition {
                                                Format: "NTFS".into(),
                                                Label: "Windows".into(),
                                                Letter: Some("C".into()),
                                                Order: "3".into(),
                                                PartitionID: "4".into(),
                                                TypeID: None,
                                                action: Some("add".into()),
                                            },
                                        ],
                                    },
                                    WillWipeDisk: "false".into(),
                                    DiskID: "0".into(),
                                    action: Some("add".into()),
                                },
                            }),
                            ImageInstall: Some(ImageInstall {
                                OSImage: OSImage {
                                    InstallFrom: Some(InstallFrom {
                                        MetaData: vec![MetaData {
                                            Key: "/IMAGE/NAME".into(),
                                            Value: self.edition.to_string(),
                                            action: Some("add".into()),
                                        }],
                                    }),
                                    InstallTo: Some(InstallTo {
                                        DiskID: "0".into(),
                                        PartitionID: "4".into(),
                                    }),
                                    WillShowUI: Some("OnError".into()),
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
                                    CommandLine: WINDOWS_START_AGENT.into(),
                                    Description: Some("Start the build's agent".into()),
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
            .context("Failed to serialize Autounattend.xml")
    }

    /// Install Windows in a VM and configure it.
    pub fn build(&self, worker: &Builder) -> Result<BuildOutput> {
        self.validate_users()?;
        let users = &self.users.0;

        let debloat = self.debloat.map(Win11Debloat::command).transpose()?;
        let chocolatey = match &self.chocolatey {
            Some(packages) if !packages.0.is_empty() => chocolatey_commands(packages)?,
            _ => Vec::new(),
        };
        let registry = match &self.registry {
            Some(registry) if !registry.0.is_empty() => Some(registry.setup_script()?),
            _ => None,
        };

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
            .with_iso(self.iso)?
            .files_on(
                DriveBus::UsbXhci,
                HashMap::from([("Autounattend.xml".to_string(), unattend.into_bytes())]),
            )?
            .prepare_agent()?;
        if self.tpm {
            qemu = qemu.enable_tpm()?;
        }
        let mut qemu = qemu.start()?;

        if !worker.has_checkpoint("install") {
            // The install media's boot loader only boots it after a key
            // press. Setup then runs unattended, and the first logon starts
            // the agent and reports on the serial console.
            let mut install = Vec::new();
            for _ in 0..10 {
                install.push(key!("enter"));
            }
            install.push(wait_text_serial!(AGENT_READY));
            // Setup prints nothing to the serial console until the first
            // logon, which can take well over the default idle limit
            qemu.vnc.serial_idle_timeout = None;
            qemu.vnc.run(install)?;
            qemu.vnc.serial_idle_timeout = Some(DEFAULT_SERIAL_IDLE_TIMEOUT);
            qemu.checkpoint("install")?;
        }

        // The desktop of the first logon. By the time the build shuts the VM
        // down, Windows has turned the display off.
        qemu.vnc.run(vec![screenshot!()])?;

        // The agent runs commands with cmd.exe as the built-in Administrator
        let mut ssh = qemu.agent()?;

        // Encryption would be sealed to this VM's TPM
        let encryption = ssh.exec_capture("manage-bde -status C:")?;
        debug!(%encryption, "BitLocker status");
        if !encryption.contains("Fully Decrypted") {
            bail!("The system drive is encrypted; images must not be");
        }

        // Setup only logs a warning when it can't add an account to a group
        let members = ssh.exec_capture("net localgroup Administrators")?;
        for user in users {
            if user.administrator
                && !members
                    .lines()
                    .any(|line| line.trim().eq_ignore_ascii_case(&user.username))
            {
                bail!("Setup didn't make '{}' an administrator", user.username);
            }
            ssh.run(&format!(
                "powershell -NoProfile -Command \"Set-LocalUser -Name {} -PasswordNeverExpires $true\"",
                powershell_string(&user.username)
            ))?;
        }

        if let Some(command) = debloat {
            info!("Running Win11Debloat");
            // Win11Debloat removes some apps with WinGet, which Windows only
            // registers for a user a while after their first logon, and
            // which some install media leave out entirely
            ssh.upload(
                include_bytes!("winget.ps1"),
                "C:/Windows/Temp/goldboot-winget.ps1",
            )?;
            ssh.run(r"powershell -NoProfile -ExecutionPolicy Bypass -File C:\Windows\Temp\goldboot-winget.ps1")?;
            ssh.run(r"del C:\Windows\Temp\goldboot-winget.ps1")?;
            ssh.run("where winget")?;
            // The log directory must exist, or the log goes to the profile
            ssh.run(&format!("mkdir {DEBLOAT_LOG_DIR} 2>nul & exit /b 0"))?;
            ssh.run(&command)?;
            let log = ssh.exec_capture(&format!(r"type {DEBLOAT_LOG_DIR}\Win11Debloat.log"))?;
            ssh.run(&format!("rmdir /s /q {DEBLOAT_LOG_DIR}"))?;
            Win11Debloat::check_log(&log)?;
        }

        if !chocolatey.is_empty() {
            info!("Installing Chocolatey packages");
            for command in &chocolatey {
                match ssh.exec(command)? {
                    // Installed, but a package wants a reboot
                    0 | 1641 | 3010 => {}
                    code => bail!("command '{command}' exited with code {code}"),
                }
            }
        }

        if let Some(server) = &self.ssh_server {
            info!("Installing the SSH server");
            install_ssh_server(&mut ssh, server, &self.users)?;
        }

        // After everything that changes the registry itself, so that these
        // values are the ones that last
        if let Some(script) = registry {
            info!("Setting registry values");
            ssh.upload(script.as_bytes(), "C:/Windows/Temp/goldboot-registry.ps1")?;
            ssh.run(
                r"powershell -NoProfile -ExecutionPolicy Bypass -File C:\Windows\Temp\goldboot-registry.ps1",
            )?;
            ssh.run(r"del C:\Windows\Temp\goldboot-registry.ps1")?;
        }

        info!("Finishing the installation");
        for command in [
            // The build's own access
            "net user Administrator /active:no",
            r#"reg add "HKLM\SOFTWARE\Microsoft\Windows NT\CurrentVersion\Winlogon" /v AutoAdminLogon /t REG_SZ /d 0 /f"#,
            r#"reg delete "HKLM\SOFTWARE\Microsoft\Windows NT\CurrentVersion\Winlogon" /v DefaultPassword /f 2>nul & exit /b 0"#,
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

        // Removing the firewall rule cuts off this SSH connection, so it goes
        // last, after the shutdown is already scheduled
        qemu.shutdown(
            ssh,
            "shutdown /s /t 5 /f /d p:4:1 & netsh advfirewall firewall delete rule name=goldboot",
        )?;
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
    fn quoting() {
        assert_eq!(ps_quote("plain"), "'plain'");
        assert_eq!(ps_quote("it's"), "'it''s'");
        // PowerShell ends a string at these too
        assert_eq!(ps_quote("it\u{2019}s"), "'it\u{2019}\u{2019}s'");
        assert_eq!(
            ps_quote("\u{2018}a\u{201b}"),
            "'\u{2018}\u{2018}a\u{201b}\u{201b}'"
        );
        // Nothing else is special in a single-quoted string
        assert_eq!(ps_quote("$env:x `n \"q\" %y%"), "'$env:x `n \"q\" %y%'");
        // Except % in a batch file
        assert_eq!(
            powershell_string("it\u{2019}s %y%"),
            "'it\u{2019}\u{2019}s %%y%%'"
        );
    }

    #[test]
    fn chocolatey_packages() -> Result<()> {
        let commands = chocolatey_commands(&Packages(vec!["git".into(), "7zip.install".into()]))?;
        assert_eq!(
            commands[1],
            r"C:\ProgramData\chocolatey\bin\choco.exe install -y --no-progress git 7zip.install"
        );

        for bad in ["git & calc", "", "a\"b"] {
            assert!(chocolatey_commands(&Packages(vec![bad.into()])).is_err());
        }
        Ok(())
    }
}
