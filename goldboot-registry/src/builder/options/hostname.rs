use std::fmt::Display;

use crate::builder::prompt::{Prompt, Prompter};
use anyhow::Result;
use serde::{Deserialize, Serialize};
use smart_default::SmartDefault;
use validator::Validate;

/// Sets the network hostname.
#[derive(Clone, Serialize, Deserialize, Debug, SmartDefault)]
pub struct Hostname(#[default("goldboot".to_string())] pub String);

impl Display for Hostname {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl Validate for Hostname {
    fn validate(&self) -> std::result::Result<(), validator::ValidationErrors> {
        // RFC 1123: labels of 1-63 alphanumeric characters or hyphens, with no
        // leading/trailing hyphen. Linux takes 64 characters in all.
        let valid = self.0.len() <= 64
            && self.0.split('.').all(|label| {
                (1..=63).contains(&label.len())
                    && !label.starts_with('-')
                    && !label.ends_with('-')
                    && label.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
            });

        if valid {
            Ok(())
        } else {
            let mut errors = validator::ValidationErrors::new();
            errors.add(
                "hostname",
                validator::ValidationError::new("hostname").with_message(
                    format!(
                        "'{}' isn't a hostname: it's up to 64 letters, digits, hyphens and dots, \
                         and no part of it can be empty or start or end with a hyphen",
                        self.0
                    )
                    .into(),
                ),
            );
            Err(errors)
        }
    }
}

impl Prompt for Hostname {
    fn prompt(&mut self, prompter: &mut dyn Prompter) -> Result<()> {
        self.0 = prompter.input("Enter network hostname", Some(&self.0), false)?;

        self.validate()?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_valid_hostnames() {
        for hostname in ["goldboot", "a", "web-01", "HOST123", "web.example.com"] {
            assert!(
                Hostname(hostname.to_string()).validate().is_ok(),
                "Expected '{hostname}' to be valid"
            );
        }
    }

    #[test]
    fn test_invalid_hostnames() {
        for hostname in [
            "",
            "-web",
            "web-",
            "host name",
            "host_name",
            "web..com",
            "web.",
            "web.-com",
            &"a".repeat(64),
            &["a"; 33].join("."),
        ] {
            assert!(
                Hostname(hostname.to_string()).validate().is_err(),
                "Expected '{hostname}' to be invalid"
            );
        }
    }
}
