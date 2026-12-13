use crate::builder::prompt::{Prompt, Prompter};
use anyhow::Result;
use serde::{Deserialize, Serialize};
use smart_default::SmartDefault;

/// Sets the root account's password.
#[derive(Clone, Serialize, Deserialize, Debug, SmartDefault)]
pub enum RootPassword {
    /// The password. Written like a secret, `Plaintext("...")`, so
    /// `goldboot edit` keeps it encrypted in the config file.
    #[default]
    #[serde(alias = "plaintext")]
    Plaintext(#[default("root".to_string())] String),

    /// Take the password from an environment variable of the registry
    #[serde(alias = "plaintext_env")]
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_secret_spelling_and_the_old_one() -> Result<()> {
        for ron in [r#"Plaintext("pw")"#, r#"plaintext("pw")"#] {
            assert_eq!(
                ron::from_str::<RootPassword>(ron)?.plaintext(),
                "pw",
                "{ron}"
            );
        }
        assert!(matches!(
            ron::from_str::<RootPassword>(r#"plaintext_env("PW")"#)?,
            RootPassword::PlaintextEnv(name) if name == "PW"
        ));
        Ok(())
    }

    /// `goldboot edit` encrypts a password written this way, and `goldboot
    /// build` decrypts it back before the registry reads it.
    #[test]
    fn survives_encryption() -> Result<()> {
        let encrypted = roniker::secret::encrypt(r#"Plaintext("pw")"#, "passphrase")?;
        assert!(encrypted.starts_with("Encrypted("), "{encrypted}");
        let decrypted = roniker::secret::decrypt(&encrypted, "passphrase")?.into_document();
        assert_eq!(ron::from_str::<RootPassword>(&decrypted)?.plaintext(), "pw");
        Ok(())
    }
}
