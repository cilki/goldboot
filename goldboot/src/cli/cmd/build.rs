use crate::config::ConfigPath;
use crate::registry::{
    Client,
    protocol::{BuildState, BuildStatus},
};
use anyhow::{Context, Result, bail};
use std::{path::Path, process::ExitCode, time::Duration};
use tracing::debug;

// One argument per command-line option
#[allow(clippy::too_many_arguments)]
pub fn run(
    path: &str,
    name: Option<String>,
    tag: Option<&str>,
    hold: bool,
    clean: bool,
    detach: bool,
    passphrase: &super::PassphraseArgs,
    registry: &super::RegistryArgs,
) -> Result<ExitCode> {
    let config_path = ConfigPath::from_dir(path)
        .context("Failed to locate config file")?
        .with_context(|| format!("No goldboot.ron or <name>.goldboot.ron found in {path}"))?;
    debug!("Found config at {}", config_path);

    let Some(name) = name.or_else(|| config_path.inferred_name().map(str::to_string)) else {
        bail!(
            "Image name required: pass --name, or rename `goldboot.ron` to `<name>.goldboot.ron`"
        );
    };
    goldboot_image::validate_ref_segment(&name)
        .map_err(|e| anyhow::anyhow!("Invalid image name '{name}': {e}"))?;

    // The registry reads secrets in plaintext, so the config is uploaded
    // decrypted. The one on disk stays as it is.
    let config = std::fs::read_to_string(config_path.path())
        .with_context(|| format!("Failed to read {config_path}"))?;
    let decrypted = match roniker::secret::has_encrypted(&config) {
        true => Some(
            roniker::secret::decrypt(&config, &passphrase.existing()?)
                .with_context(|| format!("Failed to decrypt {config_path}"))?
                .into_document(),
        ),
        false => None,
    };
    let replacement = decrypted
        .as_ref()
        .map(|decrypted| (config_path.path(), decrypted.as_bytes()));

    let context = archive_context(&config_path.context_dir(), replacement)
        .context("Failed to archive the context directory")?;
    let client = registry.client().context("Bad registry address")?;
    let build = client
        .start_build(Some(&name), tag, hold, clean, context)
        .context("Failed to start build")?;
    println!("Started build {} ({}:{})", build.id, build.name, build.tag);

    if detach {
        return Ok(ExitCode::SUCCESS);
    }
    follow(&client, &build.id, 0)
}

/// Pack a context directory into an uncompressed tar archive, skipping
/// `.git`. Symlinks are followed so the registry receives real files.
/// `replacement` is a file in the directory and the content archived in place
/// of its own.
fn archive_context(dir: &Path, replacement: Option<(&Path, &[u8])>) -> Result<Vec<u8>> {
    let mut archive = tar::Builder::new(Vec::new());
    archive.follow_symlinks(true);
    append_dir(&mut archive, dir, Path::new(""), replacement)?;
    Ok(archive.into_inner()?)
}

fn append_dir(
    archive: &mut tar::Builder<Vec<u8>>,
    dir: &Path,
    prefix: &Path,
    replacement: Option<(&Path, &[u8])>,
) -> Result<()> {
    for entry in std::fs::read_dir(dir).with_context(|| format!("read {}", dir.display()))? {
        let entry = entry?;
        if entry.file_name() == ".git" {
            continue;
        }
        let name = prefix.join(entry.file_name());
        // `is_dir` follows symlinks, so a symlinked directory is included
        if entry.path().is_dir() {
            append_dir(archive, &entry.path(), &name, replacement)?;
        } else if let Some((_, content)) = replacement.filter(|(path, _)| *path == entry.path()) {
            let mut header = tar::Header::new_gnu();
            header.set_size(content.len() as u64);
            header.set_mode(0o600);
            header.set_cksum();
            archive
                .append_data(&mut header, &name, content)
                .with_context(|| format!("archive {}", entry.path().display()))?;
        } else {
            archive
                .append_path_with_name(entry.path(), &name)
                .with_context(|| format!("archive {}", entry.path().display()))?;
        }
    }
    Ok(())
}

/// Print a build's log from `offset` until it finishes or holds, then report
/// the outcome.
pub fn follow(client: &Client, id: &str, mut offset: usize) -> Result<ExitCode> {
    loop {
        // Check the state before draining the log so no trailing lines are
        // missed when the build stops between the two requests.
        let status = client
            .build_status(id)
            .with_context(|| format!("Lost contact with build {id}"))?;

        let logs = client
            .build_logs(id, offset)
            .with_context(|| format!("Failed to read the log of build {id}"))?;
        for line in &logs.lines {
            println!("{line}");
        }
        offset = logs.next;

        if status.state != BuildState::Running {
            return Ok(report(&status));
        }
        std::thread::sleep(Duration::from_secs(1));
    }
}

/// Summarize a build that is no longer running.
pub fn report(status: &BuildStatus) -> ExitCode {
    match status.state {
        BuildState::Running => {
            println!(
                "Build {} is running (command {})",
                status.id, status.command
            );
            ExitCode::SUCCESS
        }
        BuildState::Succeeded => {
            println!("Built {}:{}", status.name, status.tag);
            ExitCode::SUCCESS
        }
        BuildState::Failed => {
            println!(
                "Build {} failed: {}",
                status.id,
                status.error.as_deref().unwrap_or("unknown error")
            );
            ExitCode::FAILURE
        }
        BuildState::Held => {
            let reason = status
                .hold
                .as_ref()
                .map(|h| h.reason.as_str())
                .unwrap_or("unknown reason");
            println!(
                "Build {} is held at command {}: {}",
                status.id, status.command, reason
            );
            println!(
                "Inspect it with `goldboot vm screenshot|text|serial`, drive it with \
                 `goldboot vm enter|input|key|wait-ocr`, then `goldboot vm continue` or \
                 `goldboot vm abort`."
            );
            ExitCode::SUCCESS
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn archive_context_skips_git_and_keeps_nested_files() -> Result<()> {
        let src = tempfile::tempdir()?;
        std::fs::write(src.path().join("goldboot.ron"), "config")?;
        std::fs::create_dir_all(src.path().join("nested"))?;
        std::fs::write(src.path().join("nested/file"), "nested")?;
        std::fs::create_dir_all(src.path().join(".git"))?;
        std::fs::write(src.path().join(".git/HEAD"), "ref")?;

        let bytes = archive_context(src.path(), None)?;

        let dst = tempfile::tempdir()?;
        tar::Archive::new(bytes.as_slice()).unpack(dst.path())?;
        assert_eq!(
            std::fs::read_to_string(dst.path().join("goldboot.ron"))?,
            "config"
        );
        assert_eq!(
            std::fs::read_to_string(dst.path().join("nested/file"))?,
            "nested"
        );
        assert!(!dst.path().join(".git").exists());
        Ok(())
    }

    #[test]
    fn archive_context_replaces_one_file() -> Result<()> {
        let src = tempfile::tempdir()?;
        let config = src.path().join("goldboot.ron");
        std::fs::write(&config, "encrypted")?;
        std::fs::create_dir_all(src.path().join("nested"))?;
        std::fs::write(src.path().join("nested/goldboot.ron"), "nested")?;

        let bytes = archive_context(src.path(), Some((&config, b"decrypted")))?;

        let dst = tempfile::tempdir()?;
        tar::Archive::new(bytes.as_slice()).unpack(dst.path())?;
        assert_eq!(
            std::fs::read_to_string(dst.path().join("goldboot.ron"))?,
            "decrypted"
        );
        assert_eq!(
            std::fs::read_to_string(dst.path().join("nested/goldboot.ron"))?,
            "nested"
        );
        assert_eq!(std::fs::read_to_string(&config)?, "encrypted");
        Ok(())
    }
}
