//! Parses the `goldboot.ron` of an uploaded build context into OS elements.

use anyhow::{Result, anyhow, bail};
use goldboot::config::ConfigPath;

use crate::builder::os::{OsConfig, os_config_from_ron};

/// Read and deserialize the Ron configuration file. Returns the list of OS
/// elements; the file contains no top-level wrapper.
pub fn load(config: &ConfigPath) -> Result<Vec<OsConfig>> {
    let content = std::fs::read_to_string(config.path())?;
    let trimmed = content.trim();

    if trimmed.starts_with('[') {
        // Top-level list of OsConfigs.
        let values: Vec<ron::Value> = ron::from_str(trimmed)
            .map_err(|e| anyhow!("invalid {}: {e}", config.path().display()))?;
        let element_strs = extract_top_level_list_items(trimmed)?;
        if element_strs.len() != values.len() {
            bail!(
                "internal: parsed {} elements but extracted {} from text",
                values.len(),
                element_strs.len()
            );
        }
        return element_strs
            .iter()
            .map(|s| os_config_from_ron(s))
            .collect::<Result<Vec<_>>>();
    }

    // Single OsConfig.
    Ok(vec![os_config_from_ron(trimmed)?])
}

/// Split the items of a top-level `[ItemA(..), ItemB(..), ...]` list,
/// preserving each item's leading struct name (which `ron::Value` would
/// discard).
fn extract_top_level_list_items(src: &str) -> Result<Vec<String>> {
    let bytes = src.as_bytes();
    let mut i = 0;
    while i < bytes.len() && (bytes[i] as char).is_whitespace() {
        i += 1;
    }
    if i >= bytes.len() || bytes[i] != b'[' {
        bail!("expected `[` at start of list");
    }
    i += 1;

    let mut out = Vec::new();
    let mut depth = 0i32;
    let mut start: Option<usize> = None;
    while i < bytes.len() {
        let c = bytes[i] as char;
        match c {
            '(' | '[' | '{' => {
                if depth == 0 && start.is_none() && !c.is_whitespace() {
                    start = Some(find_token_start(bytes, i));
                }
                depth += 1;
            }
            ')' | ']' | '}' => {
                depth -= 1;
                if depth == 0 {
                    if let Some(s) = start.take() {
                        out.push(src[s..=i].to_string());
                    }
                } else if depth < 0 {
                    return Ok(out);
                }
            }
            ',' if depth == 0 => {}
            _ => {
                if depth == 0 && start.is_none() && !c.is_whitespace() {
                    start = Some(find_token_start(bytes, i));
                }
            }
        }
        i += 1;
    }
    bail!("unterminated list")
}

fn find_token_start(bytes: &[u8], i: usize) -> usize {
    let mut j = i;
    while j > 0 {
        let prev = bytes[j - 1] as char;
        if prev.is_ascii_alphanumeric() || prev == '_' {
            j -= 1;
        } else {
            break;
        }
    }
    j
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn load_multiboot_config() -> Result<()> {
        let dir = tempfile::tempdir()?;
        std::fs::write(
            dir.path().join("alpine-alloy.goldboot.ron"),
            r#"[
    AlpineLinux(
        minimum_size: MinimumSize("8G"),
        hostname: Hostname("alpine-one"),
    ),
    AlpineLinux(
        minimum_size: MinimumSize("8G"),
        hostname: Hostname("alpine-two"),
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
        Ok(())
    }
}
