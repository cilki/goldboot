use crate::cli::build_view::BuildView;
use crate::config::{CONFIG_FILE_NAME, ConfigPath};
use crate::registry::{
    Client,
    protocol::{BuildState, BuildStatus},
};
use anyhow::{Context, Result, bail};
use console::style;
use std::{
    collections::HashSet,
    ffi::OsStr,
    io::ErrorKind,
    os::unix::ffi::OsStrExt,
    path::{Path, PathBuf},
    process::{Command, ExitCode, Stdio},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    time::Duration,
};
use tracing::debug;
use walkdir::WalkDir;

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
        client,
        builds
            .into_iter()
            .map(|build| Followed {
                id: build.id,
                label: several.then_some(build.name),
                offset: 0,
            })
            .collect(),
        registry,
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
/// the directory isn't in a git work tree (or there's no git to ask). Those in
/// repositories further down, and behind links, aren't listed.
fn git_ignored(dir: &Path) -> Result<Vec<PathBuf>> {
    let listed = Command::new("git")
        .arg("-C")
        .arg(dir)
        // An ignored directory is listed once, rather than each of its files
        .args(["ls-files", "-z", "--others", "--ignored"])
        .args(["--exclude-standard", "--directory"])
        // The error looked for below is translated otherwise
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .output();
    let output = match listed {
        Ok(output) => output,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e).context("Failed to run git"),
    };
    if !output.status.success() {
        let error = String::from_utf8_lossy(&output.stderr);
        if error.contains("not a git repository (or any") {
            return Ok(Vec::new());
        }
        // Going on would upload the files that git ignores
        bail!(
            "git can't tell which files it ignores in {}: {}",
            dir.display(),
            error.trim()
        );
    }
    Ok(output
        .stdout
        .split(|byte| *byte == 0)
        // The directory itself, which was asked for even though it's ignored
        .filter(|path| !path.is_empty() && *path != b"./")
        .map(|path| PathBuf::from(OsStr::from_bytes(path)))
        .collect())
}

/// Pack a context directory into an uncompressed tar archive, skipping `.git`
/// and what git ignores (build results, files kept out of the repository
/// because they're secret). Symlinks are followed so the registry receives
/// real files. What can't be sent as one (sockets, links to nothing) or has no
/// end (links to a directory they're in) is left out. `config` is the config
/// file's path in the directory, and `decrypted` the content archived in place
/// of its own.
fn archive_context(dir: &Path, config: &Path, decrypted: Option<&[u8]>) -> Result<Vec<u8>> {
    let mut ignored: HashSet<PathBuf> = git_ignored(dir)?.into_iter().collect();

    let name_of = |path: &Path| path.strip_prefix(dir).unwrap_or(path).to_path_buf();
    let skipped = |name: &Path, ignored: &HashSet<PathBuf>| {
        name.ends_with(".git")
            // A build can't do without its config, which may be in a directory
            // that's ignored as a whole
            || !config.starts_with(name) && name.ancestors().any(|path| ignored.contains(path))
    };
    let leave_out = |path: &Path, reason: &str| {
        eprintln!(
            "Leaving {} out of the build context: {reason}",
            path.display()
        )
    };

    let mut archive = tar::Builder::new(Vec::new());
    let mut entries = WalkDir::new(dir)
        .min_depth(1)
        .follow_links(true)
        .into_iter();
    while let Some(entry) = entries.next() {
        let entry = match entry {
            Ok(entry) => entry,
            Err(e) => {
                match e.path() {
                    Some(path) if skipped(&name_of(path), &ignored) => {}
                    Some(path) if e.loop_ancestor().is_some() => {
                        leave_out(path, "it's a link to a directory it's in")
                    }
                    // Emacs keeps a link to nothing next to a file with
                    // unsaved changes
                    Some(path)
                        if path.is_symlink()
                            && e.io_error().map(|e| e.kind()) == Some(ErrorKind::NotFound) =>
                    {
                        leave_out(path, "it's a link to nothing")
                    }
                    _ => return Err(e.into()),
                }
                continue;
            }
        };
        let path = entry.path();
        let name = name_of(path);
        if skipped(&name, &ignored) {
            if entry.file_type().is_dir() {
                entries.skip_current_dir();
            }
            continue;
        }
        if entry.file_type().is_dir() {
            // git looks neither into other repositories (submodules) nor
            // behind links
            if entry.path_is_symlink() || path.join(".git").exists() {
                ignored.extend(git_ignored(path)?.iter().map(|path| name.join(path)));
            }
            continue;
        }
        if let Some(content) = decrypted.filter(|_| name == config) {
            let mut header = tar::Header::new_gnu();
            header.set_size(content.len() as u64);
            header.set_mode(0o600);
            header.set_cksum();
            archive.append_data(&mut header, &name, content)
        } else if entry.file_type().is_file() {
            archive.append_path_with_name(path, &name)
        } else {
            leave_out(path, "it's not a regular file");
            Ok(())
        }
        .with_context(|| format!("archive {}", path.display()))?;
    }
    Ok(archive.into_inner()?)
}

/// Print a build's log from `offset` until it finishes or holds, then report
/// the outcome.
pub fn follow(
    client: Client,
    id: String,
    offset: usize,
    registry: &super::RegistryArgs,
) -> Result<ExitCode> {
    follow_all(
        client,
        vec![Followed {
            id,
            label: None,
            offset,
        }],
        registry,
    )
}

/// A build whose log is being printed.
#[derive(Clone)]
struct Followed {
    id: String,
    /// Printed ahead of each line of the log
    label: Option<String>,
    /// How much of the log has been printed
    offset: usize,
}

/// Set once the user has pressed Ctrl-C.
static INTERRUPTED: AtomicBool = AtomicBool::new(false);

extern "C" fn interrupted(_signal: libc::c_int) {
    INTERRUPTED.store(true, Ordering::Relaxed);
}

/// Print the logs of builds until each of them finishes or holds, reporting
/// the outcome of each as it does. Fails if any of them did. Ctrl-C ends it
/// early and leaves the builds running.
fn follow_all(
    client: Client,
    builds: Vec<Followed>,
    registry: &super::RegistryArgs,
) -> Result<ExitCode> {
    // SAFETY: the handler only stores to an atomic
    unsafe {
        let handler = interrupted as extern "C" fn(libc::c_int);
        libc::signal(libc::SIGINT, handler as libc::sighandler_t);
    }

    let mut code = ExitCode::SUCCESS;
    let mut view = BuildView::new(builds.len());
    let mut active: Vec<bool> = vec![true; builds.len()];

    // Requests are made on a thread of their own, so that a slow registry
    // holds up neither the status nor Ctrl-C
    let (updates_tx, updates) = mpsc::channel();
    let polled = builds.clone();
    std::thread::spawn(move || {
        if let Err(e) = poll(&client, polled, &updates_tx) {
            let _ = updates_tx.send(Err(e));
        }
    });

    loop {
        if INTERRUPTED.load(Ordering::Relaxed) {
            view.close();
            let running = builds.iter().zip(&active).filter(|(_, active)| **active);
            print!("{}", detached(running.map(|(build, _)| build), registry));
            // What a shell gives a process ended by SIGINT, so that a script
            // doesn't take the build for finished
            return Ok(ExitCode::from(128 + libc::SIGINT as u8));
        }

        match updates.recv_timeout(Duration::from_millis(100)) {
            Ok(update) => {
                let Update {
                    index,
                    status,
                    lines,
                } = update?;
                view.log(builds[index].label.as_deref(), &lines);
                if status.state != BuildState::Running {
                    active[index] = false;
                    view.remove(index);
                    view.print(&outcome(&status));
                    if status.state == BuildState::Failed {
                        code = ExitCode::FAILURE;
                    }
                } else {
                    view.update(index, status);
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => view.draw(),
            // Every build has been reported
            Err(mpsc::RecvTimeoutError::Disconnected) => return Ok(code),
        }
    }
}

/// News of the build at `index` of those being followed.
struct Update {
    index: usize,
    status: BuildStatus,
    /// What its log has gained since the last update
    lines: Vec<String>,
}

/// Send updates of builds until none of them is running.
fn poll(
    client: &Client,
    builds: Vec<Followed>,
    updates: &mpsc::Sender<Result<Update>>,
) -> Result<()> {
    let mut builds: Vec<(usize, Followed)> = builds.into_iter().enumerate().collect();
    loop {
        let mut running = Vec::new();
        for (index, mut build) in builds {
            // Check the state before draining the log so no trailing lines
            // are missed when the build stops between the two requests.
            let status = client
                .build_status(&build.id)
                .with_context(|| format!("Lost contact with build {}", build.id))?;

            let logs = client
                .build_logs(&build.id, build.offset)
                .with_context(|| format!("Failed to read the log of build {}", build.id))?;
            build.offset = logs.next;

            if status.state == BuildState::Running {
                running.push((index, build));
            }
            let update = Update {
                index,
                status,
                lines: logs.lines,
            };
            if updates.send(Ok(update)).is_err() {
                return Ok(());
            }
        }

        if running.is_empty() {
            return Ok(());
        }
        builds = running;
        std::thread::sleep(Duration::from_secs(1));
    }
}

/// What to tell someone who stops following builds that are still running.
fn detached<'a>(
    builds: impl Iterator<Item = &'a Followed>,
    registry: &super::RegistryArgs,
) -> String {
    let option = registry.option();
    builds
        .map(|Followed { id, label, .. }| {
            let image = match label {
                Some(label) => format!(" ({label})"),
                None => String::new(),
            };
            format!(
                "Detached from build {id}{image}, which is still running\n  \
                 Resume: goldboot vm logs --follow --build {id}{option}\n  \
                 Abort:  goldboot vm abort --build {id}{option}\n"
            )
        })
        .collect()
}

/// Summarize a build that is no longer running.
fn outcome(status: &BuildStatus) -> String {
    match status.state {
        BuildState::Running => format!(
            "Build {} is running (command {})",
            status.id, status.command
        ),
        BuildState::Succeeded => style(format!("Built {}:{}", status.name, status.tag))
            .green()
            .to_string(),
        BuildState::Failed => style(format!(
            "Build {} failed: {}",
            status.id,
            status.error.as_deref().unwrap_or("unknown error")
        ))
        .red()
        .to_string(),
        BuildState::Held => {
            let reason = status
                .hold
                .as_ref()
                .map(|h| h.reason.as_str())
                .unwrap_or("unknown reason");
            let held = style(format!(
                "Build {} is held at command {}: {}",
                status.id, status.command, reason
            ))
            .yellow();
            format!(
                "{held}\n\
                 Inspect it with `goldboot vm screenshot|text|serial`, drive it with \
                 `goldboot vm enter|input|key|wait-ocr`, then `goldboot vm continue` or \
                 `goldboot vm abort`."
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detaching_tells_how_to_resume() {
        let build = Followed {
            id: "abc".into(),
            label: Some("alpine".into()),
            offset: 3,
        };
        let registry = super::super::RegistryArgs {
            registry: "https://lan.example".into(),
            username: Some("me".into()),
            password: Some("hunter2".into()),
        };
        let message = detached([&build].into_iter(), &registry);
        assert!(message.contains("build abc (alpine)"), "{message}");
        assert!(
            message
                .contains("goldboot vm logs --follow --build abc --registry https://lan.example\n"),
            "{message}"
        );
        assert!(!message.contains("hunter2"), "{message}");
    }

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
    fn archive_context_leaves_out_what_is_no_file() -> Result<()> {
        use std::os::unix::{fs::symlink, net::UnixListener};

        let src = tempfile::tempdir()?;
        std::fs::write(src.path().join("goldboot.ron"), "config")?;
        std::fs::create_dir_all(src.path().join("nested"))?;
        std::fs::write(src.path().join("nested/file"), "kept")?;
        let _listener = UnixListener::bind(src.path().join("agent.sock"))?;
        symlink("me@host.1234:5678", src.path().join(".#goldboot.ron"))?;
        symlink("..", src.path().join("nested/parent"))?;
        // Not in itself, so it's sent twice
        symlink("nested", src.path().join("again"))?;

        let bytes = archive_context(src.path(), Path::new("goldboot.ron"), None)?;

        let mut files = tar::Archive::new(bytes.as_slice())
            .entries()?
            .map(|entry| Ok(entry?.path()?.display().to_string()))
            .collect::<Result<Vec<_>>>()?;
        files.sort();
        assert_eq!(files, ["again/file", "goldboot.ron", "nested/file"]);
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

    /// The names of the files in an archive of a context directory, sorted.
    fn archived(dir: &Path, config: &str) -> Result<Vec<String>> {
        let bytes = archive_context(dir, Path::new(config), None)?;
        let mut files = tar::Archive::new(bytes.as_slice())
            .entries()?
            .map(|entry| Ok(entry?.path()?.display().to_string()))
            .collect::<Result<Vec<_>>>()?;
        files.sort();
        Ok(files)
    }

    /// Make a git repository that ignores `secret` and `local/`, and has both.
    /// False where there's no git.
    fn repository(dir: &Path) -> Result<bool> {
        std::fs::create_dir_all(dir.join("local"))?;
        std::fs::write(dir.join(".gitignore"), "secret\nlocal/\n")?;
        std::fs::write(dir.join("file"), "kept")?;
        std::fs::write(dir.join("secret"), "ignored")?;
        std::fs::write(dir.join("local/goldboot.ron"), "config")?;
        std::fs::write(dir.join("local/secret"), "ignored")?;
        Ok(Command::new("git")
            .args(["init", "--quiet"])
            .arg(dir)
            .status()
            .is_ok_and(|status| status.success()))
    }

    #[test]
    fn archive_context_skips_what_nested_repositories_ignore() -> Result<()> {
        let src = tempfile::tempdir()?;
        if !repository(src.path())? {
            return Ok(());
        }
        repository(&src.path().join("nested"))?;
        std::fs::create_dir(src.path().join("dir"))?;
        std::fs::write(src.path().join("dir/file"), "kept")?;
        std::fs::write(src.path().join("dir/secret"), "ignored")?;
        std::os::unix::fs::symlink("dir", src.path().join("link"))?;

        assert_eq!(
            archived(src.path(), "goldboot.ron")?,
            [
                ".gitignore",
                "dir/file",
                "file",
                "link/file",
                "nested/.gitignore",
                "nested/file"
            ]
        );
        Ok(())
    }

    #[test]
    fn archive_context_keeps_a_config_in_an_ignored_directory() -> Result<()> {
        let src = tempfile::tempdir()?;
        if !repository(src.path())? {
            return Ok(());
        }
        assert_eq!(
            archived(src.path(), "local/goldboot.ron")?,
            [".gitignore", "file", "local/goldboot.ron"]
        );
        // As the context itself, an ignored directory is sent whole
        assert_eq!(
            archived(&src.path().join("local"), "goldboot.ron")?,
            ["goldboot.ron", "secret"]
        );
        Ok(())
    }

    #[test]
    fn archive_context_fails_when_git_does() -> Result<()> {
        let src = tempfile::tempdir()?;
        if !repository(src.path())? {
            return Ok(());
        }
        std::fs::write(src.path().join(".git/config"), "not a config")?;
        let error = archived(src.path(), "goldboot.ron")
            .unwrap_err()
            .to_string();
        assert!(error.contains("which files it ignores"), "{error}");
        Ok(())
    }
}
