//! Parses the `goldboot.ron` of an uploaded build context into OS elements.

use anyhow::{Result, anyhow};
use goldboot::config::ConfigPath;
use ron::value::RawValue;

use crate::builder::os::{OsConfig, os_config_from_ron};

/// Read and deserialize the Ron configuration file. Returns the list of OS
/// elements; the file contains no top-level wrapper.
pub fn load(config: &ConfigPath) -> Result<Vec<OsConfig>> {
    let content = std::fs::read_to_string(config.path())?;
    let invalid = |e| anyhow!("invalid {}: {e}", config.path().display());

    // Elements are kept as raw text rather than `ron::Value`, which would
    // discard the struct name the OS type is told apart by. Trimming drops
    // the comments around them too.
    let document = RawValue::from_ron(&content).map_err(invalid)?.trim();
    if document.get_ron().starts_with('[') {
        // Top-level list of OsConfigs.
        let items: Vec<&RawValue> = document.into_rust().map_err(invalid)?;
        items
            .iter()
            .map(|item| os_config_from_ron(item.trim().get_ron()))
            .collect()
    } else {
        // Single OsConfig.
        Ok(vec![os_config_from_ron(document.get_ron())?])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn load_multiboot_config() -> Result<()> {
        let dir = tempfile::tempdir()?;
        std::fs::write(
            dir.path().join("alpine-alloy.goldboot.ron"),
            r#"// Two Alpines side by side
[
    // The first element
    AlpineLinux(
        minimum_size: MinimumSize("8G"),
        hostname: Hostname("alpine-one"),
    ),
    /* The second element */
    AlpineLinux(
        minimum_size: MinimumSize("8G"),
        hostname: Hostname("alpine-two"),
        users: UnixUsers([UnixUser(username: "root", password: Plaintext("a)b]c"))]),
    ),
]"#,
        )?;

        let config = ConfigPath::from_dir(dir.path())?.expect("config not found");
        assert_eq!(config.inferred_name(), Some("alpine-alloy"));

        let elements = load(&config)?;
        assert_eq!(elements.len(), 2);
        for element in &elements {
            assert_eq!(element.0.os_name(), "AlpineLinux");
            assert!(element.0.os_alloy());
            assert_eq!(element.0.os_minimum_size(), 8_000_000_000);
        }
        // Only the second element lists its users, and so has a root password
        assert!(elements[0].0.os_validate().is_err());
        assert_eq!(elements[1].0.os_secrets(), ["a)b]c"]);
        elements[1].0.os_validate()?;
        Ok(())
    }
}
