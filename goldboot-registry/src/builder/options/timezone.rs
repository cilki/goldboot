use crate::builder::prompt::{Prompt, Prompter};
use anyhow::Result;
use serde::{Deserialize, Serialize};
use smart_default::SmartDefault;
use validator::{Validate, ValidationError, ValidationErrors};

/// System timezone in tz database format (e.g. "UTC", "America/New_York"). OSes
/// without [`UnixUsers`](super::unix_users::UnixUsers) have names of their own.
#[derive(Clone, Serialize, Deserialize, Debug, SmartDefault)]
pub struct Timezone(#[default("UTC".to_string())] pub String);

/// Checks that it's a name from the tz database.
impl Validate for Timezone {
    fn validate(&self) -> std::result::Result<(), ValidationErrors> {
        if jiff_tzdb::available().any(|name| name == self.0) {
            return Ok(());
        }
        let mut errors = ValidationErrors::new();
        errors.add(
            "timezone",
            ValidationError::new("timezone").with_message(
                format!(
                    "there's no time zone '{}': it's a name from the tz database, e.g. 'UTC' or \
                     'America/New_York'",
                    self.0
                )
                .into(),
            ),
        );
        Err(errors)
    }
}

impl Prompt for Timezone {
    fn prompt(&mut self, prompter: &mut dyn Prompter) -> Result<()> {
        self.0 = prompter.input("Timezone", Some(&self.0), false)?;

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_names_from_the_tz_database_are_valid() {
        for name in [
            "UTC",
            "Etc/UTC",
            "Europe/Berlin",
            "America/Argentina/Buenos_Aires",
            "US/Eastern",
        ] {
            Timezone(name.to_string()).validate().unwrap();
        }
        // The files that installers look for have case-sensitive names
        for name in [
            "",
            "Europe/Berln",
            "europe/berlin",
            "Europe",
            "Europe/Berlin ",
            "Eastern Standard Time",
        ] {
            let e = Timezone(name.to_string()).validate().unwrap_err();
            assert!(e.to_string().contains(&format!("'{name}'")), "{e}");
        }
    }
}
