use crate::builder::prompt::{Prompt, Prompter};
use anyhow::Result;
use serde::{Deserialize, Serialize};
use url::Url;
use validator::Validate;

/// Use an ISO image as a source.
#[derive(Clone, Serialize, Deserialize, Validate, Debug)]
pub struct Iso {
    /// The installation media URL: http, https, file (on the registry host),
    /// or `registry:<name>:<tag>` for an ISO in the registry's library
    pub url: Url,

    /// A hash of the installation media
    pub checksum: Option<String>,
}

impl Prompt for Iso {
    fn prompt(&mut self, prompter: &mut dyn Prompter) -> Result<()> {
        self.url = loop {
            match prompter
                .input(
                    "Enter the ISO URL (or registry:<name>:<tag> for an ISO in the registry)",
                    None,
                    false,
                )?
                .parse()
            {
                Ok(url) => break url,
                Err(e) => prompter.notify(&format!("Invalid URL: {e}")),
            }
        };

        let checksum = prompter.input(
            "Enter the ISO checksum (e.g. sha256:..., leave blank to skip)",
            None,
            true,
        )?;
        self.checksum = if checksum.is_empty() {
            None
        } else {
            Some(checksum)
        };

        self.validate()?;
        Ok(())
    }
}
