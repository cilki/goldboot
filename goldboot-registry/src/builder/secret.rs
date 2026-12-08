//! Values that a config holds age-encrypted.
//!
//! A [`Secret`] is written the way roniker's `Secret` is, so `goldboot lsp`
//! warns about a plaintext one and offers to encrypt it:
//!
//! ```ron
//! value: Secret(r"-----BEGIN AGE ENCRYPTED FILE-----
//! YWdlLWVuY3J5cHRpb24ub3JnL3YxCi0+IFgyNTUxOSBC...
//! -----END AGE ENCRYPTED FILE-----"),
//! ```
//!
//! Unlike roniker's, which decrypts while it is deserialized, it holds on to
//! the ciphertext until a build asks for the value. The registry serializes
//! configs (into the record that decides whether checkpoints still apply, and
//! into API responses), and that must never write the plaintext out. It also
//! means a config parses on a registry that has no identity to decrypt with.
//!
//! The registry decrypts with the identities in the `RONIKER_IDENTITY`
//! (the identities themselves) or `RONIKER_IDENTITY_FILE` (a path to them)
//! environment variable: an age identity file or an unencrypted SSH private
//! key. The ciphertext is a regular age file, so `age --decrypt` (or agenix)
//! reads it too.
//!
//! This module lives outside `builder/os` and `builder/options` on purpose:
//! the schema the build script makes for `goldboot lsp` must not register a
//! `Secret` of its own, or the LSP would stop treating it as roniker's.

use anyhow::{Context, Result};
use roniker::secret::Identities;
use serde::{
    Deserialize, Deserializer, Serialize, Serializer,
    de::{self, Visitor},
};
use std::fmt;

const ARMOR_BEGIN: &str = "-----BEGIN AGE ENCRYPTED FILE-----";

/// An age-encrypted, armored value, decrypted only when a build needs it.
#[derive(Clone, PartialEq, Eq)]
pub struct Secret(String);

impl Secret {
    /// Decrypt the value with the registry's identities.
    pub fn decrypt(&self, identities: &Identities) -> Result<Vec<u8>> {
        identities.decrypt(&self.0)
    }
}

/// The identities the registry decrypts secrets with, from its environment.
pub fn identities() -> Result<Identities> {
    Identities::from_env()?.with_context(|| {
        format!(
            "The config has secrets, but the registry has no identity to decrypt them: start it with {} or {} set",
            roniker::secret::IDENTITY_VAR,
            roniker::secret::IDENTITY_FILE_VAR,
        )
    })
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Secret(<encrypted>)")
    }
}

impl Serialize for Secret {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_newtype_struct("Secret", &self.0)
    }
}

impl<'de> Deserialize<'de> for Secret {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        // Any value, as roniker reads it: `ron` hands over `Secret("...")` and
        // the bare `"..."` the LSP also accepts through different visits,
        // depending on whether the document enables `unwrap_newtypes`.
        deserializer.deserialize_any(SecretVisitor)
    }
}

struct SecretVisitor;

impl<'de> Visitor<'de> for SecretVisitor {
    type Value = Secret;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("an age-encrypted, armored string")
    }

    fn visit_newtype_struct<D: Deserializer<'de>>(self, d: D) -> Result<Secret, D::Error> {
        self.visit_string(String::deserialize(d)?)
    }

    fn visit_seq<A: de::SeqAccess<'de>>(self, mut seq: A) -> Result<Secret, A::Error> {
        let ciphertext: String = seq
            .next_element()?
            .ok_or_else(|| de::Error::invalid_length(0, &self))?;
        if seq.next_element::<de::IgnoredAny>()?.is_some() {
            return Err(de::Error::invalid_length(2, &self));
        }
        self.visit_string(ciphertext)
    }

    fn visit_str<E: de::Error>(self, ciphertext: &str) -> Result<Secret, E> {
        self.visit_string(ciphertext.to_string())
    }

    fn visit_string<E: de::Error>(self, ciphertext: String) -> Result<Secret, E> {
        // Refuse a plaintext here rather than at build time, so that it never
        // makes it into anything the config is serialized into
        if !ciphertext.trim_start().starts_with(ARMOR_BEGIN) {
            return Err(E::custom(
                "a secret must be age-encrypted and armored (`goldboot lsp --recipient` offers to encrypt it)",
            ));
        }
        Ok(Secret(ciphertext))
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// An unencrypted ed25519 key from age's own test suite.
    pub const SSH_KEY: &str = "-----BEGIN OPENSSH PRIVATE KEY-----
b3BlbnNzaC1rZXktdjEAAAAABG5vbmUAAAAEbm9uZQAAAAAAAAABAAAAMwAAAAtzc2gtZW
QyNTUxOQAAACB7Ci6nqZYaVvrjm8+XbzII89TsXzP111AflR7WeorBjQAAAJCfEwtqnxML
agAAAAtzc2gtZWQyNTUxOQAAACB7Ci6nqZYaVvrjm8+XbzII89TsXzP111AflR7WeorBjQ
AAAEADBJvjZT8X6JRJI8xVq/1aU8nMVgOtVnmdwqWwrSlXG3sKLqeplhpW+uObz5dvMgjz
1OxfM/XXUB+VHtZ6isGNAAAADHN0cjRkQGNhcmJvbgE=
-----END OPENSSH PRIVATE KEY-----";
    pub const SSH_PUB: &str =
        "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIHsKLqeplhpW+uObz5dvMgjz1OxfM/XXUB+VHtZ6isGN";

    pub fn encrypt(plaintext: &[u8]) -> String {
        roniker::secret::encrypt(plaintext, &[SSH_PUB]).unwrap()
    }

    #[test]
    fn reads_every_spelling_and_decrypts() -> Result<()> {
        let identities = Identities::parse(SSH_KEY)?;
        let c = encrypt(b"hunter2");

        for header in ["", "#![enable(unwrap_newtypes)]\n"] {
            for value in [
                format!("Secret(r\"{c}\")"),
                format!("(r\"{c}\")"),
                format!("r\"{c}\""),
            ] {
                let secret: Secret = ron::from_str(&format!("{header}{value}"))?;
                assert_eq!(secret.decrypt(&identities)?, b"hunter2", "{header}{value}");
            }
        }
        Ok(())
    }

    #[test]
    fn serializes_the_ciphertext() -> Result<()> {
        let c = encrypt(b"hunter2");
        let secret: Secret = ron::from_str(&format!("Secret(r\"{c}\")"))?;

        let config = ron::ser::PrettyConfig::default().struct_names(true);
        let ron = ron::ser::to_string_pretty(&secret, config)?;
        assert!(!ron.contains("hunter2"), "{ron}");
        assert_eq!(ron::from_str::<Secret>(&ron)?, secret);
        assert_eq!(ron::from_str::<Secret>(&ron::to_string(&secret)?)?, secret);
        assert_eq!(format!("{secret:?}"), "Secret(<encrypted>)");
        Ok(())
    }

    #[test]
    fn refuses_plaintext() {
        for value in ["Secret(\"hunter2\")", "\"hunter2\"", "Secret()", "42"] {
            assert!(ron::from_str::<Secret>(value).is_err(), "{value}");
        }
    }
}
