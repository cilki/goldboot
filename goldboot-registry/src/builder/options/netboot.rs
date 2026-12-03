use crate::builder::prompt::{Prompt, Prompter};
use anyhow::Result;
use serde::{Deserialize, Serialize};
use smart_default::SmartDefault;

/// Whether to capture a netboot payload (kernel, initrd, and kernel command
/// line) from the installed system and embed it in the image so the registry
/// can serve it over PXE. Requires an unencrypted image.
#[derive(Clone, Serialize, Deserialize, Debug, SmartDefault)]
pub struct Netboot(pub bool);

impl Prompt for Netboot {
    fn prompt(&mut self, prompter: &mut dyn Prompter) -> Result<()> {
        self.0 = prompter.confirm("Capture a netboot payload for PXE booting?", self.0)?;

        Ok(())
    }
}
