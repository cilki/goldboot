use crate::builder::options::vm::{Cpus, Memory};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use smart_default::SmartDefault;
use validator::Validate;

use crate::{
    builder::{
        Builder,
        options::{
            hostname::Hostname, image_name::ImageName, iso::Iso, minimum_size::MinimumSize,
            pacman::Pacman, unix_users::UnixUsers,
        },
        qemu::{GuestConnection, OsCategory, QemuBuilder},
    },
    enter, key, wait, wait_text_ocr,
};

use super::{BuildImage, BuildOutput};

fn default_iso() -> Iso {
    Iso {
        url: "https://steamdeck-images.steamos.cloud/recovery/steamdeck-oobe-repair-20260707.10-3.8.14.img.bz2"
            .parse()
            .unwrap(),
        // Valve publishes no checksums, so this is of the file as downloaded
        checksum: Some(
            "sha256:4254ee02ec34ae8add9aceef1881a2ce675a9d0176171df92e0eaa1bf014c594".to_string(),
        ),
    }
}

/// SteamOS is Valve's Arch-based Linux distribution for gaming. The same image
/// is for the Steam Deck, the Steam Machine, and other PCs with AMD graphics.
///
/// Its interface needs a GPU with Vulkan, so the screen of a test VM stays
/// black even though the system is running.
///
/// Upstream: https://store.steampowered.com/steamos
/// Maintainer: cilki
#[goldboot_macros::Os(architectures(Amd64))]
#[derive(Clone, Serialize, Deserialize, Validate, Debug, SmartDefault, goldboot_macros::Prompt)]
#[serde(default)]
pub struct SteamOs {
    /// Name of the image this element is built into. Elements that share a
    /// name become one multiboot image.
    pub name: ImageName,

    /// The system takes 11G, which leaves the rest for `/home`
    pub minimum_size: MinimumSize,

    /// Virtual CPUs of the VM that builds the image
    #[serde(default)]
    pub cpus: Cpus,

    /// Memory of the VM that builds the image
    #[serde(default)]
    pub memory: Memory,

    #[serde(default)]
    pub hostname: Hostname,

    /// User accounts: `root`, whose password is set, and any others to create.
    /// SteamOS already has the `deck` account its desktop runs as, so listing
    /// it only sets its password.
    #[serde(default)]
    #[validate(nested)]
    #[default(UnixUsers::with_root("root"))]
    pub users: UnixUsers,

    /// Packages to install with pacman. A SteamOS update replaces the whole
    /// system, so it removes them, and there's only about 800M for them.
    // Not None, which `goldboot init` wouldn't ask about
    #[validate(nested)]
    #[default(Some(Pacman::default()))]
    pub packages: Option<Pacman>,

    /// Install media: a SteamOS recovery image, which can be compressed with
    /// bzip2
    #[serde(default = "default_iso")]
    #[default(_code = "default_iso()")]
    pub iso: Iso,
}

impl BuildImage for SteamOs {
    fn build(&self, worker: &Builder) -> Result<BuildOutput> {
        let mut qemu = QemuBuilder::new(worker, OsCategory::Linux)
            .with_disk_image(&self.iso)?
            .prepare_agent()?
            .start()?;

        #[rustfmt::skip]
        qemu.vnc.run(vec![
            wait!(90),
            // The kernel only puts text consoles on tty4 to tty6
            key!("ctrl+alt+f4"),
            wait_text_ocr!("login:"),
            // Neither the login nor sudo asks for deck's empty password
            enter!("deck"),
            wait!(5),
            enter!("sudo -i"),
            wait!(5),
        ])?;
        qemu.start_agent()?;
        let mut agent = qemu.agent()?;

        let users: Vec<String> = self
            .users
            .others()
            .map(|u| {
                format!(
                    "{}:{}:{}",
                    u.username,
                    u.password.expose(),
                    u8::from(u.sudo)
                )
            })
            .collect();
        let packages = self
            .packages
            .as_ref()
            .map(|p| p.0.join(" "))
            .unwrap_or_default();
        agent
            .upload_run(
                include_bytes!("install.sh"),
                vec![
                    ("GB_HOSTNAME", &self.hostname.0),
                    ("GB_ROOT_PASSWORD", self.users.root_password()),
                    ("GB_USERS", &users.join("\n")),
                    ("GB_PACKAGES", &packages),
                ],
            )
            .context("Installation failed")?;

        // The install ran from the recovery system, whose free space isn't
        // the image's
        qemu.shutdown_live(agent, "poweroff")?;
        Ok(BuildOutput::default())
    }
}
