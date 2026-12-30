use anyhow::{Context, Result};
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
            locale::Locale,
            minimum_size::MinimumSize,
            ntp::Ntp,
            packages::Packages,
            timezone::Timezone,
            unix_users::UnixUsers,
            vm::{Cpus, Memory},
        },
        qemu::{OsCategory, QemuBuilder},
        sources::http_get,
    },
    wait_text_ocr,
};

use super::{BuildImage, BuildOutput, install_from_live_system};

/// Gentoo is a rolling distribution whose packages are built from source with
/// Portage. The image is installed from Gentoo's own builds of them: a stage 3
/// archive, its distribution kernel, and the packages of its binary host.
///
/// Upstream: https://www.gentoo.org
/// Maintainer: cilki
#[goldboot_macros::Os(architectures(Amd64))]
#[derive(Clone, Serialize, Deserialize, Validate, Debug, SmartDefault, goldboot_macros::Prompt)]
#[serde(default)]
pub struct Gentoo {
    /// Name of the image this element is built into. Elements that share a
    /// name become one multiboot image.
    pub name: ImageName,

    /// At least 10G, because Portage unpacks and builds packages on the disk
    #[validate(custom(function = "has_room_for_portage"))]
    pub minimum_size: MinimumSize,

    /// Virtual CPUs of the VM that builds the image
    #[serde(default)]
    pub cpus: Cpus,

    /// Memory of the VM that builds the image
    #[serde(default)]
    pub memory: Memory,

    /// The init system of the installed system
    pub init: GentooInit,

    #[serde(default)]
    pub hostname: Hostname,

    /// User accounts: `root`, whose password is set, and any others to
    /// create. The ones with `sudo` join the `wheel` group.
    #[serde(default)]
    #[validate(nested)]
    #[default(UnixUsers::with_root("root"))]
    pub users: UnixUsers,

    /// Packages to install, as `emerge` takes them (e.g. `app-misc/tmux`).
    /// The ones that Gentoo's binary host doesn't have are built from source.
    pub packages: Option<Packages>,

    /// System timezone
    #[serde(default)]
    pub timezone: Timezone,

    /// Locale and keyboard settings
    #[serde(default)]
    pub locale: Locale,

    /// Enable NTP time synchronization
    #[serde(default)]
    pub ntp: Ntp,

    /// Install media: a minimal installation CD. Defaults to the latest one.
    pub iso: Option<Iso>,
}

/// The kernel's package alone takes 3 GiB while it's installed, next to a system
/// of 4 GiB. Without the room, a build only fails once it gets there.
fn has_room_for_portage(size: &MinimumSize) -> Result<(), ValidationError> {
    if u64::from(size.clone()) < 10_000_000_000 {
        return Err(ValidationError::new("size")
            .with_message("installing Gentoo takes a disk of at least 10G".into()));
    }
    Ok(())
}

/// Where Gentoo publishes its weekly builds
const AUTOBUILDS: &str = "https://distfiles.gentoo.org/releases/amd64/autobuilds";

/// The path of the newest build that an autobuilds `latest-*.txt` names. The
/// file is signed, and lists each build as `<path> <size>`.
fn latest_build(list: &str) -> Option<&str> {
    list.lines().find_map(|line| {
        let (path, size) = line.split_once(' ')?;
        (path.contains('/') && size.parse::<u64>().is_ok()).then_some(path)
    })
}

impl Gentoo {
    /// The install media: the configured ISO, or else the latest minimal
    /// installation CD, which is looked up because Gentoo makes one every
    /// week and only keeps the last few.
    fn iso(&self) -> Result<Iso> {
        if let Some(iso) = &self.iso {
            return Ok(iso.clone());
        }
        let list_url = format!("{AUTOBUILDS}/latest-install-amd64-minimal.txt");
        let list = http_get(&list_url)?.text()?;
        let path = latest_build(&list).with_context(|| format!("No build in {list_url}"))?;
        let url = format!("{AUTOBUILDS}/{path}");
        Iso::listed_in(&url, &format!("{url}.sha256"))
    }
}

impl BuildImage for Gentoo {
    fn build(&self, worker: &Builder) -> Result<BuildOutput> {
        let mut qemu = QemuBuilder::new(worker, OsCategory::Linux)
            .with_iso(&self.iso()?)?
            // The ISO's GRUB sets a video mode on QEMU's standard VGA card
            // that it doesn't tell the kernel about, which garbles the screen
            .vga("virtio")
            .prepare_agent()?
            .start()?;

        #[rustfmt::skip]
        qemu.vnc.run(vec![
            // The boot menu goes on by itself, and the live system logs in
            // as root. Its greeting ends right above the shell's prompt.
            wait_text_ocr!("using Gentoo"),
        ])?;
        install_from_live_system(
            qemu,
            concat!(include_str!("../live.sh"), include_str!("install.sh")),
            &self.hostname,
            &self.users,
            self.packages.as_ref().map_or(&[], |p| &p.0),
            Some((&self.locale, &self.timezone, &self.ntp)),
            &[("GB_INIT", &self.init.to_string())],
        )
    }
}

#[derive(Clone, Copy, Serialize, Deserialize, Debug, Default, Display, goldboot_macros::Prompt)]
#[prompt("Choose Gentoo init system")]
pub enum GentooInit {
    #[default]
    #[strum(serialize = "openrc")]
    OpenRc,
    #[strum(serialize = "systemd")]
    Systemd,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::builder::os::OsTrait;

    #[test]
    fn disks_without_room_for_portage_are_refused() {
        let validate = |size: &str| {
            let os = Gentoo {
                minimum_size: MinimumSize(size.to_string()),
                ..Default::default()
            };
            os.os_validate()
        };
        validate("10G").unwrap();
        Gentoo::default().os_validate().unwrap();
        let e = validate("8G").unwrap_err();
        assert!(e.to_string().contains("at least 10G"), "{e:#}");
        assert!(validate("5 bananas").is_err());
    }

    #[test]
    fn latest_build_is_read_from_the_signed_list() {
        let list = "\
-----BEGIN PGP SIGNED MESSAGE-----
Hash: SHA256

# Latest as of Tue, 29 Dec 2026 01:00:00 +0000
# ts=1798506000
20261227T170109Z/install-amd64-minimal-20261227T170109Z.iso 1054820352
-----BEGIN PGP SIGNATURE-----

iQFPBAEBCAA5FiEEU05CCatJ7uHBnZYWLERpXbn2BD0FAmszBlAbFIAAAAAABAAO
-----END PGP SIGNATURE-----
";
        assert_eq!(
            latest_build(list),
            Some("20261227T170109Z/install-amd64-minimal-20261227T170109Z.iso")
        );
        assert_eq!(latest_build("# Latest as of never\n"), None);
    }
}
