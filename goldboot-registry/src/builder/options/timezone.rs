use crate::builder::prompt::{Prompt, Prompter};
use anyhow::Result;
use serde::{Deserialize, Serialize};
use smart_default::SmartDefault;

/// System timezone in tz database format (e.g. "UTC", "America/New_York").
#[derive(Clone, Serialize, Deserialize, Debug, SmartDefault)]
pub struct Timezone(#[default("UTC".to_string())] pub String);

impl Prompt for Timezone {
    fn prompt(&mut self, prompter: &mut dyn Prompter) -> Result<()> {
        self.0 = prompter.input("Timezone", Some(&self.0), false)?;

        Ok(())
    }
}
