use anyhow::Result;
use std::{
    fmt::Display,
    path::{Path, PathBuf},
};

/// The name of the configuration file in a context directory. The images it
/// defines are named by their elements, not by the file.
pub const CONFIG_FILE_NAME: &str = "goldboot.ron";

/// Represents a builder configuration file path.
#[derive(Clone, Debug)]
pub struct ConfigPath {
    path: PathBuf,
}

impl ConfigPath {
    /// The configuration file of the given directory, whether or not it
    /// exists yet.
    pub fn in_dir(dir: impl AsRef<Path>) -> ConfigPath {
        ConfigPath {
            path: dir.as_ref().join(CONFIG_FILE_NAME),
        }
    }

    /// Locate the configuration file in the given directory.
    pub fn from_dir(dir: impl AsRef<Path>) -> Option<ConfigPath> {
        Some(Self::in_dir(dir)).filter(|config| config.path.is_file())
    }

    /// The configuration file at the given path, whatever it's called.
    pub fn from_file(path: impl AsRef<Path>) -> Option<ConfigPath> {
        Some(ConfigPath {
            path: path.as_ref().to_path_buf(),
        })
        .filter(|config| config.path.is_file())
    }

    /// Return the directory containing this config file.
    pub fn context_dir(&self) -> PathBuf {
        self.path
            .parent()
            .expect("config path has no parent")
            .to_path_buf()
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
    fn only_goldboot_ron_is_a_config() -> Result<()> {
        let dir = tempfile::tempdir()?;
        assert!(ConfigPath::from_dir(dir.path()).is_none());

        // The file name no longer carries the image name
        std::fs::write(dir.path().join("alpine.goldboot.ron"), "AlpineLinux()")?;
        assert!(ConfigPath::from_dir(dir.path()).is_none());

        std::fs::write(dir.path().join("goldboot.ron"), "AlpineLinux()")?;
        let config = ConfigPath::from_dir(dir.path()).expect("config not found");
        assert_eq!(config.path(), dir.path().join("goldboot.ron"));
        assert_eq!(config.context_dir(), dir.path());
        Ok(())
    }

    #[test]
    fn writes_single_and_multiple_elements() -> Result<()> {
        let one = tempfile::tempdir()?;
        let single = ConfigPath::in_dir(one.path());
        single.write(&["AlpineLinux()".to_string()])?;
        assert_eq!(std::fs::read_to_string(single.path())?, "AlpineLinux()");

        let two = tempfile::tempdir()?;
        let multiple = ConfigPath::in_dir(two.path());
        multiple.write(&["AlpineLinux()".to_string(), "Debian()".to_string()])?;
        assert_eq!(
            std::fs::read_to_string(multiple.path())?,
            "[\nAlpineLinux(),\nDebian()\n]"
        );
        Ok(())
    }
}
