use crate::config::{CONFIG_FILE_NAME, ConfigPath};
use crate::registry::{
    Client,
    protocol::{BuildState, BuildStatus},
};
use anyhow::{Context, Result, bail};
use std::{
    collections::HashSet,
    path::{Path, PathBuf},
    process::{Command, ExitCode, Stdio},
    time::Duration,
};
use tracing::debug;

// One argument per command-line option
#[allow(clippy::too_many_arguments)]
pub fn run(
    path: &str,
    file: Option<&str>,
    name: Option<String>,
    tag: Option<&str>,
    hold: bool,
    clean: bool,
    detach: bool,
    passphrase: &super::PassphraseArgs,
    registry: &super::RegistryArgs,
) -> Result<ExitCode> {
    let config_path = match file {
        Some(file) => {
            ConfigPath::from_file(file).with_context(|| format!("No config file at {file}"))?
        }
        None => ConfigPath::from_dir(path)
            .with_context(|| format!("No {CONFIG_FILE_NAME} found in {path}"))?,
    };
    debug!("Found config at {}", config_path);

    // The registry is told where the config is in the context it's sent
    let config_name = config_in_context(Path::new(path), config_path.path())?;

    if let Some(name) = &name {
        goldboot_image::validate_ref_segment(name)
            .map_err(|e| anyhow::anyhow!("Invalid image name '{name}': {e}"))?;
    }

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
    let context = archive_context(
        Path::new(path),
        Path::new(&config_name),
        decrypted.as_ref().map(|decrypted| decrypted.as_bytes()),
    )
    .context("Failed to archive the context directory")?;
    let client = registry.client().context("Bad registry address")?;
    let builds = client
        .start_build(
            name.as_deref(),
            tag,
            hold,
            clean,
            // Left out where it's the default, which every registry knows
            Some(config_name.as_str()).filter(|config| *config != CONFIG_FILE_NAME),
            context,
        )
        .context("Failed to start build")?;
    for build in &builds {
        println!("Started build {} ({}:{})", build.id, build.name, build.tag);
    }

    if detach {
        return Ok(ExitCode::SUCCESS);
    }

    // The logs of builds that run side by side are told apart by image name
    let several = builds.len() > 1;
    follow_all(
        &client,
        builds
            .into_iter()
            .map(|build| Followed {
                id: build.id,
                label: several.then_some(build.name),
                offset: 0,
            })
            .collect(),
    )
}

/// The path of a config file relative to the context directory it's in, with
/// `/` between its components.
fn config_in_context(context_dir: &Path, config: &Path) -> Result<String> {
    let context_dir = context_dir
        .canonicalize()
        .with_context(|| format!("No context directory at {}", context_dir.display()))?;
    let config = config
        .canonicalize()
        .with_context(|| format!("Failed to resolve {}", config.display()))?;
    let Ok(relative) = config.strip_prefix(&context_dir) else {
        bail!(
            "{} is outside the context directory {}",
            config.display(),
            context_dir.display()
        );
    };
    let components: Option<Vec<&str>> = relative.iter().map(|c| c.to_str()).collect();
    Ok(components
        .with_context(|| format!("The path of {} is not UTF-8", config.display()))?
        .join("/"))
}

/// The paths under a directory that git ignores, relative to it. Empty when
/// the directory isn't in a git work tree (or there's no git to ask).
fn git_ignored(dir: &Path) -> HashSet<PathBuf> {
    let listed = Command::new("git")
        .arg("-C")
        .arg(dir)
        // An ignored directory is listed once, rather than each of its files
        .args(["ls-files", "-z", "--others", "--ignored"])
        .args(["--exclude-standard", "--directory"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output();
    match listed {
        Ok(output) if output.status.success() => output
            .stdout
            .split(|byte| *byte == 0)
            .map(|path| path.strip_suffix(b"/").unwrap_or(path))
            .filter(|path| !path.is_empty())
            .map(|path| PathBuf::from(String::from_utf8_lossy(path).into_owned()))
            .collect(),
        _ => HashSet::new(),
    }
}

/// Pack a context directory into an uncompressed tar archive, skipping `.git`
/// and what git ignores (build results, files kept out of the repository
/// because they're secret). Symlinks are followed so the registry receives
/// real files. `config` is the config file's path in the directory, and
/// `decrypted` the content archived in place of its own.
fn archive_context(dir: &Path, config: &Path, decrypted: Option<&[u8]>) -> Result<Vec<u8>> {
    let mut ignored = git_ignored(dir);
    // A build can't do without its config
    ignored.remove(config);
    debug!(count = ignored.len(), "Skipping what git ignores");

    let mut archive = tar::Builder::new(Vec::new());
    archive.follow_symlinks(true);
    append_dir(
        &mut archive,
        dir,
        Path::new(""),
        &ignored,
        decrypted.map(|content| (config, content)),
    )?;
    Ok(archive.into_inner()?)
}

fn append_dir(
    archive: &mut tar::Builder<Vec<u8>>,
    dir: &Path,
    prefix: &Path,
    ignored: &HashSet<PathBuf>,
    replacement: Option<(&Path, &[u8])>,
) -> Result<()> {
    for entry in std::fs::read_dir(dir).with_context(|| format!("read {}", dir.display()))? {
        let entry = entry?;
        if entry.file_name() == ".git" {
            continue;
        }
        let name = prefix.join(entry.file_name());
        if ignored.contains(&name) {
            continue;
        }
        // `is_dir` follows symlinks, so a symlinked directory is included
        if entry.path().is_dir() {
            append_dir(archive, &entry.path(), &name, ignored, replacement)?;
        } else if let Some((_, content)) = replacement.filter(|(path, _)| *path == name) {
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
pub fn follow(client: &Client, id: &str, offset: usize) -> Result<ExitCode> {
    follow_all(
        client,
        vec![Followed {
            id: id.to_string(),
            label: None,
            offset,
        }],
    )
}

/// A build whose log is being printed.
struct Followed {
    id: String,
    /// Printed ahead of each line of the log
    label: Option<String>,
    /// How much of the log has been printed
    offset: usize,
}

/// Print the logs of builds until each of them finishes or holds, reporting
/// the outcome of each as it does. Fails if any of them did.
fn follow_all(client: &Client, mut builds: Vec<Followed>) -> Result<ExitCode> {
    let mut code = ExitCode::SUCCESS;
    loop {
        let mut running = Vec::new();
        for mut build in builds {
            // Check the state before draining the log so no trailing lines
            // are missed when the build stops between the two requests.
            let status = client
                .build_status(&build.id)
                .with_context(|| format!("Lost contact with build {}", build.id))?;

            let logs = client
                .build_logs(&build.id, build.offset)
                .with_context(|| format!("Failed to read the log of build {}", build.id))?;
            for line in &logs.lines {
                match &build.label {
                    Some(label) => println!("[{label}] {line}"),
                    None => println!("{line}"),
                }
            }
            build.offset = logs.next;

            if status.state == BuildState::Running {
                running.push(build);
            } else {
                report(&status);
                if status.state == BuildState::Failed {
                    code = ExitCode::FAILURE;
                }
            }
        }

        if running.is_empty() {
            return Ok(code);
        }
        builds = running;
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

        let bytes = archive_context(src.path(), Path::new("goldboot.ron"), None)?;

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

        let bytes = archive_context(src.path(), Path::new("goldboot.ron"), Some(b"decrypted"))?;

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

        // The config may be anywhere in the context
        let bytes = archive_context(
            src.path(),
            Path::new("nested/goldboot.ron"),
            Some(b"decrypted"),
        )?;
        let dst = tempfile::tempdir()?;
        tar::Archive::new(bytes.as_slice()).unpack(dst.path())?;
        assert_eq!(
            std::fs::read_to_string(dst.path().join("goldboot.ron"))?,
            "encrypted"
        );
        assert_eq!(
            std::fs::read_to_string(dst.path().join("nested/goldboot.ron"))?,
            "decrypted"
        );
        Ok(())
    }

    #[test]
    fn configs_are_located_in_their_context() -> Result<()> {
        let src = tempfile::tempdir()?;
        std::fs::create_dir_all(src.path().join("hosts/one"))?;
        std::fs::write(src.path().join("goldboot.ron"), "config")?;
        std::fs::write(src.path().join("hosts/one/image.ron"), "config")?;

        assert_eq!(
            config_in_context(src.path(), &src.path().join("goldboot.ron"))?,
            "goldboot.ron"
        );
        assert_eq!(
            config_in_context(src.path(), &src.path().join("hosts/../hosts/one/image.ron"))?,
            "hosts/one/image.ron"
        );

        let error = config_in_context(
            &src.path().join("hosts/one"),
            &src.path().join("goldboot.ron"),
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("outside the context directory"), "{error}");
        Ok(())
    }

    #[test]
    fn archive_context_skips_what_git_ignores() -> Result<()> {
        let src = tempfile::tempdir()?;
        let git = |args: &[&str]| {
            Command::new("git")
                .arg("-C")
                .arg(src.path())
                .args(args)
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .is_ok_and(|status| status.success())
        };
        if !git(&["init"]) {
            // Nothing to test where there's no git
            return Ok(());
        }

        std::fs::create_dir_all(src.path().join("nested/build"))?;
        std::fs::write(
            src.path().join(".gitignore"),
            "secret\nbuild/\nresult\n*.ron\n",
        )?;
        std::fs::write(src.path().join("goldboot.ron"), "config")?;
        std::fs::write(src.path().join("other.ron"), "ignored")?;
        std::fs::write(src.path().join("secret"), "ignored")?;
        std::fs::write(src.path().join("untracked"), "kept")?;
        std::fs::write(src.path().join("nested/secret"), "ignored")?;
        std::fs::write(src.path().join("nested/file"), "kept")?;
        std::fs::write(src.path().join("nested/build/output"), "ignored")?;
        // A link out of the context, as `nix build` leaves behind
        let outside = tempfile::tempdir()?;
        std::fs::write(outside.path().join("output"), "ignored")?;
        std::os::unix::fs::symlink(outside.path(), src.path().join("result"))?;

        let bytes = archive_context(src.path(), Path::new("goldboot.ron"), None)?;

        let dst = tempfile::tempdir()?;
        tar::Archive::new(bytes.as_slice()).unpack(dst.path())?;
        let mut files: Vec<String> = Vec::new();
        for path in [
            ".gitignore",
            "goldboot.ron",
            "nested/build",
            "nested/file",
            "nested/secret",
            "other.ron",
            "result",
            "secret",
            "untracked",
        ] {
            if dst.path().join(path).exists() {
                files.push(path.to_string());
            }
        }
        // The config is sent even where git ignores it
        assert_eq!(
            files,
            [".gitignore", "goldboot.ron", "nested/file", "untracked"]
        );
        Ok(())
    }
}
