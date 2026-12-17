use crate::builder::options::vm::{Cpus, Memory};
use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};
use smart_default::SmartDefault;
use strum::{Display, EnumIter, IntoEnumIterator};
use tracing::warn;
use validator::Validate;

use crate::{
    builder::{
        Builder,
        options::{
            hostname::Hostname, image_name::ImageName, iso::Iso, minimum_size::MinimumSize,
            packages::Packages, unix_users::UnixUsers,
        },
        qemu::{GuestConnection, OsCategory, QemuBuilder},
    },
    enter, key, wait_text_ocr,
};

use super::{BuildImage, BuildOutput};
use crate::builder::prompt::{Prompt, Prompter, select_from};

/// Produces [Tiny Core Linux](http://www.tinycorelinux.net) images: a frugal
/// install, which loads the system into RAM at every boot along with the
/// extensions in its `tce` directory.
///
/// Both editions install from the TinyCorePure64 ISO, the only one that boots
/// on UEFI firmware. The `CorePure64` edition leaves out its X/GUI extensions.
#[goldboot_macros::Os(architectures(Amd64))]
#[derive(Clone, Serialize, Deserialize, Validate, Debug, SmartDefault, goldboot_macros::Prompt)]
#[serde(default)]
pub struct TinyCore {
    /// Name of the image this element is built into. Elements that share a
    /// name become one multiboot image.
    pub name: ImageName,

    #[default(MinimumSize("2G".to_string()))]
    pub minimum_size: MinimumSize,

    /// Virtual CPUs of the VM that builds the image
    #[serde(default)]
    pub cpus: Cpus,

    /// Memory of the VM that builds the image
    #[serde(default)]
    pub memory: Memory,

    pub edition: TinyCoreEdition,
    pub release: TinyCoreRelease,
    #[serde(default)]
    pub hostname: Hostname,

    /// User accounts: `root`, whose password is set, and any others to create
    #[serde(default)]
    #[validate(nested)]
    #[default(UnixUsers::with_root("root"))]
    pub users: UnixUsers,

    /// Packages (tce extensions) to install
    pub packages: Option<Packages>,

    /// Install media: a TinyCorePure64 ISO. Defaults to the one of `release`.
    pub iso: Option<Iso>,
}

/// The ISO of the default release.
fn default_iso() -> Iso {
    Iso {
        url: "http://www.tinycorelinux.net/17.x/x86_64/release/TinyCorePure64-17.1.iso"
            .parse()
            .unwrap(),
        checksum: Some(
            "sha256:5efd0a01e7014e4986738ea4e73348e3f5a71848079dbdad1c9b95c1ac3a3114".to_string(),
        ),
    }
}

impl TinyCore {
    /// The install media: the configured ISO, or else the release's.
    fn iso(&self) -> Result<Iso> {
        let version = match (&self.iso, self.release) {
            (Some(iso), _) => return Ok(iso.clone()),
            (None, TinyCoreRelease::V17_1) => return Ok(default_iso()),
            (None, TinyCoreRelease::V17_0) => "17.0",
        };
        // Superseded releases move to the archive, which only has MD5 sums
        warn!(
            version,
            "Tiny Core publishes no SHA checksum for this release's ISO"
        );
        Ok(Iso {
            url: format!(
                "http://www.tinycorelinux.net/17.x/x86_64/archive/{version}/TinyCorePure64-{version}.iso"
            )
            .parse()?,
            checksum: None,
        })
    }
}

impl BuildImage for TinyCore {
    fn build(&self, worker: &Builder) -> Result<BuildOutput> {
        let mut qemu = QemuBuilder::new(worker, OsCategory::Linux)
            .with_iso(&self.iso()?)?
            .prepare_agent()?
            .start()?;

        #[rustfmt::skip]
        qemu.vnc.run(vec![
            // The ISO's GRUB menu (tc, tcw, core, corew) waits for a choice.
            // The install needs no GUI, so boot the command line one. OCR
            // misreads the entries, but not the help below them
            wait_text_ocr!("highlighted"),
            key!("down"),
            key!("down"),
            enter!(),
            // The live system logs in as tc
            wait_text_ocr!("tc.box"),
            enter!("sudo -s"),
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
        let gui = match self.edition {
            TinyCoreEdition::CorePure64 => "0",
            TinyCoreEdition::TinyCorePure64 => "1",
        };
        let code = agent.upload_exec(
            include_bytes!("install.sh"),
            vec![
                ("GB_HOSTNAME", &self.hostname.0),
                ("GB_ROOT_PASSWORD", self.users.root_password()),
                ("GB_GUI", gui),
                ("GB_PACKAGES", &packages),
                ("GB_USERS", &users.join("\n")),
            ],
        )?;
        if code != 0 {
            bail!("Installation failed (exit code {code})");
        }

        // The install ran from the live system, whose free space isn't the
        // image's
        qemu.shutdown_live(agent, "poweroff")?;
        Ok(BuildOutput::default())
    }
}

#[derive(Clone, Copy, Serialize, Deserialize, Debug, EnumIter, Display, Default)]
pub enum TinyCoreEdition {
    /// Command line only
    #[default]
    CorePure64,
    /// With the FLTK/FLWM desktop
    TinyCorePure64,
}

impl Prompt for TinyCoreEdition {
    fn prompt(&mut self, prompter: &mut dyn Prompter) -> Result<()> {
        let items: Vec<TinyCoreEdition> = TinyCoreEdition::iter().collect();
        *self = select_from(prompter, "Choose an edition", &items, 0)?;
        Ok(())
    }
}

#[derive(Clone, Copy, Serialize, Deserialize, Debug, EnumIter, Default)]
pub enum TinyCoreRelease {
    #[default]
    #[serde(rename = "17.1")]
    V17_1,
    #[serde(rename = "17.0")]
    V17_0,
}

impl Prompt for TinyCoreRelease {}
