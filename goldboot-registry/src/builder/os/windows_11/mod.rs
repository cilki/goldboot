use anyhow::{Context, Result, bail};
use rand::RngExt;
use serde::{Deserialize, Serialize};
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
            packages::Packages,
            product_key,
            timezone::Timezone,
            vm::{Cpus, Memory},
            windows_ssh_server::WindowsSshServer,
            windows_users::{WindowsUser, WindowsUsers},
        },
        prompt::{Prompt, Prompter, select_from},
        qemu::{Accel, OsCategory, QemuBuilder, SSHDOG_PORT, WINDOWS_SSH_READY, WINDOWS_START_SSH},
        ssh::SshConnection,
        unattend::*,
        vnc::DEFAULT_SERIAL_IDLE_TIMEOUT,
    },
    key, screenshot, wait_text_serial,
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

    /// Chocolatey packages to install (e.g. `Packages(["git", "7zip"])`)
    pub chocolatey: Option<Packages>,

    /// Run Win11Debloat (https://github.com/Raphire/Win11Debloat) to remove
    /// preinstalled apps and change settings for every user
    pub debloat: Option<Win11Debloat>,

    /// Install media. Microsoft doesn't offer stable download links, so this
    /// is usually an ISO uploaded to the registry with `goldboot iso push`
    /// (e.g. "registry:windows-11:24h2-amd64").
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

/// Options for running Win11Debloat during the build.
#[derive(Clone, Serialize, Deserialize, Debug, SmartDefault)]
#[serde(default)]
pub struct Win11Debloat {
    /// Win11Debloat parameters (e.g. `["-RunDefaults", "-DisableBing"]`).
    /// `-Silent` and `-Sysprep` are always added, so the changes apply to
    /// every user rather than the account that runs the build.
    /// `-RunDefaults` and `-RunDefaultsLite` apply Win11Debloat's defaults
    /// except for the system restore point, which an image doesn't need.
    #[default(vec!["-RunDefaults".to_string()])]
    pub parameters: Vec<String>,
}

/// Win11Debloat's default settings (`Config/DefaultSettings.json`) without
/// `CreateRestorePoint`. `-RunDefaults` would load them along with the
/// restore point, which can't be left out of it, takes minutes in the build
/// VM, and fails the run when it times out. Settings that don't apply to the
/// installed build are skipped by Win11Debloat.
const DEBLOAT_DEFAULT_SETTINGS: [&str; 14] = [
    "-DisableTelemetry",
    "-DisableSuggestions",
    "-DisableEdgeAds",
    "-DisableLockscreenTips",
    "-DisableBing",
    "-DisableStoreSearchSuggestions",
    "-DisableCopilot",
    "-DisableRecall",
    "-DisableAISvcAutoStart",
    "-DisableWidgets",
    "-HideChat",
    "-ShowKnownFileExt",
    "-Hide3dObjects",
    "-DisableModernStandbyNetworking",
];

impl Prompt for Win11Debloat {
    fn prompt(&mut self, prompter: &mut dyn Prompter) -> Result<()> {
        let parameters = prompter.input(
            "Win11Debloat parameters",
            Some(&self.parameters.join(" ")),
            false,
        )?;
        self.parameters = parameters.split_whitespace().map(String::from).collect();
        Ok(())
    }
}

/// Where the build has Win11Debloat write its log.
const DEBLOAT_LOG_DIR: &str = r"C:\Windows\Temp\goldboot-debloat";

impl Win11Debloat {
    /// The command that downloads and runs the latest Win11Debloat.
    fn command(&self) -> Result<String> {
        let mut parameters = vec![
            "-Silent".to_string(),
            "-Sysprep".to_string(),
            format!("-LogPath '{DEBLOAT_LOG_DIR}'"),
            // The backup would only be left in the build account's profile
            "-SkipRegistryBackup".to_string(),
        ];
        fn add_switch(parameters: &mut Vec<String>, switch: &str) {
            if !parameters.iter().any(|p| p.eq_ignore_ascii_case(switch)) {
                parameters.push(switch.to_string());
            }
        }
        for parameter in &self.parameters {
            if parameter.contains('"') {
                bail!("Win11Debloat parameter {parameter} can't contain double quotes");
            }
            if parameter.starts_with('-') {
                if !parameter[1..].chars().all(|c| c.is_ascii_alphanumeric()) {
                    bail!("Invalid Win11Debloat parameter: {parameter}");
                }
                // The build reads the log to check the result
                if parameter.eq_ignore_ascii_case("-LogPath") {
                    bail!("Win11Debloat's -LogPath is set by the build");
                }
                if parameter.eq_ignore_ascii_case("-CreateRestorePoint") {
                    bail!("Win11Debloat's -CreateRestorePoint isn't supported in images");
                }
                let lite = parameter.eq_ignore_ascii_case("-RunDefaultsLite");
                if lite || parameter.eq_ignore_ascii_case("-RunDefaults") {
                    if !lite {
                        // Apps defaults to the "Default" selection
                        add_switch(&mut parameters, "-RemoveApps");
                    }
                    for setting in DEBLOAT_DEFAULT_SETTINGS {
                        add_switch(&mut parameters, setting);
                    }
                } else {
                    add_switch(&mut parameters, parameter);
                }
            } else {
                // A parameter's value
                parameters.push(powershell_string(parameter));
            }
        }

        Ok(format!(
            "powershell -NoProfile -ExecutionPolicy Bypass -Command \"& ([scriptblock]::Create((irm 'https://debloat.raphi.re/'))) {}\"",
            parameters.join(" ")
        ))
    }

    /// Check Win11Debloat's log for the outcome. It runs in a window of its
    /// own, and exits successfully even when some changes failed.
    fn check_log(log: &str) -> Result<()> {
        for line in log.lines() {
            debug!("(Win11Debloat) {line}");
        }
        for failure in ["app removal(s) failed", "feature change(s) failed"] {
            if let Some(line) = log.lines().find(|line| line.contains(failure)) {
                bail!("Win11Debloat: {}", line.trim());
            }
        }
        if !log.contains("Script completed!") {
            bail!("Win11Debloat didn't finish; see its log above");
        }
        Ok(())
    }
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
    ssh: &mut SshConnection,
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
    // The build's own SSH server holds that port until the build is done
    if server.port != SSHDOG_PORT {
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

/// Quote a string for PowerShell in a command run from a batch file, where %
/// starts a variable.
fn powershell_string(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''").replace('%', "%%"))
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
    /// Check the user accounts before anything is installed.
    fn validate_users(&self) -> Result<()> {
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
            .0
            .iter()
            .map(|user| LocalAccount {
                Description: None,
                DisplayName: Some(user.username.clone()),
                Group: Some(if user.administrator { "Administrators" } else { "Users" }.into()),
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
                                                Active: None,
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
                                            Value: self.edition.0.clone(),
                                            action: Some("add".into()),
                                        }],
                                    }),
                                    InstallTo: Some(InstallTo {
                                        DiskID: "0".into(),
                                        PartitionID: "4".into(),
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
            .context("Failed to serialize Autounattend.xml")
    }
}

impl BuildImage for Windows11 {
    fn build(&self, worker: &Builder) -> Result<BuildOutput> {
        self.validate_users()?;
        let users = &self.users.0;

        let debloat = self
            .debloat
            .as_ref()
            .map(Win11Debloat::command)
            .transpose()?;
        let chocolatey = match &self.chocolatey {
            Some(packages) if !packages.0.is_empty() => chocolatey_commands(packages)?,
            _ => Vec::new(),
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
            ssh.upload(include_bytes!("winget.ps1"), "C:/Windows/Temp/goldboot-winget.ps1")?;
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
            r"%d:\goldboot\start.cmd",
        ] {
            assert!(xml.contains(fragment), "missing {fragment} in {xml}");
        }
        let _: UnattendXml = quick_xml::de::from_str(&xml)?;
        Ok(())
    }

    #[test]
    fn debloat_command() -> Result<()> {
        let default = Win11Debloat::default().command()?;
        assert!(default.contains(
            r#"(irm 'https://debloat.raphi.re/'))) -Silent -Sysprep -LogPath 'C:\Windows\Temp\goldboot-debloat' -SkipRegistryBackup -RemoveApps -DisableTelemetry "#
        ));
        assert!(default.ends_with(" -DisableModernStandbyNetworking\""));
        assert!(!default.contains("RunDefaults"));
        assert!(!default.contains("RestorePoint"));

        // Defaults that are also given separately are only passed once
        let debloat = Win11Debloat {
            parameters: vec![
                "-DisableBing".into(),
                "-RunDefaultsLite".into(),
                "-EnableDarkMode".into(),
            ],
        };
        let command = debloat.command()?;
        assert_eq!(command.matches("-DisableBing").count(), 1);
        assert!(!command.contains("-RemoveApps"));
        assert!(command.ends_with(" -DisableModernStandbyNetworking -EnableDarkMode\""));

        let debloat = Win11Debloat {
            parameters: vec![
                "-silent".into(),
                "-RemoveApps".into(),
                "-Apps".into(),
                "Microsoft.OneDrive,It's%Odd".into(),
            ],
        };
        assert!(
            debloat
                .command()?
                .ends_with("-RemoveApps -Apps 'Microsoft.OneDrive,It''s%%Odd'\"")
        );

        for bad in [
            "-Run\"Defaults",
            "-Run Defaults",
            "a\"b",
            "-logpath",
            "-CreateRestorePoint",
        ] {
            let debloat = Win11Debloat {
                parameters: vec![bad.into()],
            };
            assert!(debloat.command().is_err(), "{bad} accepted");
        }
        Ok(())
    }

    #[test]
    fn debloat_log() {
        let done =
            "> Applying changes...\r\nScript completed! Please check above for any errors.\r\n";
        assert!(Win11Debloat::check_log(done).is_ok());
        assert!(Win11Debloat::check_log("> Applying changes...\r\n").is_err());
        assert!(
            Win11Debloat::check_log(&format!(
                "WARNING: 2 app removal(s) failed. See output above for details.\r\n{done}"
            ))
            .is_err()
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

    fn parse(config: &str) -> Result<Windows11> {
        Ok(ron::Options::default()
            .with_default_extension(ron::extensions::Extensions::IMPLICIT_SOME)
            .from_str(config)?)
    }

    #[test]
    fn deserialize_options() -> Result<()> {
        let windows = parse(
            r#"Windows11(
                minimum_size: MinimumSize("64G"),
                iso: Iso(url: "file:///Win11.iso"),
                users: WindowsUsers([
                    WindowsUser(username: "user", password: "pass", administrator: true),
                    WindowsUser(username: "guest1", password: "pass"),
                ]),
                chocolatey: Packages(["git"]),
                debloat: Win11Debloat(),
            )"#,
        )?;
        assert_eq!(windows.users.0[0].username, "user");
        assert!(windows.users.0[0].administrator);
        assert!(!windows.users.0[1].administrator);
        windows.validate_users()?;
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
                minimum_size: MinimumSize("64G"),
                iso: Iso(url: "file:///Win11.iso"),
                users: WindowsUsers([WindowsUser(username: "user", password: "pass", administrator: true)]),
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
                minimum_size: MinimumSize("64G"),
                cpus: Cpus(8),
                memory: Memory("16G"),
                iso: Iso(url: "file:///Win11.iso"),
                users: WindowsUsers([WindowsUser(username: "user", password: "pass", administrator: true)]),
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
            r#"users: WindowsUsers([
                WindowsUser(username: "user", password: "pass", administrator: true, authorized_keys: ["{KEY}"]),
            ]),"#
        );

        let windows = parse(&format!(
            r#"Windows11(
                minimum_size: MinimumSize("64G"),
                iso: Iso(url: "file:///Win11.iso"),
                {users}
                ssh_server: WindowsSshServer(port: 2200, default_shell: PowerShell),
            )"#
        ))?;
        windows.validate_users()?;
        let server = windows.ssh_server.as_ref().unwrap();
        assert_eq!(server.port, 2200);
        assert!(!server.password_authentication);
        assert_eq!(windows.users.0[0].authorized_keys, [KEY]);

        // Keys nobody could use
        let windows = parse(&format!(
            r#"Windows11(
                minimum_size: MinimumSize("64G"),
                iso: Iso(url: "file:///Win11.iso"),
                {users}
            )"#
        ))?;
        assert!(windows.validate_users().is_err());
        Ok(())
    }

    #[test]
    fn users_are_required() {
        let error = parse(
            r#"Windows11(
                minimum_size: MinimumSize("64G"),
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

        windows(vec![user("admin", true), user("user", false)]).validate_users()?;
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
                windows(users.clone()).validate_users().is_err(),
                "{users:?} accepted"
            );
        }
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
