use super::pacman::{is_valid_name, prompt_names, validate_names};
use crate::builder::prompt::{Prompt, Prompter};
use anyhow::Result;
use serde::{Deserialize, Serialize};
use validator::{Validate, ValidationErrors};

/// Packages to build from the [AUR](https://aur.archlinux.org) and install,
/// e.g. `["yay", "google-chrome"]`. What they need is installed too, from the
/// repositories of the OS or else the AUR. When only another package provides
/// something they need, list that one first.
///
/// Anyone can publish to the AUR, and a build runs what's there at the time,
/// so check the packages you list.
#[derive(Clone, Serialize, Deserialize, Debug, Default)]
pub struct Aur(pub Vec<String>);

impl Aur {
    /// The script that builds and installs the packages it's given, run as
    /// root in the installed system.
    pub const INSTALL_SCRIPT: &str = include_str!("aur.sh");
}

fn check_name(name: &str) -> std::result::Result<(), String> {
    if is_valid_name(name) {
        Ok(())
    } else {
        Err(format!(
            "'{name}' is not an AUR package: names have letters, digits, and any of @._+-, and \
             don't start with a hyphen or a dot"
        ))
    }
}

impl Validate for Aur {
    fn validate(&self) -> std::result::Result<(), ValidationErrors> {
        validate_names(&self.0, check_name)
    }
}

impl Prompt for Aur {
    fn prompt(&mut self, prompter: &mut dyn Prompter) -> Result<()> {
        prompt_names(
            &mut self.0,
            prompter,
            "AUR package to install (leave blank to finish)",
            check_name,
        )
    }
}
