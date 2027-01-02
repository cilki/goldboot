use std::{
    fmt::Display,
    io::ErrorKind,
    path::{Path, PathBuf},
};

use crate::builder::prompt::Prompt;
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

/// A path to a file or directory of the build context, relative to the
/// config it's written in. It can lead out of the config's directory with
/// `..`, but not out of the context.
#[derive(Clone, Serialize, Deserialize, Debug, PartialEq, Eq)]
#[serde(try_from = "PathBuf", into = "PathBuf")]
pub struct ContextPath(PathBuf);

impl ContextPath {
    /// Check the form of a path. Whether it stays in the context depends on
    /// where the config is in it, which [`Self::resolve`] checks.
    pub fn new(path: impl Into<PathBuf>) -> Result<Self> {
        let path = path.into();
        if path.as_os_str().is_empty() {
            bail!("a path into the build context can't be empty");
        }
        if path.has_root() {
            bail!(
                "'{}' is an absolute path, but only files of the build context can be used; \
                 write their paths relative to the config",
                path.display()
            );
        }
        Ok(Self(path))
    }

    /// The path as the config has it.
    pub fn as_path(&self) -> &Path {
        &self.0
    }

    /// Where the path leads in the build context at `context_root`, for a
    /// config in `context_dir`. Links are followed, and what they lead to
    /// has to be in the context too.
    ///
    /// Pre-steps may create what a path names, so this is only called once
    /// the path is needed.
    pub fn resolve(&self, context_root: &Path, context_dir: &Path) -> Result<PathBuf> {
        let root = context_root
            .canonicalize()
            .context("failed to find the build context")?;
        let path = match context_dir.join(&self.0).canonicalize() {
            Ok(path) => path,
            Err(e) if e.kind() == ErrorKind::NotFound => bail!(
                "there is no '{self}' in the build context (its path is relative to the config)"
            ),
            Err(e) => {
                return Err(e)
                    .with_context(|| format!("failed to find '{self}' in the build context"));
            }
        };
        if !path.starts_with(&root) {
            bail!(
                "'{self}' is not in the build context; build from a directory that holds both \
                 it and the config, with `goldboot build -f <config>`"
            );
        }
        Ok(path)
    }
}

impl TryFrom<PathBuf> for ContextPath {
    type Error = anyhow::Error;

    fn try_from(path: PathBuf) -> Result<Self> {
        Self::new(path)
    }
}

impl From<ContextPath> for PathBuf {
    fn from(path: ContextPath) -> Self {
        path.0
    }
}

impl Display for ContextPath {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0.display())
    }
}

impl Prompt for ContextPath {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_are_relative() {
        for path in ["a", "./a", "a/b.json", "../a", "a/../b", ".", ".."] {
            assert!(ContextPath::new(path).is_ok(), "{path}");
        }
        for path in ["", "/", "/etc/passwd"] {
            assert!(ContextPath::new(path).is_err(), "{path}");
        }
    }

    /// A config can't have a path that `new` would refuse.
    #[test]
    fn paths_are_checked_when_a_config_is_read() -> Result<()> {
        let parse = |ron: &str| roniker::ron_options().from_str::<ContextPath>(ron);

        let path = parse(r#""files/motd""#)?;
        assert_eq!(path.as_path(), Path::new("files/motd"));
        // And is written the way it's read
        let ron = roniker::ron_options().to_string(&path)?;
        assert_eq!(parse(&ron)?, path);

        let error = parse(r#""/etc/passwd""#).unwrap_err().to_string();
        assert!(error.contains("absolute path"), "{error}");
        assert!(parse(r#""""#).is_err());
        Ok(())
    }

    #[test]
    fn paths_stay_in_the_context() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path().join("context");
        let host = root.join("hosts/one");
        std::fs::create_dir_all(&host)?;
        std::fs::write(root.join("shared"), "")?;
        std::fs::write(host.join("file"), "")?;
        std::fs::write(dir.path().join("outside"), "")?;
        std::os::unix::fs::symlink("file", host.join("link"))?;
        std::os::unix::fs::symlink("../../../outside", host.join("link-out"))?;
        std::os::unix::fs::symlink("nothing", host.join("link-nowhere"))?;

        let resolve = |path: &str| ContextPath::new(path)?.resolve(&root, &host);
        let root = root.canonicalize()?;

        for (path, resolved) in [
            ("file", "hosts/one/file"),
            ("./file", "hosts/one/file"),
            ("link", "hosts/one/file"),
            ("../../shared", "shared"),
            // Out of the context and back in
            ("../../../context/shared", "shared"),
            (".", "hosts/one"),
            ("../..", ""),
        ] {
            assert_eq!(resolve(path)?, root.join(resolved), "{path}");
        }

        for (path, message) in [
            ("missing", "there is no 'missing'"),
            ("link-nowhere", "there is no 'link-nowhere'"),
            (
                "../../../outside",
                "'../../../outside' is not in the build context",
            ),
            ("link-out", "'link-out' is not in the build context"),
            ("../../..", "'../../..' is not in the build context"),
        ] {
            let error = resolve(path).unwrap_err().to_string();
            assert!(error.contains(message), "{path}: {error}");
        }
        Ok(())
    }
}
