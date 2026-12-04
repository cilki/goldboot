//! The parts of the registry's `/v1` responses the UI shows, and how it shows
//! them.
//!
//! These mirror `goldboot::registry::protocol`, which can't be used directly
//! because the `goldboot` crate doesn't build for wasm. Only the fields the UI
//! needs are declared; serde ignores the rest.

use serde::Deserialize;

#[derive(Deserialize, Debug, Clone, PartialEq)]
pub struct ImageList {
    pub images: Vec<Image>,
}

#[derive(Deserialize, Debug, Clone, PartialEq)]
pub struct Image {
    pub name: String,
    pub tag: String,
    /// Decompressed size in bytes
    pub size: u64,
    pub arch: String,
    /// Creation time (Unix seconds)
    pub timestamp: u64,
}

#[derive(Deserialize, Debug, Clone, PartialEq)]
pub struct BuildList {
    pub builds: Vec<Build>,
}

#[derive(Deserialize, Debug, Clone, PartialEq)]
pub struct Build {
    pub id: String,
    pub name: String,
    pub tag: String,
    pub state: BuildState,
    pub command: usize,
    pub hold: Option<Hold>,
    pub error: Option<String>,
    #[serde(default)]
    pub cpu_usage: Option<f32>,
}

#[derive(Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum BuildState {
    Running,
    Held,
    Succeeded,
    Failed,
}

#[derive(Deserialize, Debug, Clone, PartialEq)]
pub struct Hold {
    pub reason: String,
}

impl Build {
    pub fn image(&self) -> String {
        format!("{}:{}", self.name, self.tag)
    }

    /// Whether the build still has a VM, whose screen is worth refreshing.
    pub fn is_active(&self) -> bool {
        matches!(self.state, BuildState::Running | BuildState::Held)
    }

    pub fn state_label(&self) -> &'static str {
        match self.state {
            BuildState::Running => "running",
            BuildState::Held => "held",
            BuildState::Succeeded => "succeeded",
            BuildState::Failed => "failed",
        }
    }

    /// What the build is doing, or why it stopped.
    pub fn detail(&self) -> String {
        match (&self.error, &self.hold) {
            (Some(error), _) => format!("Error: {error}"),
            (None, Some(hold)) => format!("Held: {}", hold.reason),
            (None, None) if self.is_active() && self.command > 0 => {
                format!("Running command {}", self.command)
            }
            _ => String::new(),
        }
    }

    pub fn cpu_label(&self) -> String {
        match self.cpu_usage {
            Some(cpu) => format!("{cpu:.0}%"),
            None => "-".into(),
        }
    }
}

impl Image {
    /// The table columns: image, architecture, size, created.
    pub fn columns(&self) -> [String; 4] {
        [
            format!("{}:{}", self.name, self.tag),
            self.arch.clone(),
            format_size(self.size),
            format_timestamp(self.timestamp),
        ]
    }
}

/// Bytes in binary units, e.g. `1.5 GiB`.
pub fn format_size(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

/// Unix seconds as a UTC date and time.
pub fn format_timestamp(seconds: u64) -> String {
    i64::try_from(seconds)
        .ok()
        .and_then(|s| chrono::DateTime::from_timestamp(s, 0))
        .map(|t| t.format("%Y-%m-%d %H:%M UTC").to_string())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registry_responses_parse() {
        // As served by goldboot-registry, extra fields included
        let builds: BuildList = serde_json::from_str(
            r#"{"builds": [{
                "id": "abc", "name": "alpine", "tag": "v1", "state": "held",
                "command": 3, "hold": {"reason": "hold!() marker", "failed": false},
                "error": null, "vm": {"vnc_port": 5900, "ssh_port": 2222,
                "ssh_private_key": "/key"}, "cpu_usage": 150.4, "created": 1,
                "finished": null
            }, {
                "id": "def", "name": "debian", "tag": "v2", "state": "failed",
                "command": 0, "hold": null, "error": "no ISO", "vm": null,
                "created": 1, "finished": 2
            }]}"#,
        )
        .unwrap();
        let [held, failed] = &builds.builds[..] else {
            panic!("expected two builds");
        };
        assert_eq!(held.image(), "alpine:v1");
        assert!(held.is_active());
        assert_eq!(held.state_label(), "held");
        assert_eq!(held.detail(), "Held: hold!() marker");
        assert_eq!(held.cpu_label(), "150%");

        // Registries without CPU usage are still understood
        assert!(!failed.is_active());
        assert_eq!(failed.detail(), "Error: no ISO");
        assert_eq!(failed.cpu_label(), "-");

        let images: ImageList = serde_json::from_str(
            r#"{"images": [{"name": "alpine", "tag": "v1", "size": 3221225472,
                "file_size": 1, "arch": "Amd64", "timestamp": 1764820380,
                "id": "00"}]}"#,
        )
        .unwrap();
        assert_eq!(
            images.images[0].columns(),
            ["alpine:v1", "Amd64", "3.0 GiB", "2025-12-04 03:53 UTC"]
        );
    }

    #[test]
    fn running_builds_show_their_command() {
        let mut build = Build {
            id: "abc".into(),
            name: "alpine".into(),
            tag: "v1".into(),
            state: BuildState::Running,
            command: 0,
            hold: None,
            error: None,
            cpu_usage: None,
        };
        assert_eq!(build.detail(), "");
        build.command = 7;
        assert_eq!(build.detail(), "Running command 7");
        build.state = BuildState::Succeeded;
        assert_eq!(build.detail(), "");
    }

    #[test]
    fn sizes_use_binary_units() {
        assert_eq!(format_size(0), "0 B");
        assert_eq!(format_size(1023), "1023 B");
        assert_eq!(format_size(1536), "1.5 KiB");
        assert_eq!(format_size(5 << 40), "5.0 TiB");
        assert_eq!(format_size(5 << 50), "5120.0 TiB");
    }
}
