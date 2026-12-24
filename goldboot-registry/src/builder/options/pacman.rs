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

/// Check that pacman could have a package with the given name, which may start
/// with its repository.
fn check_name(name: &str) -> std::result::Result<(), String> {
    let valid = |part: &str| {
        !part.is_empty()
            && !part.starts_with(['-', '.'])
            && part
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "@._+-".contains(c))
    };
    let (repository, package) = name.split_once('/').unwrap_or(("extra", name));
    if valid(repository) && valid(package) {
        Ok(())
    } else {
        Err(format!(
            "'{name}' is not a pacman package: names have letters, digits, and any of @._+-, \
             and don't start with a hyphen or a dot"
        ))
    }
}

impl Validate for Pacman {
    fn validate(&self) -> std::result::Result<(), ValidationErrors> {
        let mut errors = ValidationErrors::new();
        for message in self.0.iter().filter_map(|name| check_name(name).err()) {
            errors.add(
                "name",
                ValidationError::new("pacman").with_message(message.into()),
            );
        }

        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors)
        }
    }
}

impl Prompt for Pacman {
    fn prompt(&mut self, prompter: &mut dyn Prompter) -> Result<()> {
        loop {
            let name = prompter.input(
                "Pacman package to install (leave blank to finish)",
                None,
                true,
            )?;
            if name.is_empty() {
                return Ok(());
            }

            match check_name(&name) {
                Ok(()) => self.0.push(name),
                Err(e) => prompter.notify(&e),
            }
        }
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
