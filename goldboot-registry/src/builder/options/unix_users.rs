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
    /// `name:sudo:password`, where sudo is 0 or 1. The password is last because
    /// it can contain colons.
    pub fn script_lines(&self) -> String {
        self.others()
            .map(|u| {
                format!(
                    "{}:{}:{}",
                    u.username,
                    u8::from(u.sudo),
                    u.password.expose()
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
        // Accounts are given to the installed system as lines of fields
        // separated by colons (see `script_lines`, and chpasswd's input)
        for user in &self.0 {
            if user.username.contains([':', '\n']) {
                errors.add(
                    "users",
                    ValidationError::new("username").with_message(
                        format!(
                            "User name {:?} can't contain a colon or a line break",
                            user.username
                        )
                        .into(),
                    ),
                );
            }
            if user.password.expose().contains('\n') {
                errors.add(
                    "users",
                    ValidationError::new("password").with_message(
                        format!(
                            "The password of user {:?} can't contain a line break",
                            user.username
                        )
                        .into(),
                    ),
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
        assert_eq!(users.script_lines(), "alice:1:pw\nbob:0:pw2");
        assert_eq!(users.secrets(), ["pw", "toor", "pw2"]);
        Ok(())
    }

    fn alice(username: &str, password: &str) -> UnixUsers {
        let mut users = UnixUsers::with_root("toor");
        users.0.push(UnixUser {
            username: username.to_string(),
            password: Secret::new(password.to_string()),
            sudo: true,
        });
        users
    }

    #[test]
    fn users_have_to_fit_on_a_line() {
        assert!(alice("alice", ":pa:ss:").validate().is_ok());
        assert!(alice("al:ice", "pw").validate().is_err());
        assert!(alice("al\nice", "pw").validate().is_err());
        let e = alice("alice", "pa\nss").validate().unwrap_err();
        assert!(e.to_string().contains("\"alice\""), "{e}");
        assert!(UnixUsers::with_root("to\nor").validate().is_err());
    }

    /// Runs the lines of each `install.sh` that split up a user.
    #[test]
    fn install_scripts_read_script_lines() -> Result<()> {
        for (os, script) in [
            ("free_bsd", include_str!("../os/free_bsd/install.sh")),
            ("pop_os", include_str!("../os/pop_os/install.sh")),
            ("steam_os", include_str!("../os/steam_os/install.sh")),
            ("tiny_core", include_str!("../os/tiny_core/install.sh")),
        ] {
            let start = script.find("while IFS= read -r user").expect(os);
            let len = script[start..].find("[ -n \"$name\" ]").expect(os);
            let split = &script[start..start + len];

            for password in ["pw", "pa:ss", "pass:", ":pa::ss::", " a\\b ", ""] {
                let output = std::process::Command::new("sh")
                    .arg("-euc")
                    .arg(format!(
                        "printf '%s\\n' \"$GB_USERS\" | {split}\n\
                         printf '%s\\n' \"$name\" \"$sudo\" \"$password\"; done"
                    ))
                    .env("GB_USERS", alice("alice", password).script_lines())
                    .output()?;
                assert_eq!(
                    String::from_utf8(output.stdout)?,
                    format!("alice\n1\n{password}\n"),
                    "{os}"
                );
            }
        }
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
