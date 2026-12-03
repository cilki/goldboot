use crate::builder::prompt::{Prompt, Prompter};
use anyhow::Result;
use serde::{Deserialize, Serialize};
use smart_default::SmartDefault;

/// Whether to enable NTP time synchronization.
#[derive(Clone, Serialize, Deserialize, Debug, SmartDefault)]
pub struct Ntp(#[default(true)] pub bool);

impl Prompt for Ntp {
    fn prompt(&mut self, prompter: &mut dyn Prompter) -> Result<()> {
        self.0 = prompter.confirm("Enable NTP time synchronization?", self.0)?;

        Ok(())
    }
}
