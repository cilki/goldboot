//! MAC address → image mappings, persisted as JSON in the data directory.

use anyhow::{Context, Result, bail};
use goldboot::registry::protocol::PxeMappingEntry;
use goldboot_image::validate_ref_segment;
use std::{
    collections::HashMap,
    fs,
    path::{Path, PathBuf},
    sync::RwLock,
};

/// Normalize a MAC address to lowercase dash-separated form
/// (`aa-bb-cc-dd-ee-ff`). Accepts colon-, dash-, and Cisco dot-separated
/// forms as well as bare 12-digit hex.
pub fn normalize_mac(s: &str) -> Result<String> {
    let hex: String = s
        .chars()
        .filter(|c| !matches!(c, ':' | '-' | '.'))
        .collect();
    if hex.len() != 12 || !hex.chars().all(|c| c.is_ascii_hexdigit()) {
        bail!("invalid MAC address: '{s}'");
    }
    let hex = hex.to_ascii_lowercase();
    Ok(hex
        .as_bytes()
        .chunks(2)
        .map(|pair| std::str::from_utf8(pair).unwrap())
        .collect::<Vec<_>>()
        .join("-"))
}

/// In-memory MAC→image mapping table backed by
/// `<data_dir>/pxe-mappings.json`. Writes are persisted atomically
/// (temp file + rename, like `Storage::put`).
pub struct MappingStore {
    path: PathBuf,
    inner: RwLock<HashMap<String, PxeMappingEntry>>,
}

impl MappingStore {
    /// Load the store from the data directory; a missing file is an empty
    /// store.
    pub fn load(data_dir: &Path) -> Result<Self> {
        let path = data_dir.join("pxe-mappings.json");
        let map = if path.exists() {
            let bytes = fs::read(&path)
                .with_context(|| format!("read PXE mappings {}", path.display()))?;
            let entries: Vec<PxeMappingEntry> = serde_json::from_slice(&bytes)
                .with_context(|| format!("parse PXE mappings {}", path.display()))?;
            entries.into_iter().map(|e| (e.mac.clone(), e)).collect()
        } else {
            HashMap::new()
        };
        Ok(Self {
            path,
            inner: RwLock::new(map),
        })
    }

    pub fn get(&self, mac: &str) -> Option<PxeMappingEntry> {
        self.inner.read().unwrap().get(mac).cloned()
    }

    /// Insert or replace a mapping. The entry's MAC must already be
    /// normalized. Returns `true` when a new mapping was created (vs
    /// replacing an existing one).
    pub fn put(&self, entry: PxeMappingEntry) -> Result<bool> {
        validate_ref_segment(&entry.name).context("invalid image name")?;
        validate_ref_segment(&entry.tag).context("invalid image tag")?;
        let mac = normalize_mac(&entry.mac)?;
        if mac != entry.mac {
            bail!("MAC '{}' is not in normalized form", entry.mac);
        }

        let mut map = self.inner.write().unwrap();
        let created = map.insert(mac, entry).is_none();
        self.persist(&map)?;
        Ok(created)
    }

    /// Remove a mapping. Returns `true` if it existed.
    pub fn remove(&self, mac: &str) -> Result<bool> {
        let mut map = self.inner.write().unwrap();
        let existed = map.remove(mac).is_some();
        if existed {
            self.persist(&map)?;
        }
        Ok(existed)
    }

    /// All mappings, sorted by MAC.
    pub fn list(&self) -> Vec<PxeMappingEntry> {
        let mut entries: Vec<PxeMappingEntry> =
            self.inner.read().unwrap().values().cloned().collect();
        entries.sort_by(|a, b| a.mac.cmp(&b.mac));
        entries
    }

    fn persist(&self, map: &HashMap<String, PxeMappingEntry>) -> Result<()> {
        let mut entries: Vec<&PxeMappingEntry> = map.values().collect();
        entries.sort_by(|a, b| a.mac.cmp(&b.mac));
        let json = serde_json::to_vec_pretty(&entries)?;

        let tmp_path = self.path.with_extension("json.partial");
        fs::write(&tmp_path, &json)
            .with_context(|| format!("write {}", tmp_path.display()))?;
        fs::rename(&tmp_path, &self.path)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn normalize_mac_accepts_common_forms() {
        for input in [
            "AA:BB:CC:DD:EE:FF",
            "aa-bb-cc-dd-ee-ff",
            "aabb.ccdd.eeff",
            "AABBCCDDEEFF",
        ] {
            assert_eq!(normalize_mac(input).unwrap(), "aa-bb-cc-dd-ee-ff");
        }
    }

    #[test]
    fn normalize_mac_rejects_garbage() {
        for input in ["", "aa:bb:cc:dd:ee", "aa:bb:cc:dd:ee:ff:00", "zz:bb:cc:dd:ee:ff", "../../x"] {
            assert!(normalize_mac(input).is_err(), "should reject '{input}'");
        }
    }

    fn entry(mac: &str, name: &str) -> PxeMappingEntry {
        PxeMappingEntry {
            mac: mac.to_string(),
            name: name.to_string(),
            tag: "v1".to_string(),
            cmdline: None,
        }
    }

    #[test]
    fn store_round_trip_and_persistence() -> Result<()> {
        let dir = tempdir()?;
        let store = MappingStore::load(dir.path())?;
        assert!(store.put(entry("aa-bb-cc-dd-ee-ff", "alpine"))?);
        assert!(!store.put(entry("aa-bb-cc-dd-ee-ff", "debian"))?);
        assert_eq!(store.get("aa-bb-cc-dd-ee-ff").unwrap().name, "debian");

        // A fresh load sees the persisted state
        let reloaded = MappingStore::load(dir.path())?;
        assert_eq!(reloaded.list().len(), 1);
        assert_eq!(reloaded.get("aa-bb-cc-dd-ee-ff").unwrap().name, "debian");

        assert!(reloaded.remove("aa-bb-cc-dd-ee-ff")?);
        assert!(!reloaded.remove("aa-bb-cc-dd-ee-ff")?);
        assert!(MappingStore::load(dir.path())?.list().is_empty());
        Ok(())
    }

    #[test]
    fn store_rejects_invalid_refs_and_unnormalized_macs() -> Result<()> {
        let dir = tempdir()?;
        let store = MappingStore::load(dir.path())?;
        assert!(store.put(entry("aa-bb-cc-dd-ee-ff", "../evil")).is_err());
        assert!(store.put(entry("AA:BB:CC:DD:EE:FF", "alpine")).is_err());
        Ok(())
    }
}
