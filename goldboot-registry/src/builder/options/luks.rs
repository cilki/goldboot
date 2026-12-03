use crate::builder::prompt::{Prompt, Prompter};
use anyhow::Result;
use serde::{Deserialize, Serialize};
use smart_default::SmartDefault;
use validator::Validate;

/// Configures a LUKS encrypted root filesystem.
#[derive(Clone, Serialize, Deserialize, Validate, Debug, SmartDefault)]
pub struct Luks {
    /// The LUKS passphrase
    pub passphrase: String,

    /// Whether the LUKS passphrase will be enrolled in a TPM
    pub tpm: bool,
}

impl Prompt for Luks {
    fn prompt(&mut self, prompter: &mut dyn Prompter) -> Result<()> {
        self.passphrase = prompter.password("LUKS passphrase", false)?;

        self.validate()?;
        Ok(())
    }
}
