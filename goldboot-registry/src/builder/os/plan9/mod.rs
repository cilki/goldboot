use anyhow::Result;
use serde::{Deserialize, Serialize};
use smart_default::SmartDefault;
use strum::Display;
use validator::{Validate, ValidationError};

use crate::{
    builder::{
        Builder,
        options::{
            hostname::Hostname,
            image_name::ImageName,
            iso::Iso,
            minimum_size::MinimumSize,
            timezone::Timezone,
            vm::{Cpus, Memory},
        },
        qemu::{OsCategory, QemuBuilder},
        vnc::VncCmd,
    },
    enter, screenshot, wait_text_serial,
};

use super::{BuildImage, BuildOutput};

/// Plan 9 from Bell Labs, as its fork 9front continues it: a terminal with a
/// disk, which is what 9front's own installer sets up.
///
/// It starts like any 9front install: it asks what to boot from, suggesting
/// the file system it finds on the disk, then who the user is, suggesting
/// `glenda`, who has no password.
///
/// The file system is hjfs. 9front's others only start when they're told the
/// name of the disk, which depends on the machine: cwfs records the names of
/// its disks, and gefs needs boot arguments that take the place of the
/// suggestion.
///
/// Upstream: https://9front.org
/// Maintainer: cilki
#[goldboot_macros::Os(architectures(Amd64))]
#[derive(Clone, Serialize, Deserialize, Validate, Debug, SmartDefault, goldboot_macros::Prompt)]
#[serde(default)]
#[validate(schema(function = "validate_options"))]
pub struct Plan9 {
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

    pub release: Plan9Release,

    /// The system's name (its `sysname`)
    #[serde(default)]
    pub hostname: Hostname,

    /// System timezone, by its name in `/adm/timezone` (e.g. "US_Eastern",
    /// "CET"). "UTC" is taken for "GMT".
    #[serde(default)]
    pub timezone: Timezone,

    /// Install media: a 9front ISO, or the gzip archive it's published in.
    /// Defaults to that of `release`.
    pub iso: Option<Iso>,
}

/// The time zones in `/adm/timezone` of the install media.
const TIME_ZONES: &[&str] = &[
    "Argentina",
    "Asia_Bahrain",
    "Asia_India",
    "Asia_Jakarta",
    "Asia_Jayapura",
    "Asia_Makassar",
    "Asia_Pontianak",
    "Australia_ACT",
    "Australia_Broken-Hill",
    "Australia_LHI",
    "Australia_NSW",
    "Australia_North",
    "Australia_Queensland",
    "Australia_South",
    "Australia_Sturt",
    "Australia_Tasmania",
    "Australia_Victoria",
    "Australia_West",
    "Australia_Yancowinna",
    "Brazil_Acre",
    "Brazil_DeNoronha",
    "Brazil_East",
    "Brazil_West",
    "CET",
    "Canada_Atlantic",
    "Canada_Central",
    "Canada_East-Saskatchewan",
    "Canada_Eastern",
    "Canada_Mountain",
    "Canada_Newfoundland",
    "Canada_Pacific",
    "Canada_Yukon",
    "Chile_Continental",
    "Chile_EasterIsland",
    "Cuba",
    "EET",
    "Egypt",
    "GB-Eire",
    "GMT",
    "HST",
    "Hongkong",
    "Iceland",
    "Iran",
    "Israel",
    "Jamaica",
    "Japan",
    "Libya",
    "Mexico_BajaNorte",
    "Mexico_BajaSur",
    "Mexico_General",
    "NZ",
    "NZ_CHAT",
    "Navajo",
    "PRC",
    "Poland",
    "ROC",
    "ROK",
    "Singapore",
    "Turkey",
    "US_Alaska",
    "US_Arizona",
    "US_Central",
    "US_East-Indiana",
    "US_Eastern",
    "US_Hawaii",
    "US_Michigan",
    "US_Mountain",
    "US_Pacific",
    "US_Yukon",
    "Uruguay",
    "W-SU",
    "WET",
];

/// Plan 9's name for a time zone, if it has it.
fn time_zone(name: &str) -> Option<&'static str> {
    let name = match name {
        "UTC" => "GMT",
        name => name,
    };
    TIME_ZONES.iter().find(|zone| **zone == name).copied()
}

fn validate_options(os: &Plan9) -> std::result::Result<(), ValidationError> {
    let error = |message: String| Err(ValidationError::new("plan9").with_message(message.into()));

    // The name goes in the network database, where a dot starts a domain
    if os.hostname.0.contains('.') {
        return error(format!(
            "hostname: '{}' can't name a Plan 9 system: it's the name alone, without dots",
            os.hostname.0
        ));
    }
    if time_zone(&os.timezone.0).is_none() {
        return error(format!(
            "timezone: Plan 9 has no time zone '{}'; it has its own names, e.g. \"GMT\", \"CET\" \
             or \"US_Eastern\"",
            os.timezone.0
        ));
    }
    Ok(())
}

/// The build VM's disk, which is on virtio.
const DISK: &str = "sdF0";

/// What the installer says once everything is on the disk. The build types
/// it in two parts, so what it types isn't taken for it.
const INSTALLED: &str = "goldboot: plan9 installed";

/// Wait for one of the installer's questions on the serial console, then
/// answer it. An empty answer takes what the installer suggests.
fn answer(question: &str, answer: &str) -> [VncCmd; 2] {
    [wait_text_serial!(regex::escape(question)), enter!(answer)]
}

/// Start one of the installer's tasks when it comes up as the next one.
fn task(name: &str) -> [VncCmd; 2] {
    answer(&format!("Task to do [{name}]:"), "")
}

impl Plan9 {
    /// The install media: the configured ISO, or else the release's.
    fn iso(&self) -> Iso {
        if let Some(iso) = &self.iso {
            return iso.clone();
        }
        let (release, sha256) = match self.release {
            Plan9Release::V11952 => (
                "11952",
                "59ba79f1304f02c1aae573b337fa2569fc78027ce8e4c2056c4117e971025b91",
            ),
        };
        Iso::with_sha256(
            &format!("http://9front.org/iso/9front-{release}.amd64.iso.gz"),
            sha256,
        )
        .expect("the release's URL is valid")
    }

    /// The installed system's `plan9.ini`, as a command for the shell of the
    /// install media that writes it to the boot partition. The installer's
    /// own has the settings the install media was started with, which are
    /// the build's, and the build VM's name for the disk to boot from.
    /// Without that, a system suggests the file system it finds.
    fn write_plan9_ini(&self) -> String {
        let settings = [
            "bootfile=9pc64",
            "mouseport=ps2",
            "monitor=vesa",
            "vgasize=1024x768x16",
        ]
        .map(|setting| format!("echo '{setting}'"))
        .join("; ");
        // `^` joins the two parts
        let (start, end) = INSTALLED.split_at(INSTALLED.len() - 5);
        format!(
            "mount -c /srv/dos /n/9fat /dev/{DISK}/esp && {{{settings}}} >/n/9fat/plan9.ini && \
             unmount /n/9fat && echo {start}^{end}"
        )
    }

    /// What the installer asks, and what it's told.
    fn install(&self) -> Vec<VncCmd> {
        let time_zone = time_zone(&self.timezone.0).unwrap_or("GMT");

        [
            task("configfs"),
            answer("File system (", "hjfs"),
            task("partdisk"),
            answer("Disk to partition (", DISK),
            answer("Install mbr or gpt (", "gpt"),
            // The partition editors suggest a layout that takes the whole
            // disk, which only has to be written
            answer(">>> ", "w"),
            answer(">>> ", "q"),
            task("prepdisk"),
            answer("Plan 9 partition to subdivide (", ""),
            // Firmware finds the boot loader on any machine there
            answer("Use esp as 9fat?", "yes"),
            answer(">>> ", "w"),
            answer(">>> ", "q"),
            task("mountfs"),
            answer("Hjfs partition (", ""),
            // Only for the install: what it suggests goes by the build VM's
            // memory, and isn't kept
            answer("Size of RAM filesystem cache", ""),
            answer("Ream the filesystem?", "yes"),
            task("confignet"),
            answer("Configuration method (", "automatic"),
            task("mountdist"),
            // The install media is what's running
            answer("Distribution disk (", "/"),
            answer("Location of archives [", ""),
            task("copydist"),
            task("ndbsetup"),
            answer("sysname [", &self.hostname.0),
            task("tzsetup"),
            answer("Time Zone (", time_zone),
            task("bootsetup"),
            answer("Plan 9 FAT partition (", ""),
            // The last task restarts the system. A shell comes first
            answer("Task to do [finish]:", "!rc"),
            answer("term% ", &self.write_plan9_ini()),
        ]
        .into_iter()
        .flatten()
        .collect()
    }
}

impl BuildImage for Plan9 {
    fn build(&self, worker: &Builder) -> Result<BuildOutput> {
        let mut qemu = QemuBuilder::new(worker, OsCategory::Linux)
            .with_iso(&self.iso())?
            .start()?;

        #[rustfmt::skip]
        qemu.vnc.run(vec![
            // The boot loader goes on by itself a second after it has read
            // the settings of the install media, unless a key is pressed.
            // Then it takes more settings: the serial port as the console,
            // which the system asks its questions on
            wait_text_serial!("BdsDxe: starting"),
            enter!(),
            enter!(),
            enter!(),
            enter!("console=0"),
            enter!("boot"),
            wait_text_serial!(r"bootargs is .*\] "),
            enter!(),
            wait_text_serial!(r"user\[glenda\]:"),
            enter!(),
            // Without a window system, the shell is on the console too
            wait_text_serial!("vgasize is "),
            enter!("text"),
            wait_text_serial!("mouseport is "),
            enter!(),
            wait_text_serial!("term% "),
            enter!("inst/start"),
        ])?;

        // Copying the distribution prints nothing until it's done, which can
        // take well over the default idle limit when the CPU is emulated
        qemu.vnc.serial_idle_timeout = None;
        qemu.vnc.run(self.install())?;

        #[rustfmt::skip]
        qemu.vnc.run(vec![
            wait_text_serial!(INSTALLED),
            screenshot!(),
            // Stops the file system, then turns the machine off
            enter!("fshalt"),
        ])?;
        qemu.shutdown_wait()?;
        Ok(BuildOutput::default())
    }
}

#[derive(Clone, Copy, Serialize, Deserialize, Debug, Default, Display, goldboot_macros::Prompt)]
#[prompt("Choose 9front release")]
pub enum Plan9Release {
    #[default]
    #[strum(serialize = "11952")]
    V11952,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(options: &str) -> Plan9 {
        roniker::ron_options()
            .from_str(&format!(r#"Plan9(name: "image", {options})"#))
            .unwrap()
    }

    #[test]
    fn options_are_validated() {
        for good in ["", r#"hostname: "cirno", timezone: "US_Eastern""#] {
            if let Err(e) = config(good).validate() {
                panic!("{good}: {e}");
            }
        }
        for (bad, message) in [
            (r#"hostname: "cirno.9front""#, "without dots"),
            (r#"timezone: "America/New_York""#, "no time zone"),
        ] {
            let e = config(bad).validate().unwrap_err();
            assert!(e.to_string().contains(message), "{bad}: {e}");
        }
    }

    #[test]
    fn utc_is_a_time_zone() {
        assert_eq!(time_zone("UTC"), Some("GMT"));
        assert_eq!(time_zone("CET"), Some("CET"));
        assert_eq!(time_zone("cet"), None);
    }

    /// The command that reports the install can't be taken for the report.
    #[test]
    fn typed_command_does_not_announce_the_install() {
        let command = config("").write_plan9_ini();
        assert!(!command.contains(INSTALLED));
        assert!(command.ends_with("echo goldboot: plan9 inst^alled"));
        assert!(command.contains("echo 'vgasize=1024x768x16'"));
        assert!(!command.contains("console"));
    }

    #[test]
    fn installer_is_told_the_options() {
        let os = config(r#"hostname: "cirno", timezone: "UTC""#);
        let typed = format!("{:?}", os.install());
        for answer in ["hjfs", "cirno", "GMT"] {
            assert!(typed.contains(answer), "{answer}: {typed}");
        }
    }

    #[test]
    fn every_release_has_media() {
        let iso = Plan9::default().iso();
        assert!(iso.url.as_str().ends_with("/9front-11952.amd64.iso.gz"));
        assert!(iso.checksum.is_some());
    }
}
