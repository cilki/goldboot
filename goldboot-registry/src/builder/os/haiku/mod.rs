use anyhow::Result;
use serde::{Deserialize, Serialize};
use smart_default::SmartDefault;
use strum::Display;
use validator::Validate;

use crate::{
    builder::{
        Builder,
        http::HttpServer,
        options::{
            hostname::Hostname,
            image_name::ImageName,
            iso::Iso,
            minimum_size::MinimumSize,
            vm::{Cpus, Memory},
        },
        qemu::{OsCategory, QemuBuilder},
        vnc::VncCmd,
    },
    enter, key, screenshot, wait, wait_text_ocr, wait_text_serial,
};

use super::{BuildImage, BuildOutput};

/// Haiku is an open-source operating system that continues BeOS. An image is
/// what Haiku's Installer makes of the install media: the system with its
/// one user, who has no password.
///
/// Upstream: https://www.haiku-os.org
/// Maintainer: cilki
#[goldboot_macros::Os(architectures(Amd64))]
#[derive(Clone, Serialize, Deserialize, Validate, Debug, SmartDefault, goldboot_macros::Prompt)]
#[serde(default)]
pub struct Haiku {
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

    pub release: HaikuRelease,

    #[serde(default)]
    pub hostname: Hostname,

    /// Install media: an `anyboot` ISO. Defaults to that of `release`.
    pub iso: Option<Iso>,
}

impl Haiku {
    /// The install media: the configured ISO, or else the release's.
    fn iso(&self) -> Iso {
        if let Some(iso) = &self.iso {
            return iso.clone();
        }
        let (release, sha256) = match self.release {
            HaikuRelease::R1Beta6 => (
                "r1beta6",
                "bb7743474fd175aea511be1799764ba054465285bbdf54c4722ca61d1fb4f5c9",
            ),
        };
        Iso::with_sha256(
            &format!("https://mirrors.rit.edu/haiku/{release}/haiku-{release}-x86_64-anyboot.iso"),
            sha256,
        )
        .expect("the release's URL is valid")
    }
}

/// What `install.sh` says once the disk has a partition table, before it
/// restarts the live system to have it read.
const PARTITIONED: &str = "goldboot: haiku partitioned";

/// What `install.sh` says once the system is on the disk.
const INSTALLED: &str = "goldboot: haiku installed";

/// Get from the start of the install media to a shell in its live system.
fn open_terminal() -> Vec<VncCmd> {
    #[rustfmt::skip]
    let steps = vec![
        // The install media asks whether to install or to try Haiku out,
        // which is selected. It takes keys a little after it shows
        wait_text_ocr!("Try Haiku"),
        wait!(5),
        enter!(),
        // The Deskbar lists the Tracker once both are up, some time after the
        // first icons are on the desktop. Until then, keys go to the icons
        wait_text_ocr!("Tracker"),
        // The desktop has no shortcut for a terminal. It's in the Deskbar's
        // menu: the tenth entry is the applications, and the terminal is
        // the fourth from the end of those
        key!("menu"),
        wait_text_ocr!("Applications"),
        key!("down"), key!("down"), key!("down"), key!("down"), key!("down"),
        key!("down"), key!("down"), key!("down"), key!("down"), key!("down"),
        key!("right"),
        wait_text_ocr!("WebPositive|WonderBrush"),
        key!("up"), key!("up"), key!("up"), key!("up"),
        enter!(),
        wait_text_ocr!("Welcome to the Haiku shell"),
    ];
    steps
}

impl BuildImage for Haiku {
    fn build(&self, worker: &Builder) -> Result<BuildOutput> {
        let http = HttpServer::serve([("install.sh", include_bytes!("install.sh").to_vec())])?;
        let mut qemu = QemuBuilder::new(worker, OsCategory::Linux)
            .with_iso(&self.iso())?
            .start()?;

        // The script runs in the live system, with its output on the serial
        // port
        let install = format!(
            "curl -sf http://{}:{}/install.sh | GB_HOSTNAME={} sh >/dev/ports/pc_serial0 2>&1",
            HttpServer::ADDRESS,
            http.port,
            self.hostname.0
        );

        // Its first run partitions the disk and restarts the live system
        qemu.vnc.run(open_terminal())?;
        #[rustfmt::skip]
        qemu.vnc.run(vec![
            enter!(install),
            wait_text_serial!(PARTITIONED),
        ])?;

        qemu.vnc.run(open_terminal())?;
        #[rustfmt::skip]
        qemu.vnc.run(vec![
            enter!(install),
            wait_text_serial!(INSTALLED),
            screenshot!(),
            enter!("shutdown"),
        ])?;
        qemu.shutdown_wait()?;
        Ok(BuildOutput::default())
    }
}

#[derive(Clone, Copy, Serialize, Deserialize, Debug, Default, Display, goldboot_macros::Prompt)]
#[prompt("Choose Haiku release")]
pub enum HaikuRelease {
    #[default]
    #[strum(serialize = "R1/beta6")]
    R1Beta6,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_release_has_media() {
        let iso = Haiku::default().iso();
        assert!(
            iso.url
                .as_str()
                .ends_with("/r1beta6/haiku-r1beta6-x86_64-anyboot.iso")
        );
        assert!(iso.checksum.is_some());
    }

    /// The build goes by what the script says on the serial port.
    #[test]
    fn script_announces_its_progress() {
        let script = include_str!("install.sh");
        for marker in [PARTITIONED, INSTALLED] {
            assert!(script.contains(&format!("echo \"{marker}\"")), "{marker}");
        }
    }
}
