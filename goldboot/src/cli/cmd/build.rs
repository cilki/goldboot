use crate::config::ConfigPath;
use crate::registry::{
    Client,
    protocol::{BuildState, BuildStatus},
};
use anyhow::{Context, Result};
use std::{path::Path, process::ExitCode, time::Duration};
use tracing::{debug, error};

pub fn run(cmd: super::Commands, registry: &super::RegistryArgs) -> ExitCode {
    match cmd {
        super::Commands::Build {
            hold,
            clean,
            detach,
            tag,
            name,
            path,
        } => {
            let config_path = match ConfigPath::from_dir(&path) {
                Ok(Some(p)) => {
                    debug!("Found config at {}", p);
                    p
                }
                Ok(None) => {
                    error!("No goldboot.ron or <name>.goldboot.ron found in {}", &path);
                    return ExitCode::FAILURE;
                }
                Err(e) => {
                    error!("Failed to locate config file: {e}");
                    return ExitCode::FAILURE;
                }
            };

            let resolved_name = match (name, config_path.inferred_name()) {
                (Some(cli), _) => cli,
                (None, Some(inferred)) => inferred.to_string(),
                (None, None) => {
                    error!(
                        "Image name required: pass --name, or rename `goldboot.ron` to `<name>.goldboot.ron`"
                    );
                    return ExitCode::FAILURE;
                }
            };

            if let Err(e) = goldboot_image::validate_ref_segment(&resolved_name) {
                error!("Invalid image name '{resolved_name}': {e}");
                return ExitCode::FAILURE;
            }

            let context = match archive_context(&config_path.context_dir()) {
                Ok(c) => c,
                Err(e) => {
                    error!("Failed to archive the context directory: {e:#}");
                    return ExitCode::FAILURE;
                }
            };

            let client = match registry.client() {
                Ok(c) => c,
                Err(e) => {
                    error!("Bad registry address: {e}");
                    return ExitCode::FAILURE;
                }
            };

            let build = match client.start_build(
                Some(&resolved_name),
                tag.as_deref(),
                hold,
                clean,
                context,
            ) {
                Ok(b) => b,
                Err(e) => {
                    error!("Failed to start build: {e:#}");
                    return ExitCode::FAILURE;
                }
            };
            println!("Started build {} ({}:{})", build.id, build.name, build.tag);

            if detach {
                return ExitCode::SUCCESS;
            }
            follow(&client, &build.id, 0)
        }
        _ => panic!(),
    }
}

/// Pack a context directory into an uncompressed tar archive, skipping
/// `.git`. Symlinks are followed so the registry receives real files.
fn archive_context(dir: &Path) -> Result<Vec<u8>> {
    let mut archive = tar::Builder::new(Vec::new());
    archive.follow_symlinks(true);
    append_dir(&mut archive, dir, Path::new(""))?;
    Ok(archive.into_inner()?)
}

fn append_dir(archive: &mut tar::Builder<Vec<u8>>, dir: &Path, prefix: &Path) -> Result<()> {
    for entry in std::fs::read_dir(dir).with_context(|| format!("read {}", dir.display()))? {
        let entry = entry?;
        if entry.file_name() == ".git" {
            continue;
        }
        let name = prefix.join(entry.file_name());
        // `is_dir` follows symlinks, so a symlinked directory is included
        if entry.path().is_dir() {
            append_dir(archive, &entry.path(), &name)?;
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
pub fn follow(client: &Client, id: &str, mut offset: usize) -> ExitCode {
    loop {
        // Check the state before draining the log so no trailing lines are
        // missed when the build stops between the two requests.
        let status = match client.build_status(id) {
            Ok(s) => s,
            Err(e) => {
                error!("Lost contact with build {id}: {e:#}");
                return ExitCode::FAILURE;
            }
        };

        match client.build_logs(id, offset) {
            Ok(logs) => {
                for line in &logs.lines {
                    println!("{line}");
                }
                offset = logs.next;
            }
            Err(e) => {
                error!("Failed to read the log of build {id}: {e:#}");
                return ExitCode::FAILURE;
            }
        }

        if status.state != BuildState::Running {
            return report(&status);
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

        let bytes = archive_context(src.path())?;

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
}
