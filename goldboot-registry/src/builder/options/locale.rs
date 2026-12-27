use crate::builder::prompt::{Prompt, Prompter};
use anyhow::Result;
use serde::{Deserialize, Serialize};
use smart_default::SmartDefault;
use validator::Validate;

/// Locale and keyboard settings. The ones that are left out take their
/// default.
#[derive(Clone, Serialize, Deserialize, Validate, Debug, SmartDefault)]
#[serde(default)]
pub struct Locale {
    /// Keyboard layout (e.g. "us", "de")
    #[default("us".to_string())]
    pub keyboard: String,
    /// System language (e.g. "en_US")
    #[default("en_US".to_string())]
    pub language: String,
    /// System encoding (e.g. "UTF-8")
    #[default("UTF-8".to_string())]
    pub encoding: String,
}

impl Prompt for Locale {
    fn prompt(&mut self, prompter: &mut dyn Prompter) -> Result<()> {
        self.keyboard = prompter.input("Keyboard layout", Some(&self.keyboard), false)?;
        self.language = prompter.input("System language", Some(&self.language), false)?;
        self.encoding = prompter.input("System encoding", Some(&self.encoding), false)?;

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_can_be_left_out() {
        let locale: Locale = roniker::ron_options()
            .from_str(r#"(keyboard: "de")"#)
            .unwrap();
        assert_eq!(locale.keyboard, "de");
        assert_eq!(locale.language, "en_US");
        assert_eq!(locale.encoding, "UTF-8");
    }
}
