use crate::builder::prompt::{Prompt, Prompter};
use anyhow::Result;
use serde::{Deserialize, Serialize};
use smart_default::SmartDefault;

/// A product key used to activate the OS (e.g. a Windows product key).
#[derive(Clone, Serialize, Deserialize, Debug, SmartDefault)]
pub struct ProductKey(pub String);

impl Prompt for ProductKey {
    fn prompt(&mut self, prompter: &mut dyn Prompter) -> Result<()> {
        self.0 = prompter.input("Product key", None, true)?;

        Ok(())
    }
}
