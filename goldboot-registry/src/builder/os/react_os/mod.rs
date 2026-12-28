use anyhow::{Context, Result, bail};
use rand::RngExt;
use serde::{Deserialize, Serialize};
use smart_default::SmartDefault;
use std::time::Duration;
use strum::Display;
use tracing::warn;
use validator::{Validate, ValidationError};

use crate::{
    builder::{
        Builder,
        agent::AgentConnection,
        options::{
            hostname::Hostname,
            image_name::ImageName,
            iso::Iso,
            minimum_size::MinimumSize,
            timezone::Timezone,
            vm::{Cpus, Memory},
            windows_users::WindowsUsers,
        },
        qemu::{GuestConnection, OsCategory, QemuBuilder, QemuProcess, WINDOWS_AGENT_READY},
    },
    enter, key, screenshot, wait_text_ocr, wait_text_serial,
};

use super::{BuildImage, BuildOutput};

/// ReactOS is an open-source operating system that runs Windows programs and
/// drivers.
///
/// It only boots from a BIOS, so its images are for machines that have one or
/// whose UEFI firmware can emulate one (a "CSM").
///
/// Upstream: https://reactos.org
/// Maintainer: cilki
#[goldboot_macros::Os(architectures(I386))]
#[derive(Clone, Serialize, Deserialize, Validate, Debug, SmartDefault, goldboot_macros::Prompt)]
#[serde(default)]
#[validate(schema(function = "validate_options"))]
pub struct ReactOs {
    /// Name of the image this element is built into.
    pub name: ImageName,

    #[default(MinimumSize("8G".to_string()))]
    pub minimum_size: MinimumSize,

    /// Virtual CPUs of the VM that builds the image
    #[serde(default)]
    pub cpus: Cpus,

    /// Memory of the VM that builds the image
    #[serde(default)]
    pub memory: Memory,

    pub release: ReactOsRelease,

    pub edition: ReactOsEdition,

    /// The computer's name: up to 15 characters, without dots
    #[serde(default)]
    pub hostname: Hostname,

    /// System timezone in Windows format (e.g. "UTC", "Eastern Standard Time")
    #[serde(default)]
    pub timezone: Timezone,

    /// Local user accounts. Without any, ReactOS logs on as its built-in
    /// Administrator without asking for a password, as its own installer
    /// leaves it. With some, it asks who logs on, and one of them has to be
    /// an administrator: the built-in Administrator gets a password that
    /// nobody knows. Passwords can be up to 14 characters.
    pub users: WindowsUsers,

    /// Install media: the ISO, or the zip archive it's published in. Defaults
    /// to that of `release`.
    pub iso: Option<Iso>,
}

/// The time zones of ReactOS and the numbers its setup knows them by, from
/// `HKLM\SOFTWARE\Microsoft\Windows NT\CurrentVersion\Time Zones`.
const TIME_ZONES: &[(&str, u16)] = &[
    ("Afghanistan Standard Time", 175),
    ("Alaskan Standard Time", 3),
    ("Arab Standard Time", 150),
    ("Arabian Standard Time", 165),
    ("Arabic Standard Time", 158),
    ("Atlantic Standard Time", 50),
    ("AUS Central Standard Time", 245),
    ("AUS Eastern Standard Time", 255),
    ("Azores Standard Time", 80),
    ("Belarus Standard Time", 142),
    ("Canada Central Standard Time", 25),
    ("Cape Verde Standard Time", 83),
    ("Caucasus Standard Time", 170),
    ("Cen. Australia Standard Time", 250),
    ("Central America Standard Time", 33),
    ("Central Asia Standard Time", 195),
    ("Central Europe Standard Time", 95),
    ("Central European Standard Time", 100),
    ("Central Pacific Standard Time", 280),
    ("Central Standard Time", 20),
    ("Central Standard Time (Mexico)", 30),
    ("China Standard Time", 210),
    ("Dateline Standard Time", 0),
    ("E. Africa Standard Time", 155),
    ("E. Australia Standard Time", 260),
    ("E. Europe Standard Time", 115),
    ("E. South America Standard Time", 65),
    ("Eastern Standard Time", 35),
    ("Egypt Standard Time", 120),
    ("Ekaterinburg Standard Time", 180),
    ("Fiji Standard Time", 285),
    ("FLE Standard Time", 125),
    ("GMT Standard Time", 85),
    ("Greenland Standard Time", 73),
    ("Greenwich Standard Time", 90),
    ("GTB Standard Time", 130),
    ("Hawaiian Standard Time", 2),
    ("India Standard Time", 190),
    ("Iran Standard Time", 160),
    ("Israel Standard Time", 135),
    ("Kaliningrad Standard Time", 143),
    ("Korea Standard Time", 230),
    ("Magadan Standard Time", 283),
    ("Mid-Atlantic Standard Time", 75),
    ("Mountain Standard Time", 10),
    ("Mountain Standard Time (Mexico)", 13),
    ("Myanmar Standard Time", 203),
    ("N. Central Asia Standard Time", 204),
    ("Nepal Standard Time", 193),
    ("New Zealand Standard Time", 290),
    ("Newfoundland Standard Time", 60),
    ("North Asia East Standard Time", 227),
    ("North Asia Standard Time", 207),
    ("Omsk Standard Time", 201),
    ("Pacific SA Standard Time", 56),
    ("Pacific Standard Time", 4),
    ("Romance Standard Time", 105),
    ("Russia Time Zone 10", 282),
    ("Russia Time Zone 11", 288),
    ("Russia Time Zone 3", 172),
    ("Russian Standard Time", 145),
    ("SA Eastern Standard Time", 70),
    ("SA Pacific Standard Time", 45),
    ("SA Western Standard Time", 55),
    ("Samoa Standard Time", 1),
    ("SE Asia Standard Time", 205),
    ("Singapore Standard Time", 215),
    ("South Africa Standard Time", 140),
    ("Sri Lanka Standard Time", 194),
    ("Taipei Standard Time", 220),
    ("Tasmania Standard Time", 265),
    ("Tokyo Standard Time", 235),
    ("Tomsk Standard Time", 208),
    ("Tonga Standard Time", 300),
    ("Turkey Standard Time", 157),
    ("Ulaanbaatar Standard Time", 226),
    ("US Eastern Standard Time", 40),
    ("US Mountain Standard Time", 15),
    ("Vladivostok Standard Time", 270),
    ("W. Australia Standard Time", 225),
    ("W. Europe Standard Time", 110),
    ("West Asia Standard Time", 185),
    ("West Pacific Standard Time", 275),
    ("Yakutsk Standard Time", 240),
];

/// The number of a time zone, if ReactOS has it.
fn time_zone_index(name: &str) -> Option<u16> {
    // ReactOS has no zone called UTC. This one is at UTC all year.
    let name = match name {
        "UTC" => "Greenwich Standard Time",
        name => name,
    };
    TIME_ZONES
        .iter()
        .find(|(zone, _)| zone.eq_ignore_ascii_case(name))
        .map(|(_, index)| *index)
}

/// Passwords are set with `net user`, which takes them on a command line.
const MAX_PASSWORD_LENGTH: usize = 14;

/// Where ReactOS keeps the built-in Administrator account, whose `NTPwd` is
/// the hash of its password.
const ADMINISTRATOR: &str = r"HKLM\SAM\SAM\Domains\Account\Users\000001F4";

fn validate_options(os: &ReactOs) -> std::result::Result<(), ValidationError> {
    let error = |message: String| Err(ValidationError::new("reactos").with_message(message.into()));

    let hostname = &os.hostname.0;
    if hostname.len() > 15 || hostname.contains('.') {
        return error(format!(
            "hostname: '{hostname}' can't name a ReactOS computer: it's up to 15 characters, without dots"
        ));
    }
    if time_zone_index(&os.timezone.0).is_none() {
        return error(format!(
            "timezone: ReactOS has no time zone '{}'; it takes Windows' names, e.g. \"UTC\" or \"Eastern Standard Time\"",
            os.timezone.0
        ));
    }

    if let Err(errors) = os.users.validate() {
        return error(format!("{errors}"));
    }
    if !os.users.0.is_empty() && os.users.administrators().next().is_none() {
        return error(
            "users: at least one user must be an administrator (`administrator: true`); nobody \
             knows the password the built-in Administrator account gets"
                .to_string(),
        );
    }
    for user in &os.users.0 {
        let name = &user.username;
        if name.eq_ignore_ascii_case(hostname) {
            return error(format!(
                "users: '{name}' can't have the same name as the computer"
            ));
        }
        if !user.authorized_keys.is_empty() {
            return error(format!(
                "users: '{name}' has authorized_keys, but ReactOS has no SSH server"
            ));
        }
        // What a command line would take for something else
        if name.contains('%') {
            return error(format!("users: the name '{name}' can't contain '%'"));
        }
        if user.password.chars().count() > MAX_PASSWORD_LENGTH
            || user
                .password
                .contains(|c: char| c == '%' || c == '"' || c.is_control())
        {
            return error(format!(
                "users: the password of '{name}' can be up to {MAX_PASSWORD_LENGTH} characters, \
                 without '%' or '\"'"
            ));
        }
    }
    Ok(())
}

/// Where the first stage of setup leaves its answers for the second.
const SETUP_ANSWERS: &str = r"C:\ReactOS\system32\$winnt$.inf";

impl ReactOs {
    /// The install media: the configured ISO, or else the release's.
    fn iso(&self) -> Iso {
        if let Some(iso) = &self.iso {
            return iso.clone();
        }
        let (version, sha256) = match self.release {
            ReactOsRelease::V0_4_16 => (
                "0.4.16",
                "e5851510cf5b79ef51a76b8155dd5ef7faca1155f44d0a1d41c35b77ece4ce2a",
            ),
        };
        Iso::with_sha256(
            &format!(
                "https://github.com/reactos/reactos/releases/download/{version}-release/ReactOS-{version}-i386.zip"
            ),
            sha256,
        )
        .expect("the release's URL is valid")
    }

    /// The answers for the second stage of setup, which then asks nothing,
    /// in place of those the first stage copied from the install media.
    /// `existing` is the file as the first stage wrote it: what it says about
    /// the install itself comes first and is kept.
    fn setup_answers(&self, existing: &str) -> Result<String> {
        let install = existing.split("[Unattend]").next().unwrap_or_default();
        let time_zone = time_zone_index(&self.timezone.0)
            .with_context(|| format!("ReactOS has no time zone '{}'", self.timezone.0))?;
        let edition = match self.edition {
            ReactOsEdition::Server => 0,
            ReactOsEdition::Workstation => 1,
            ReactOsEdition::ServerCore => 2,
        };

        // The first logon starts the agent from its floppy disk
        let answers = format!(
            r#"[Unattend]
Signature = "$ReactOS$"
UnattendSetupEnabled = yes
FullName = "{hostname}"
ComputerName = "{hostname}"
TimeZoneIndex = {time_zone}
RappsDownload = no
LocaleID = 409
InstallationType = {edition}

[GuiRunOnce]
"cmd.exe /c A:\goldboot-agent.cmd"

[Shell]
DefaultThemesOff = no
CustomDefaultThemeFile = "%WINDIR%\Resources\Themes\Lautus\lautus.msstyles"
"#,
            hostname = self.hostname.0,
        );
        Ok(format!("{install}{}", answers.replace('\n', "\r\n")))
    }

    /// Create the user accounts, and keep everyone else out of the built-in
    /// one.
    fn create_users(&self, agent: &mut AgentConnection) -> Result<()> {
        if self.users.0.is_empty() {
            return Ok(());
        }
        for user in &self.users.0 {
            let account = [
                ("GB_USER", user.username.as_str()),
                ("GB_PASSWORD", user.password.as_str()),
            ];
            run_with(
                agent,
                r#"net user "%GB_USER%" "%GB_PASSWORD%" /add"#,
                &account,
            )?;
            if user.administrator {
                run_with(
                    agent,
                    r#"net localgroup Administrators "%GB_USER%" /add"#,
                    &account,
                )?;
            }
        }

        // ReactOS logs a disabled account on all the same, and `net user`
        // leaves the password of an account that exists as it was while
        // saying it changed it. So the built-in Administrator gets the hash
        // of a password in place of a password: a random one, which no
        // password is known to have. Until then it has the hash of no
        // password, which lets any password in.
        agent
            .run(&format!(r#"reg query "{ADMINISTRATOR}" /v NTPwd"#))
            .context("ReactOS doesn't keep the Administrator's password where it used to")?;
        let hash = hex::encode_upper(rand::rng().random::<[u8; 16]>());
        run_with(
            agent,
            &format!(r#"reg add "{ADMINISTRATOR}" /v NTPwd /t REG_BINARY /d %GB_HASH% /f"#),
            &[("GB_HASH", &hash)],
        )?;
        // Setup has it log on by itself
        agent.run(
            r#"reg add "HKLM\SOFTWARE\Microsoft\Windows NT\CurrentVersion\Winlogon" /v AutoAdminLogon /t REG_SZ /d 0 /f"#,
        )
    }
}

/// Run a command whose arguments are in the environment, where the build's
/// log doesn't show them, failing if it exits with a nonzero code.
fn run_with(agent: &mut AgentConnection, command: &str, env: &[(&str, &str)]) -> Result<()> {
    match agent.exec_direct(command, env, false)? {
        (0, _) => Ok(()),
        (code, _) => bail!("command '{command}' exited with code {code}"),
    }
}

/// Copy the files again that ReactOS damaged while the first stage of setup
/// copied them. It sometimes loses what it writes to the FAT, which leaves a
/// file without the start of its cluster chain: reading it fails from then on,
/// and the installed system doesn't start when it's a file it needs.
fn repair_files(agent: &mut AgentConnection) -> Result<()> {
    for _ in 0..3 {
        // Exits with 0 for some damage too
        let (_, report) = agent.exec_direct("chkdsk C:", &[], true)?;
        let report = String::from_utf8_lossy(&report);
        let damaged = damaged_files(&report)?;
        if damaged.is_empty() {
            return Ok(());
        }
        warn!(
            ?damaged,
            "ReactOS damaged files as it installed them; copying them again"
        );
        let files = damaged
            .iter()
            .map(|path| {
                media_file(path).with_context(|| {
                    format!("ReactOS damaged {path} as it installed it, which can't be repaired; build again")
                })
            })
            .collect::<Result<Vec<_>>>()?;

        // Empties the files, and saves the clusters they lost as new ones
        agent.exec("chkdsk C: /F")?;
        agent.exec(r"del C:\FSCK*.REC")?;
        for file in files {
            let (from, to) = (format!(r"X:\reactos\{file}"), format!(r"C:\ReactOS\{file}"));
            agent.exec(&format!(r#"copy /y "{from}" "{to}""#))?;
            // `copy` exits with 0 even when it fails
            agent.run(&format!(r#"fc /b "{from}" "{to}""#))?;
        }
    }
    bail!("ReactOS keeps damaging the files it installs; build again")
}

/// The files that `chkdsk` found something wrong with, as it names them (e.g.
/// `/ReactOS/Fonts/ARIALI.TTF`), from what it printed.
fn damaged_files(report: &str) -> Result<Vec<&str>> {
    if !report.contains("Chkdsk complete") {
        bail!("chkdsk didn't check the disk ReactOS was installed on: {report}");
    }
    let mut files: Vec<&str> = report
        .lines()
        .map(str::trim_end)
        .filter(|line| line.starts_with('/'))
        .collect();
    files.sort_unstable();
    files.dedup();
    Ok(files)
}

/// The path of an installed file under the ReactOS directory, which is the
/// same on the install media, unless setup made or chose the file itself.
fn media_file(path: &str) -> Option<String> {
    let path = path.to_lowercase();
    let file = path.strip_prefix("/reactos/")?;
    if file == "system32/hal.dll" || file.starts_with("system32/config/") {
        return None;
    }
    Some(file.replace('/', r"\"))
}

/// Open the Run dialog of the desktop on the screen. The desktop takes keys
/// some time after it shows up, and drops the ones before, so try until the
/// dialog is there.
fn open_run_dialog(qemu: &mut QemuProcess) -> Result<()> {
    let wait_timeout = qemu.vnc.wait_timeout;
    qemu.vnc.wait_timeout = Duration::from_secs(20);
    let opened = (0..15).any(|_| {
        qemu.vnc
            .run(vec![key!("super+r"), wait_text_ocr!("Browse")])
            .is_ok()
    });
    qemu.vnc.wait_timeout = wait_timeout;

    qemu.vnc.session.check_aborted()?;
    if !opened {
        bail!("The Run dialog of the ReactOS desktop didn't open");
    }
    Ok(())
}

impl BuildImage for ReactOs {
    fn build(&self, worker: &Builder) -> Result<BuildOutput> {
        let mut qemu = QemuBuilder::new(worker, OsCategory::ReactOs)
            .with_iso(&self.iso())?
            .prepare_agent()?
            .start()?;
        // ReactOS only writes to the serial console what the build tells it to
        qemu.vnc.serial_idle_timeout = None;

        // The install media boots into a live system, which first asks for a
        // language and a keyboard layout, then whether to install or to look
        // around. Its desktop can run the agent, unlike the installer alone.
        #[rustfmt::skip]
        qemu.vnc.run(vec![
            wait_text_ocr!("(?i)keyboard layout"),
            enter!(),
            wait_text_ocr!("(?i)run reactos live"),
            key!("alt+l"),
            wait_text_ocr!("(?i)recycle bin"),
        ])?;
        open_run_dialog(&mut qemu)?;
        #[rustfmt::skip]
        qemu.vnc.run(vec![
            enter!(r"A:\goldboot-agent.cmd"),
            wait_text_serial!(WINDOWS_AGENT_READY),
        ])?;
        let mut agent = qemu.agent()?;

        // The first stage of setup: a wizard that partitions the disk and
        // copies the system onto it
        agent.run(r"start X:\i386\reactos.exe")?;
        #[rustfmt::skip]
        qemu.vnc.run(vec![
            wait_text_ocr!("(?i)welcome to the reactos setup"),
            key!("alt+n"),
            // A new installation is selected
            wait_text_ocr!("(?i)installation type"),
            key!("alt+n"),
            wait_text_ocr!("(?i)display and keyboard"),
            key!("alt+n"),
            // The whole disk becomes one partition, which the wizard then
            // offers to format with FAT
            wait_text_ocr!("(?i)unpartitioned space"),
            key!("alt+n"),
            wait_text_ocr!("(?i)quick format"),
            enter!(),
            // The checkbox that confirms the summary has the focus
            wait_text_ocr!("(?i)installation summary"),
            key!("space"),
            key!("alt+i"),
            // Next to a desktop, the wizard waits to be told to restart
            wait_text_ocr!("(?i)restarting your computer"),
        ])?;

        repair_files(&mut agent)?;
        let existing = agent.download(SETUP_ANSWERS)?;
        let answers = self.setup_answers(&String::from_utf8_lossy(&existing))?;
        agent.upload(answers.as_bytes(), SETUP_ANSWERS)?;
        agent.send_shutdown("shutdown /r /t 0")?;

        // The second stage runs from the disk without asking anything,
        // restarts, and logs on to the installed system
        qemu.vnc.run(vec![wait_text_serial!(WINDOWS_AGENT_READY)])?;
        let mut agent = qemu.agent()?;
        self.create_users(&mut agent)?;

        qemu.vnc.run(vec![screenshot!()])?;
        qemu.shutdown(agent, "shutdown /s /t 0")?;
        Ok(BuildOutput::default())
    }
}

#[derive(Clone, Copy, Serialize, Deserialize, Debug, Default, Display, goldboot_macros::Prompt)]
#[prompt("Choose ReactOS release")]
pub enum ReactOsRelease {
    #[default]
    #[strum(serialize = "0.4.16")]
    V0_4_16,
}

#[derive(Clone, Copy, Serialize, Deserialize, Debug, Default, Display, goldboot_macros::Prompt)]
#[prompt("Choose ReactOS edition")]
pub enum ReactOsEdition {
    /// With the desktop's visual effects
    #[default]
    Workstation,
    Server,
    /// Without the desktop: a command prompt
    ServerCore,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(options: &str) -> ReactOs {
        roniker::ron_options()
            .from_str(&format!(r#"ReactOs(name: "image", {options})"#))
            .unwrap()
    }

    #[test]
    fn answers_replace_those_of_the_install_media() -> Result<()> {
        let os =
            config(r#"hostname: "rosbox", timezone: "eastern standard time", edition: ServerCore"#);
        let existing = "[Data]\r\nSourcePath=\"\\Device\\CdRom0\\\"\r\n\r\n[Unattend]\r\n\
                        UnattendSetupEnabled = no\r\nComputerName=\"MYCOMPUTERNAME\"\r\n";
        let answers = os.setup_answers(existing)?;

        assert!(
            answers.starts_with("[Data]\r\nSourcePath=\"\\Device\\CdRom0\\\"\r\n\r\n[Unattend]")
        );
        assert_eq!(answers.matches("[Unattend]").count(), 1);
        for line in [
            "UnattendSetupEnabled = yes\r\n",
            "ComputerName = \"rosbox\"\r\n",
            "TimeZoneIndex = 35\r\n",
            "InstallationType = 2\r\n",
            "[GuiRunOnce]\r\n\"cmd.exe /c A:\\goldboot-agent.cmd\"\r\n",
        ] {
            assert!(answers.contains(line), "{answers}");
        }
        assert!(!answers.contains("MYCOMPUTERNAME"));
        assert!(!answers.replace("\r\n", "").contains('\n'));
        Ok(())
    }

    #[test]
    fn finds_damaged_files_in_the_report_of_chkdsk() -> Result<()> {
        let report = "\r\nThe type of file system is FAT32 for volume C:\\.\r\n\
            Starting check/repair pass.\r\n\
            /ReactOS/SYSTEM32/DRIVERS/KMIXER.SYS\r\n  Contains a free cluster (59246).\r\n\
            Free cluster summary wrong (899156 vs. really 899174)\r\n\
            Starting verification pass.\r\n\
            /ReactOS/SYSTEM32/DRIVERS/KMIXER.SYS\r\n  Contains a free cluster (59246).\r\n\
            Leaving filesystem unchanged.\r\nChkdsk complete for Volume C.\r\n";
        assert_eq!(
            damaged_files(report)?,
            ["/ReactOS/SYSTEM32/DRIVERS/KMIXER.SYS"]
        );
        assert!(
            damaged_files("0x41: Dirty bit is set.\r\nChkdsk complete for Volume C.\r\n")?
                .is_empty()
        );
        assert!(damaged_files("The volume is in use.\r\n").is_err());
        Ok(())
    }

    #[test]
    fn only_files_copied_as_they_are_come_from_the_media() {
        assert_eq!(
            media_file("/ReactOS/SYSTEM32/DRIVERS/KMIXER.SYS").as_deref(),
            Some(r"system32\drivers\kmixer.sys")
        );
        for path in [
            "/ReactOS/SYSTEM32/HAL.DLL",
            "/ReactOS/SYSTEM32/CONFIG/SYSTEM",
            "/FREELDR.SYS",
        ] {
            assert_eq!(media_file(path), None, "{path}");
        }
    }

    #[test]
    fn utc_is_a_time_zone() {
        assert_eq!(time_zone_index("UTC"), Some(90));
        assert_eq!(time_zone_index("W. Europe Standard Time"), Some(110));
        assert_eq!(time_zone_index("Europe/Berlin"), None);
    }

    #[test]
    fn options_are_validated() {
        for good in [
            "",
            r#"hostname: "a-15-char-name1", timezone: "Tokyo Standard Time""#,
            r#"users: [WindowsUser(username: "alice", password: "14 characters!", administrator: true),
                       WindowsUser(username: "bob", password: "")]"#,
        ] {
            if let Err(e) = config(good).validate() {
                panic!("{good}: {e}");
            }
        }
        for (bad, message) in [
            (r#"hostname: "a-16-char-name12""#, "up to 15 characters"),
            (r#"hostname: "ros.example""#, "without dots"),
            (r#"timezone: "America/New_York""#, "no time zone"),
            (
                r#"users: [WindowsUser(username: "bob", password: "b")]"#,
                "must be an administrator",
            ),
            (
                r#"users: [WindowsUser(username: "Guest", password: "b", administrator: true)]"#,
                "built-in",
            ),
            (
                r#"hostname: "alice", users: [WindowsUser(username: "Alice", password: "a", administrator: true)]"#,
                "same name as the computer",
            ),
            (
                r#"users: [WindowsUser(username: "alice", password: "fifteen chars..", administrator: true)]"#,
                "up to 14 characters",
            ),
            (
                r#"users: [WindowsUser(username: "alice", password: "100%", administrator: true)]"#,
                "without '%'",
            ),
            (
                r#"users: [WindowsUser(username: "alice", password: "a", administrator: true, authorized_keys: ["ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIGbdHnB4dkn5ruS3TMDMrcY9ctFDJtl7+a3TzgTxQsvR"])]"#,
                "no SSH server",
            ),
        ] {
            let e = config(bad).validate().unwrap_err();
            assert!(e.to_string().contains(message), "{bad}: {e}");
        }
    }

    #[test]
    fn every_release_has_media() {
        let iso = ReactOs::default().iso();
        assert!(iso.url.as_str().ends_with("/ReactOS-0.4.16-i386.zip"));
        assert!(iso.checksum.is_some());

        let own = Iso {
            url: "registry:reactos:0.4.16-i386".parse().unwrap(),
            checksum: None,
        };
        let os = ReactOs {
            iso: Some(own.clone()),
            ..Default::default()
        };
        assert_eq!(os.iso().url, own.url);
    }
}
