use crate::builder::prompt::{Prompt, Prompter};
use anyhow::Result;
use serde::{Deserialize, Serialize};
use smart_default::SmartDefault;
use validator::{Validate, ValidationError, ValidationErrors};

/// The languages that glibc and FreeBSD have locales for. glibc lists its own in
/// `localedata/SUPPORTED`.
const LANGUAGES: &str = include_str!("languages.txt");

/// Locale and keyboard settings. The ones that are left out take their
/// default.
#[derive(Clone, Serialize, Deserialize, Debug, SmartDefault)]
#[serde(default)]
pub struct Locale {
    /// Keyboard layout (e.g. "us", "de")
    #[default("us".to_string())]
    pub keyboard: String,
    /// System language and country (e.g. "en_US")
    #[default("en_US".to_string())]
    pub language: String,
    /// System encoding (e.g. "UTF-8")
    #[default("UTF-8".to_string())]
    pub encoding: String,
}

/// Checks that there's a locale for the language. Which keyboard layouts there
/// are depends on the OS, and encodings have more than one spelling.
impl Validate for Locale {
    fn validate(&self) -> std::result::Result<(), ValidationErrors> {
        // It can have a modifier, e.g. `ca_ES@valencia`
        let language = self.language.split('@').next().unwrap_or_default();
        if LANGUAGES.split_whitespace().any(|name| name == language) {
            return Ok(());
        }

        let prefix = language.split(['_', '-']).next().unwrap_or_default();
        let similar: Vec<&str> = LANGUAGES
            .split_whitespace()
            .filter(|name| name.split('_').next() == Some(prefix))
            .collect();
        let hint = if similar.is_empty() {
            "it's a language and a country, e.g. 'en_US' or 'de_DE'".to_string()
        } else {
            format!("for '{prefix}' there's {}", similar.join(", "))
        };

        let mut errors = ValidationErrors::new();
        errors.add(
            "language",
            ValidationError::new("language")
                .with_message(format!("there's no language '{}': {hint}", self.language).into()),
        );
        Err(errors)
    }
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

    #[test]
    fn only_languages_with_a_locale_are_valid() {
        let validate = |language: &str| {
            Locale {
                language: language.to_string(),
                ..Default::default()
            }
            .validate()
            .map_err(|e| e.to_string())
        };
        for language in [
            "en_US",
            "de_DE",
            "C",
            "eo",
            "ckb_IQ",
            "ca_ES@valencia",
            "se_FI",
        ] {
            validate(language).unwrap();
        }
        for language in [
            "",
            "en_UK",
            "de",
            "de-DE",
            "de_de",
            "german",
            "de_DE.UTF-8",
            "de_DE ",
        ] {
            let e = validate(language).unwrap_err();
            assert!(e.contains(&format!("'{language}'")), "{e}");
        }

        // The error says what there is
        assert!(validate("en_UK").unwrap_err().contains("en_GB"));
        assert!(validate("de").unwrap_err().contains("de_AT, de_BE"));
        assert!(validate("german").unwrap_err().contains("'de_DE'"));
    }
}
