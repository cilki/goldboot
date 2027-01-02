use crate::builder::{
    options::windows_ssh_server::authorized_key_error,
    prompt::{Prompt, Prompter},
};
use anyhow::Result;
use serde::{Deserialize, Serialize};
use smart_default::SmartDefault;
use validator::{Validate, ValidationError, ValidationErrors};

/// Accounts that Windows creates itself. The built-in Administrator is also
/// the one the build logs in with, and it's disabled when the build finishes.
const BUILT_IN_ACCOUNTS: [&str; 5] = [
    "Administrator",
    "Guest",
    "DefaultAccount",
    "WDAGUtilityAccount",
    "defaultuser0",
];

/// Characters Windows doesn't allow in a user name.
const INVALID_USERNAME_CHARS: &str = "\"/\\[]:;|=,+*?<>@";

/// A local Windows user account to create.
#[derive(Clone, Serialize, Deserialize, Debug, SmartDefault)]
pub struct WindowsUser {
    pub username: String,
    pub password: String,
    /// Add the account to the Administrators group
    #[serde(default)]
    #[default(false)]
    pub administrator: bool,
    /// Public keys that log in as this user through `ssh_server`, as
    /// `ssh-keygen` writes them (e.g. "ssh-ed25519 AAAA… me@laptop")
    #[serde(default)]
    pub authorized_keys: Vec<String>,
}

impl WindowsUser {
    /// Why the user name can't be used, if it can't.
    fn username_error(&self) -> Option<String> {
        let name = &self.username;
        if name.is_empty() {
            return Some("User names can't be empty".into());
        }
        if name.chars().count() > 20 {
            return Some(format!("User name '{name}' is longer than 20 characters"));
        }
        if let Some(c) = name
            .chars()
            .find(|c| c.is_control() || INVALID_USERNAME_CHARS.contains(*c))
        {
            return Some(format!("User name '{name}' can't contain '{c}'"));
        }
        if name.trim() != name || name.ends_with('.') {
            return Some(format!(
                "User name '{name}' can't start or end with a space or end with a period"
            ));
        }
        if let Some(account) = BUILT_IN_ACCOUNTS
            .iter()
            .find(|account| account.eq_ignore_ascii_case(name))
        {
            return Some(format!("'{account}' is a built-in Windows account"));
        }
        None
    }
}

/// Local Windows user accounts to create.
#[derive(Clone, Serialize, Deserialize, Debug, Default)]
pub struct WindowsUsers(pub Vec<WindowsUser>);

impl WindowsUsers {
    /// The accounts to add to the Administrators group.
    pub fn administrators(&self) -> impl Iterator<Item = &WindowsUser> {
        self.0.iter().filter(|user| user.administrator)
    }
}

impl Validate for WindowsUsers {
    fn validate(&self) -> std::result::Result<(), ValidationErrors> {
        let mut errors = ValidationErrors::new();
        for (i, user) in self.0.iter().enumerate() {
            if let Some(message) = user.username_error() {
                errors.add(
                    "users",
                    ValidationError::new("username").with_message(message.into()),
                );
            }
            for message in user
                .authorized_keys
                .iter()
                .filter_map(|key| authorized_key_error(key))
            {
                errors.add(
                    "users",
                    ValidationError::new("authorized_keys")
                        .with_message(format!("{} (user '{}')", message, user.username).into()),
                );
            }
            // Windows user names are case-insensitive
            if self.0[..i]
                .iter()
                .any(|other| other.username.eq_ignore_ascii_case(&user.username))
            {
                errors.add(
                    "users",
                    ValidationError::new("username")
                        .with_message(format!("User '{}' is listed twice", user.username).into()),
                );
            }
        }

        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors)
        }
    }
}

impl Prompt for WindowsUsers {
    fn prompt(&mut self, prompter: &mut dyn Prompter) -> Result<()> {
        let mut added = WindowsUsers::default();
        loop {
            if !prompter.confirm("Add a user account?", false)? {
                if added.0.is_empty() {
                    return Ok(());
                }
                if added.administrators().next().is_some() {
                    break;
                }
                prompter.notify("At least one user must be an administrator");
                continue;
            }

            // Checked before the next question, because only the last answer
            // can be given again
            loop {
                added.0.push(WindowsUser {
                    username: prompter.input("Username", None, false)?,
                    ..Default::default()
                });
                match added.validate() {
                    Ok(()) => break,
                    Err(e) => prompter.notify(&e.to_string()),
                }
                added.0.pop();
            }
            let user = added.0.last_mut().expect("a user was just added");
            let username = &user.username;
            user.password = prompter.password(&format!("Password for {username}"), true)?;
            user.administrator =
                prompter.confirm(&format!("Make {username} an administrator?"), false)?;
        }

        // In place of the default accounts, whose passwords everyone knows
        *self = added;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn users(names: &[&str]) -> WindowsUsers {
        WindowsUsers(
            names
                .iter()
                .map(|name| WindowsUser {
                    username: name.to_string(),
                    ..Default::default()
                })
                .collect(),
        )
    }

    #[test]
    fn valid_usernames() {
        for name in ["admin", "John Smith", "j.smith", "o'brien", "user-1_2"] {
            assert!(users(&[name]).validate().is_ok(), "{name} rejected");
        }
    }

    #[test]
    fn invalid_usernames() {
        for name in [
            "",
            "a]b",
            "a@b",
            "a\\b",
            "trailing.",
            " leading",
            "averyveryverylongusername",
            "administrator",
            "Guest",
        ] {
            assert!(users(&[name]).validate().is_err(), "{name} accepted");
        }
    }

    #[test]
    fn duplicate_usernames() {
        assert!(users(&["admin", "Admin"]).validate().is_err());
    }

    #[test]
    fn authorized_keys_are_checked() {
        let mut users = users(&["admin"]);
        users.0[0].authorized_keys = vec![
            "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIGbdHnB4dkn5ruS3TMDMrcY9ctFDJtl7+a3TzgTxQsvR"
                .into(),
        ];
        assert!(users.validate().is_ok());
        users.0[0].authorized_keys.push("not a key".into());
        assert!(users.validate().is_err());
    }
}
