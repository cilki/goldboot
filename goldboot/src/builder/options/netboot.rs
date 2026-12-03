use crate::{builder::Builder, cli::prompt::Prompt};
use anyhow::Result;
use serde::{Deserialize, Serialize};
use smart_default::SmartDefault;

/// Whether to capture a netboot payload (kernel, initrd, and kernel command
/// line) from the installed system and embed it in the image so the registry
/// can serve it over PXE. Requires an unencrypted image.
#[derive(Clone, Serialize, Deserialize, Debug, SmartDefault)]
pub struct Netboot(pub bool);

impl Prompt for Netboot {
    fn prompt(&mut self, _: &Builder) -> Result<()> {
        use dialoguer::Confirm;
        let theme = crate::cli::cmd::init::theme();

        self.0 = Confirm::with_theme(&theme)
            .with_prompt("Capture a netboot payload for PXE booting?")
            .default(self.0)
            .interact()?;

        Ok(())
    }
}
