use std::fmt::Display;

use crate::builder::prompt::{Prompt, Prompter};
use anyhow::Result;
use serde::{Deserialize, Serialize};
use smart_default::SmartDefault;

/// Sets the root account's password.
#[derive(Clone, Serialize, Deserialize, Debug, SmartDefault)]
#[serde(rename_all = "snake_case")]
pub enum RootPassword {
    /// Simple plaintext password
    #[default]
    Plaintext(#[default("root".to_string())] String),

    /// Take plaintext password from environment variable
    PlaintextEnv(String),
}

impl RootPassword {
    /// Resolve to the plaintext password, reading the environment variable for
    /// the [`RootPassword::PlaintextEnv`] variant.
    pub fn plaintext(&self) -> String {
        match self {
            RootPassword::Plaintext(password) => password.clone(),
            RootPassword::PlaintextEnv(name) => {
                std::env::var(name).expect("environment variable not found")
            }
        }
    }
}

impl Prompt for RootPassword {
    fn prompt(&mut self, prompter: &mut dyn Prompter) -> Result<()> {
        *self = RootPassword::Plaintext(prompter.password("Root password", false)?);
        Ok(())
    }
}

impl Display for RootPassword {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "plain:{}", self.plaintext())
    }
}
