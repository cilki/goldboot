use crate::builder::prompt::{Prompt, Prompter};
use anyhow::Result;
use serde::{Deserialize, Serialize};
use validator::{Validate, ValidationError, ValidationErrors};

/// Packages (or package groups) to install with pacman from the repositories
/// of the OS, e.g. `["git", "htop"]`. A name can start with its repository, but
/// those differ between OSes: `extra/htop` on Arch Linux is
/// `extra-3.8.1x/htop` on SteamOS 3.8.
#[derive(Clone, Serialize, Deserialize, Debug, Default)]
pub struct Pacman(pub Vec<String>);

/// Whether pacman could have a package (or repository) with the given name.
pub(super) fn is_valid_name(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with(['-', '.'])
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "@._+-".contains(c))
}

/// Check that pacman could have a package with the given name, which may start
/// with its repository.
fn check_name(name: &str) -> std::result::Result<(), String> {
    let (repository, package) = name.split_once('/').unwrap_or(("extra", name));
    if is_valid_name(repository) && is_valid_name(package) {
        Ok(())
    } else {
        Err(format!(
            "'{name}' is not a pacman package: names have letters, digits, and any of @._+-, \
             and don't start with a hyphen or a dot"
        ))
    }
}

/// Validate every name in a list of packages.
pub(super) fn validate_names(
    names: &[String],
    check_name: fn(&str) -> std::result::Result<(), String>,
) -> std::result::Result<(), ValidationErrors> {
    let mut errors = ValidationErrors::new();
    for message in names.iter().filter_map(|name| check_name(name).err()) {
        errors.add(
            "name",
            ValidationError::new("package").with_message(message.into()),
        );
    }

    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors)
    }
}

/// Ask for packages to add to a list until a blank answer.
pub(super) fn prompt_names(
    names: &mut Vec<String>,
    prompter: &mut dyn Prompter,
    prompt: &str,
    check_name: fn(&str) -> std::result::Result<(), String>,
) -> Result<()> {
    loop {
        let name = prompter.input(prompt, None, true)?;
        if name.is_empty() {
            return Ok(());
        }

        match check_name(&name) {
            Ok(()) => names.push(name),
            Err(e) => prompter.notify(&e),
        }
    }
}

impl Validate for Pacman {
    fn validate(&self) -> std::result::Result<(), ValidationErrors> {
        validate_names(&self.0, check_name)
    }
}

impl Prompt for Pacman {
    fn prompt(&mut self, prompter: &mut dyn Prompter) -> Result<()> {
        prompt_names(
            &mut self.0,
            prompter,
            "Pacman package to install (leave blank to finish)",
            check_name,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::builder::prompt::ReplayPrompter;
    use goldboot::registry::protocol::PromptAnswer;

    #[test]
    fn package_names() {
        let packages: Pacman = roniker::ron_options()
            .from_str(r#"["git", "gtk2+extra", "lib32-glibc", "extra/htop", "extra-3.8.1x/htop", "r8168_x.y@z"]"#)
            .unwrap();
        assert!(packages.validate().is_ok());

        for bad in [
            "", "-Rns", ".hidden", "a b", "a;reboot", "$(id)", "a/b/c", "/a", "a/",
        ] {
            assert!(
                Pacman(vec![bad.to_string()]).validate().is_err(),
                "{bad} accepted"
            );
        }
    }

    /// `goldboot init` shows why a name was rejected and asks again, keeping
    /// the names before it.
    #[test]
    fn a_bad_name_is_asked_for_again() {
        let answers = |names: &[&str]| {
            ReplayPrompter::new(
                names
                    .iter()
                    .map(|name| PromptAnswer::Text(name.to_string()))
                    .collect(),
            )
        };

        let mut prompter = answers(&["git", "not a package"]);
        assert!(Pacman::default().prompt(&mut prompter).is_err());
        assert!(prompter.pending.is_some());
        assert!(prompter.notice.unwrap().contains("'not a package'"));

        let mut packages = Pacman::default();
        packages
            .prompt(&mut answers(&["git", "not a package", "htop", ""]))
            .unwrap();
        assert_eq!(packages.0, ["git", "htop"]);
    }
}
