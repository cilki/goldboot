use crate::builder::prompt::{Prompt, Prompter};
use anyhow::Result;
use serde::{Deserialize, Serialize};
use smart_default::SmartDefault;
use validator::Validate;

/// A non-root user account to create.
#[derive(Clone, Serialize, Deserialize, Validate, Debug, SmartDefault)]
pub struct UnixUser {
    pub username: String,
    pub password: String,
    #[default(false)]
    pub sudo: bool,
}

/// A list of additional user accounts to create.
#[derive(Clone, Serialize, Deserialize, Debug, Default)]
pub struct UnixUsers(pub Vec<UnixUser>);

impl Prompt for UnixUsers {
    fn prompt(&mut self, prompter: &mut dyn Prompter) -> Result<()> {
        loop {
            if !prompter.confirm("Add a user account?", false)? {
                break;
            }

            let username = prompter.input("Username", None, false)?;
            let password = prompter.password(&format!("Password for {username}"), true)?;
            let sudo = prompter.confirm(&format!("Grant sudo to {username}?"), false)?;

            self.0.push(UnixUser {
                username,
                password,
                sudo,
            });
        }

        Ok(())
    }
}
