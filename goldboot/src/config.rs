use anyhow::{Result, bail};
use std::{
    fmt::Display,
    path::{Path, PathBuf},
};

/// Represents a builder configuration file path.
///
/// Two filename conventions are supported in the project directory:
///
/// - `goldboot.ron` — name-less. The image name must be supplied by the
///   caller (`--name` on `goldboot build`).
/// - `<name>.goldboot.ron` — name baked into the filename. The image
///   name is inferred and `--name` becomes optional.
#[derive(Clone, Debug)]
pub struct ConfigPath {
    path: PathBuf,
    /// Image name parsed out of the filename, if it was of the form
    /// `<name>.goldboot.ron`.
    inferred_name: Option<String>,
}

impl Default for ConfigPath {
    fn default() -> Self {
        ConfigPath {
            path: PathBuf::from("./goldboot.ron"),
            inferred_name: None,
        }
    }
}

impl ConfigPath {
    /// Locate a builder configuration file in the given directory.
    ///
    /// Accepts either `<dir>/goldboot.ron` or `<dir>/<name>.goldboot.ron`.
    /// If both forms are present in the same directory, returns an error:
    /// the user must pick one. If only the named form is present, the
    /// name is exposed via [`Self::inferred_name`].
    pub fn from_dir(dir: impl AsRef<Path>) -> Result<Option<ConfigPath>> {
        let dir = dir.as_ref();
        let read = match std::fs::read_dir(dir) {
            Ok(r) => r,
            Err(_) => return Ok(None),
        };

        let mut bare: Option<PathBuf> = None;
        let mut named: Vec<(PathBuf, String)> = Vec::new();
        for entry in read.flatten() {
            let path = entry.path();
            let filename_owned = match path.file_name().and_then(|n| n.to_str()) {
                Some(s) => s.to_string(),
                None => continue,
            };
            if filename_owned == "goldboot.ron" {
                bare = Some(path);
            } else if let Some(stem) = filename_owned.strip_suffix(".goldboot.ron") {
                if !stem.is_empty() && stem != "." {
                    named.push((path, stem.to_string()));
                }
            }
        }

        if named.len() > 1 {
            let names: Vec<String> = named.iter().map(|(p, _)| p.display().to_string()).collect();
            bail!(
                "multiple `<name>.goldboot.ron` files in {}: {}. Keep only one.",
                dir.display(),
                names.join(", "),
            );
        }
        match (named.pop(), bare) {
            (Some((p, name)), None) => Ok(Some(ConfigPath {
                path: p,
                inferred_name: Some(name),
            })),
            (None, Some(p)) => Ok(Some(ConfigPath {
                path: p,
                inferred_name: None,
            })),
            (Some(_), Some(_)) => bail!(
                "both `goldboot.ron` and `<name>.goldboot.ron` exist in {}; keep only one",
                dir.display()
            ),
            (None, None) => Ok(None),
        }
    }

    /// Build a `ConfigPath` for an explicit file path (used by `init`).
    /// The inferred name is taken from the filename when it ends in
    /// `.goldboot.ron`.
    pub fn with_path(path: PathBuf) -> Self {
        let inferred_name = path
            .file_name()
            .and_then(|n| n.to_str())
            .and_then(|s| s.strip_suffix(".goldboot.ron"))
            .filter(|s| !s.is_empty() && *s != ".")
            .map(|s| s.to_string());
        ConfigPath {
            path,
            inferred_name,
        }
    }

    /// Return the directory containing this config file.
    pub fn context_dir(&self) -> PathBuf {
        self.path
            .parent()
            .expect("config path has no parent")
            .to_path_buf()
    }

    /// The image name parsed from a `<name>.goldboot.ron` filename, if any.
    pub fn inferred_name(&self) -> Option<&str> {
        self.inferred_name.as_deref()
    }

    /// The path of the configuration file itself.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Write a new Ron configuration file from already-serialized elements
    /// (each a `TypeName(...)` struct): a bare struct for a single element or
    /// a top-level list for several.
    pub fn write(&self, elements: &[String]) -> Result<()> {
        let ron_content = if elements.len() == 1 {
            elements[0].clone()
        } else {
            format!("[\n{}\n]", elements.join(",\n"))
        };

        std::fs::write(&self.path, ron_content.as_bytes())?;
        Ok(())
    }
}

impl Display for ConfigPath {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.path.to_string_lossy().fmt(f)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn infers_name_from_filename() -> Result<()> {
        let dir = tempfile::tempdir()?;
        std::fs::write(dir.path().join("alpine.goldboot.ron"), "AlpineLinux()")?;

        let config = ConfigPath::from_dir(dir.path())?.expect("config not found");
        assert_eq!(config.inferred_name(), Some("alpine"));
        assert_eq!(config.context_dir(), dir.path());
        Ok(())
    }

    #[test]
    fn rejects_ambiguous_configs() -> Result<()> {
        let dir = tempfile::tempdir()?;
        std::fs::write(dir.path().join("goldboot.ron"), "AlpineLinux()")?;
        std::fs::write(dir.path().join("alpine.goldboot.ron"), "AlpineLinux()")?;

        assert!(ConfigPath::from_dir(dir.path()).is_err());
        Ok(())
    }

    #[test]
    fn writes_single_and_multiple_elements() -> Result<()> {
        let dir = tempfile::tempdir()?;

        let single = ConfigPath::with_path(dir.path().join("one.goldboot.ron"));
        single.write(&["AlpineLinux()".to_string()])?;
        assert_eq!(std::fs::read_to_string(single.path())?, "AlpineLinux()");

        let multiple = ConfigPath::with_path(dir.path().join("two.goldboot.ron"));
        multiple.write(&["AlpineLinux()".to_string(), "Debian()".to_string()])?;
        assert_eq!(
            std::fs::read_to_string(multiple.path())?,
            "[\nAlpineLinux(),\nDebian()\n]"
        );
        Ok(())
    }
}
