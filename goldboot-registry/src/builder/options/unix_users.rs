use crate::builder::prompt::{Prompt, Prompter};
use anyhow::Result;
use roniker::Secret;
use serde::{Deserialize, Serialize};
use smart_default::SmartDefault;
use validator::{Validate, ValidationError, ValidationErrors};

/// The account whose password is the root password.
const ROOT: &str = "root";

/// A user account: `root`, whose password is set, or one to create.
#[derive(Clone, Serialize, Deserialize, Debug, SmartDefault)]
pub struct UnixUser {
    pub username: String,
    /// The account's password: `Plaintext("...")`, which `goldboot edit`
    /// turns into `Encrypted("...")`
    pub password: Secret,
    #[serde(default)]
    #[default(false)]
    pub sudo: bool,
}

/// The user accounts of the image, which must include `root`.
#[derive(Clone, Serialize, Deserialize, Debug, Default)]
pub struct UnixUsers(pub Vec<UnixUser>);

impl UnixUsers {
    /// Just the root account, with the given password.
    pub fn with_root(password: &str) -> Self {
        UnixUsers(vec![UnixUser {
            username: ROOT.to_string(),
            password: Secret::new(password.to_string()),
            sudo: false,
        }])
    }

    pub fn root(&self) -> Option<&UnixUser> {
        self.0.iter().find(|user| user.username == ROOT)
    }

    /// The root account's password. Validation makes sure there is one.
    pub fn root_password(&self) -> &str {
        self.root()
            .map(|user| user.password.expose().as_str())
            .unwrap_or_default()
    }

    /// The accounts to create: every one but root.
    pub fn others(&self) -> impl Iterator<Item = &UnixUser> {
        self.0.iter().filter(|user| user.username != ROOT)
    }

    /// The accounts to create as install scripts read them: one per line as
    /// `name:password:sudo`, where sudo is 0 or 1.
    pub fn script_lines(&self) -> String {
        self.others()
            .map(|u| {
                format!(
                    "{}:{}:{}",
                    u.username,
                    u.password.expose(),
                    u8::from(u.sudo)
                )
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// Every password, in the order the users are listed (and serialized).
    pub fn secrets(&self) -> Vec<&str> {
        self.0
            .iter()
            .map(|user| user.password.expose().as_str())
            .collect()
    }
}

impl Validate for UnixUsers {
    fn validate(&self) -> std::result::Result<(), ValidationErrors> {
        let mut errors = ValidationErrors::new();
        if self.root().is_none() {
            errors.add(
                "root",
                ValidationError::new("root").with_message(
                    "A user named 'root' is required; its password is the root password".into(),
                ),
            );
        }

        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors)
        }
    }
}

impl Prompt for UnixUsers {
    fn prompt(&mut self, prompter: &mut dyn Prompter) -> Result<()> {
        let root_password = prompter.password("Root password", true)?;
        self.0.retain(|user| user.username != ROOT);
        self.0.insert(
            0,
            UnixUser {
                username: ROOT.to_string(),
                password: Secret::new(root_password),
                sudo: false,
            },
        );

        loop {
            if !prompter.confirm("Add a user account?", false)? {
                break;
            }

            let username = prompter.input("Username", None, false)?;
            let password = prompter.password(&format!("Password for {username}"), true)?;
            let sudo = prompter.confirm(&format!("Grant sudo to {username}?"), false)?;

            self.0.push(UnixUser {
                username,
                password: Secret::new(password),
                sudo,
            });
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn root_is_required() -> Result<()> {
        let users: UnixUsers = roniker::ron_options()
            .from_str(r#"[(username: "alice", password: Plaintext("pw"), sudo: true)]"#)?;
        assert!(users.validate().is_err());
        assert!(UnixUsers::default().validate().is_err());

        let users: UnixUsers = roniker::ron_options().from_str(
            r#"[
                (username: "alice", password: Plaintext("pw"), sudo: true),
                (username: "root", password: Plaintext("toor"), sudo: false),
                (username: "bob", password: Plaintext("pw2")),
            ]"#,
        )?;
        assert!(users.validate().is_ok());
        assert_eq!(users.root_password(), "toor");
        assert_eq!(
            users
                .others()
                .map(|u| u.username.as_str())
                .collect::<Vec<_>>(),
            ["alice", "bob"]
        );
        assert_eq!(users.script_lines(), "alice:pw:1\nbob:pw2:0");
        assert_eq!(users.secrets(), ["pw", "toor", "pw2"]);
        Ok(())
    }

    /// `goldboot edit` encrypts a password, and `goldboot build` decrypts it
    /// back before the registry reads it.
    #[test]
    fn passwords_survive_encryption() -> Result<()> {
        let document = r#"[(username: "root", password: Plaintext("pw"), sudo: false)]"#;
        let encrypted = roniker::secret::encrypt(document, "passphrase")?;
        assert!(!encrypted.contains("\"pw\""), "{encrypted}");
        let decrypted = roniker::secret::decrypt(&encrypted, "passphrase")?.into_document();
        assert_eq!(
            roniker::ron_options()
                .from_str::<UnixUsers>(&decrypted)?
                .root_password(),
            "pw"
        );
        Ok(())
    }
}
