use anyhow::{Context, Result, bail};
use dialoguer::Password;
use std::path::PathBuf;

/// The environment variable the passphrase is taken from.
const PASSPHRASE_VAR: &str = "GOLDBOOT_PASSPHRASE";

/// Where the passphrase that a config's secrets are encrypted with comes
/// from.
#[derive(clap::Args, Debug, Clone, Default)]
pub struct PassphraseArgs {
    /// File whose first line is the passphrase the config's secrets are
    /// encrypted with. Without it, the passphrase is taken from
    /// $GOLDBOOT_PASSPHRASE, or else asked for.
    #[clap(long, value_name = "PATH")]
    pub passphrase_file: Option<PathBuf>,
}

impl PassphraseArgs {
    /// The passphrase from the file or the environment, if either has one.
    fn given(&self) -> Result<Option<String>> {
        if let Some(path) = &self.passphrase_file {
            let content = std::fs::read_to_string(path)
                .with_context(|| format!("Failed to read {}", path.display()))?;
            return match content.lines().next() {
                Some(line) if !line.is_empty() => Ok(Some(line.to_string())),
                _ => bail!("{} holds no passphrase", path.display()),
            };
        }
        match std::env::var(PASSPHRASE_VAR) {
            Ok(passphrase) if !passphrase.is_empty() => Ok(Some(passphrase)),
            Err(std::env::VarError::NotUnicode(_)) => bail!("${PASSPHRASE_VAR} is not UTF-8"),
            _ => Ok(None),
        }
    }

    /// The passphrase of a config that has encrypted secrets, which say
    /// whether it is the right one.
    pub fn existing(&self) -> Result<String> {
        if let Some(passphrase) = self.given()? {
            return Ok(passphrase);
        }
        Ok(Password::with_theme(&super::init::theme())
            .with_prompt("Passphrase")
            .interact()
            .map_err(Self::no_prompt)?)
    }

    /// A passphrase for a config that has no encrypted secrets yet. Nothing
    /// would catch a typo in it, so it's typed twice.
    pub fn fresh(&self) -> Result<String> {
        if let Some(passphrase) = self.given()? {
            return Ok(passphrase);
        }
        Ok(Password::with_theme(&super::init::theme())
            .with_prompt("New passphrase")
            .with_confirmation("Confirm passphrase", "Passphrases do not match")
            .interact()
            .map_err(Self::no_prompt)?)
    }

    /// Explain a prompt that couldn't be shown, e.g. without a terminal.
    fn no_prompt(error: dialoguer::Error) -> anyhow::Error {
        anyhow::anyhow!(
            "Couldn't ask for the passphrase ({error}); pass --passphrase-file or set ${PASSPHRASE_VAR}"
        )
    }
}
