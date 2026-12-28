use super::{passphrase::PassphraseArgs, registry::RegistryArgs};
use crate::config::{CONFIG_FILE_NAME, ConfigPath};
use anyhow::{Context, Result, bail};
use dialoguer::Confirm;
use roniker::{
    editor::{Editor, LanguageServer},
    secret::{self, Decrypted},
};
use std::{
    io::Write,
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    process::ExitCode,
};

/// Open a config in the user's editor with its secrets in plaintext, and
/// write it back with all of them encrypted.
pub fn run(path: &Path, passphrase: &PassphraseArgs, registry: &RegistryArgs) -> Result<ExitCode> {
    let path = config_file(path)?;
    let editor = |copy: &Path| run_editor(copy, registry);
    let saved = edit(&path, passphrase, editor, |e| {
        eprintln!("{e:#}");
        Ok(Confirm::with_theme(&super::init::theme())
            .with_prompt("Edit again? Otherwise the changes are discarded")
            .default(true)
            .interact()?)
    })?;
    if saved {
        println!("Saved {}", path.display());
    } else {
        println!("{} is unchanged", path.display());
    }
    Ok(ExitCode::SUCCESS)
}

/// The config file `path` refers to: the file itself, or the one in the
/// context directory.
fn config_file(path: &Path) -> Result<PathBuf> {
    if !path.is_dir() {
        return Ok(path.to_path_buf());
    }
    Ok(ConfigPath::from_dir(path)
        .with_context(|| format!("No {CONFIG_FILE_NAME} found in {}", path.display()))?
        .path()
        .to_path_buf())
}

/// Run `editor` on a private copy of the config at `path` with its secrets
/// decrypted, then replace the config with what it left, every secret
/// encrypted. Returns whether the config changed.
///
/// When what the editor left can't be encrypted, `retry` decides whether to
/// run the editor on it again or to give up, leaving the config as it was.
fn edit(
    path: &Path,
    passphrase: &PassphraseArgs,
    mut editor: impl FnMut(&Path) -> Result<()>,
    mut retry: impl FnMut(&anyhow::Error) -> Result<bool>,
) -> Result<bool> {
    let original = std::fs::read_to_string(path)
        .with_context(|| format!("Failed to read {}", path.display()))?;

    // A config's secrets share one passphrase, so the ones already encrypted
    // say whether this is it
    let opened = match secret::has_encrypted(&original) {
        true => Some(
            secret::decrypt(&original, &passphrase.existing()?)
                .with_context(|| format!("Failed to decrypt {}", path.display()))?,
        ),
        false => None,
    };
    let mut document = match &opened {
        Some(opened) => opened.document().to_string(),
        None => original.clone(),
    };

    // The copy keeps the config's name, which is what an editor that isn't
    // told picks the language server by
    let dir = private_dir()?;
    let copy = dir.path().join(
        path.file_name()
            .with_context(|| format!("{} is not a file", path.display()))?,
    );

    let encrypted = loop {
        std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&copy)
            .and_then(|mut file| file.write_all(document.as_bytes()))
            .with_context(|| format!("Failed to write {}", copy.display()))?;
        editor(&copy)?;
        document = std::fs::read_to_string(&copy)
            .with_context(|| format!("Failed to read {}", copy.display()))?;

        match encrypt(opened.as_ref(), &document, passphrase) {
            Ok(encrypted) => break encrypted,
            Err(e) => {
                if !retry(&e)? {
                    bail!("{} was left as it was", path.display());
                }
            }
        }
    };

    if encrypted == original {
        return Ok(false);
    }
    replace(path, &encrypted)?;
    Ok(true)
}

/// Encrypt every secret of an edited config.
fn encrypt(
    opened: Option<&Decrypted>,
    document: &str,
    passphrase: &PassphraseArgs,
) -> Result<String> {
    match opened {
        // Secrets that weren't edited keep the ciphertext they had
        Some(opened) => opened.reencrypt(document),
        None if secret::has_plaintext(document) => secret::encrypt(document, &passphrase.fresh()?),
        None => Ok(document.to_string()),
    }
}

/// A directory only the user can read, for the plaintext copy of a config and
/// the editor's configuration for the session. In memory when the system has
/// a place for that.
fn private_dir() -> Result<tempfile::TempDir> {
    let parent = std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .filter(|dir| dir.is_dir())
        .unwrap_or_else(std::env::temp_dir);
    tempfile::Builder::new()
        .prefix("goldboot-edit-")
        .tempdir_in(&parent)
        .with_context(|| format!("Failed to create a directory in {}", parent.display()))
}

/// Run the user's editor on a file and wait for it. An editor that can be
/// told so for one session (Helix, Neovim) gets `goldboot lsp` as the file's
/// language server.
fn run_editor(file: &Path, registry: &RegistryArgs) -> Result<()> {
    let editor = Editor::from_env();
    let server = LanguageServer::current_exe("goldboot", ["lsp"])?;

    let status = editor
        .command(file, &server)?
        // The editor starts the LSP, which reads the registry it was given
        // here from its environment
        .envs(registry.env())
        .status()
        .with_context(|| format!("Failed to run {editor}"))?;
    if !status.success() {
        bail!("{editor} failed ({status})");
    }
    Ok(())
}

/// Replace a file's contents in one step, keeping its permissions. A link stays
/// one: the file it leads to is replaced, which would otherwise keep its
/// secrets in plaintext.
fn replace(path: &Path, content: &str) -> Result<()> {
    let path = &path
        .canonicalize()
        .with_context(|| format!("Failed to resolve {}", path.display()))?;
    let dir = match path.parent() {
        Some(dir) if !dir.as_os_str().is_empty() => dir,
        _ => Path::new("."),
    };
    let write = || -> std::io::Result<()> {
        let mut file = tempfile::NamedTempFile::new_in(dir)?;
        file.write_all(content.as_bytes())?;
        std::fs::set_permissions(file.path(), std::fs::metadata(path)?.permissions())?;
        file.persist(path)?;
        Ok(())
    };
    write().with_context(|| format!("Failed to write {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Passphrases come from a file, so that nothing is asked for.
    fn passphrase(dir: &Path, name: &str, passphrase: &str) -> PassphraseArgs {
        let path = dir.join(name);
        std::fs::write(&path, format!("{passphrase}\n")).unwrap();
        PassphraseArgs {
            passphrase_file: Some(path),
        }
    }

    fn never(e: &anyhow::Error) -> Result<bool> {
        panic!("{e:#}")
    }

    fn ciphertexts(config: &str) -> Vec<&str> {
        config
            .split("Encrypted(\"")
            .skip(1)
            .map(|rest| rest.split('"').next().unwrap())
            .collect()
    }

    #[test]
    fn edit_shows_plaintext_and_saves_ciphertext() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("goldboot.ron");
        let right = passphrase(dir.path(), "right", "correct horse");
        std::fs::write(
            &path,
            "NixOs(secrets: [NixSecret(path: \"/a\", value: Plaintext(\"hunter2\"))])\n",
        )?;

        // Saving without a change still encrypts what was in plaintext
        assert!(edit(&path, &right, |_| Ok(()), never)?);
        let first = std::fs::read_to_string(&path)?;
        assert!(!first.contains("hunter2"), "{first}");
        assert_eq!(ciphertexts(&first).len(), 1, "{first}");

        // The editor is shown the secrets, in a file named like the config
        // that nobody else can read
        let added = |copy: &Path| -> Result<()> {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(copy.file_name(), path.file_name());
            assert_eq!(copy.metadata()?.permissions().mode() & 0o777, 0o600);
            let shown = std::fs::read_to_string(copy)?;
            assert!(shown.contains("Plaintext(\"hunter2\")"), "{shown}");
            std::fs::write(
                copy,
                shown.replace(
                    "])",
                    ", NixSecret(path: \"/b\", value: Plaintext(\"swordfish\"))])",
                ),
            )?;
            Ok(())
        };
        assert!(edit(&path, &right, added, never)?);
        let second = std::fs::read_to_string(&path)?;
        assert!(!second.contains("hunter2") && !second.contains("swordfish"));
        // Only the new secret got a new ciphertext
        assert_eq!(ciphertexts(&second).len(), 2, "{second}");
        assert_eq!(ciphertexts(&second)[0], ciphertexts(&first)[0]);

        // The wrong passphrase opens nothing and changes nothing
        let wrong = passphrase(dir.path(), "wrong", "incorrect horse");
        let err = edit(&path, &wrong, |_| panic!("opened"), never).unwrap_err();
        assert!(format!("{err:#}").contains("doesn't decrypt"), "{err:#}");
        assert_eq!(std::fs::read_to_string(&path)?, second);
        Ok(())
    }

    #[test]
    fn edit_encrypts_the_file_a_link_leads_to() -> Result<()> {
        let dir = tempfile::tempdir()?;
        std::fs::create_dir(dir.path().join("hosts"))?;
        let file = dir.path().join("hosts/web.ron");
        std::fs::write(
            &file,
            "NixOs(secrets: [NixSecret(path: \"/a\", value: Plaintext(\"hunter2\"))])\n",
        )?;
        let link = dir.path().join("goldboot.ron");
        std::os::unix::fs::symlink("hosts/web.ron", &link)?;

        let passphrase = passphrase(dir.path(), "passphrase", "correct horse");
        assert!(edit(&link, &passphrase, |_| Ok(()), never)?);
        assert!(link.is_symlink());
        let saved = std::fs::read_to_string(&file)?;
        assert!(!saved.contains("hunter2"), "{saved}");
        Ok(())
    }

    #[test]
    fn edit_without_secrets_asks_for_no_passphrase() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("goldboot.ron");
        std::fs::write(&path, "NixOs(secrets: [])\n")?;
        let none = PassphraseArgs {
            passphrase_file: Some(dir.path().join("missing")),
        };

        assert!(!edit(&path, &none, |_| Ok(()), never)?);
        let renamed = |copy: &Path| Ok(std::fs::write(copy, "NixOs(secrets: [], cpus: 2)\n")?);
        assert!(edit(&path, &none, renamed, never)?);
        assert_eq!(
            std::fs::read_to_string(&path)?,
            "NixOs(secrets: [], cpus: 2)\n"
        );
        Ok(())
    }

    #[test]
    fn edit_that_cannot_be_encrypted_is_retried_or_dropped() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("goldboot.ron");
        let original = "NixOs(secrets: [])\n";
        std::fs::write(&path, original)?;
        // An empty passphrase file is an error once a passphrase is needed
        let empty = passphrase(dir.path(), "empty", "");

        let mut runs = 0;
        let mut shown = Vec::new();
        let err = edit(
            &path,
            &empty,
            |copy| {
                shown.push(std::fs::read_to_string(copy)?);
                Ok(std::fs::write(
                    copy,
                    "NixOs(secrets: [Plaintext(\"x\")])\n",
                )?)
            },
            |_| {
                runs += 1;
                Ok(runs < 2)
            },
        )
        .unwrap_err();
        assert!(err.to_string().contains("left as it was"), "{err}");
        // The second run started from what the first one left
        assert_eq!(shown, [original, "NixOs(secrets: [Plaintext(\"x\")])\n"]);
        assert_eq!(std::fs::read_to_string(&path)?, original);
        Ok(())
    }
}
