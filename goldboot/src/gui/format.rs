//! How things are worded in the UI.

use crate::registry::protocol::{BuildPhase, BuildState, BuildStatus, TestVmState, TestVmStatus};
use goldboot_image::ImageArch;

/// Bytes in binary units, e.g. `1.5 GiB`.
pub fn size(bytes: u64) -> String {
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
pub fn timestamp(seconds: u64) -> String {
    i64::try_from(seconds)
        .ok()
        .and_then(|s| chrono::DateTime::from_timestamp(s, 0))
        .map(|t| t.format("%Y-%m-%d %H:%M UTC").to_string())
        .unwrap_or_default()
}

pub fn speed(bytes_per_sec: f64) -> String {
    if bytes_per_sec >= 1_000_000_000.0 {
        format!("{:.2} GB/s", bytes_per_sec / 1_000_000_000.0)
    } else if bytes_per_sec >= 1_000_000.0 {
        format!("{:.2} MB/s", bytes_per_sec / 1_000_000.0)
    } else if bytes_per_sec >= 1_000.0 {
        format!("{:.2} KB/s", bytes_per_sec / 1_000.0)
    } else {
        format!("{:.0} B/s", bytes_per_sec)
    }
}

pub fn duration(seconds: f64) -> String {
    let hours = (seconds / 3600.0) as u32;
    let minutes = ((seconds % 3600.0) / 60.0) as u32;
    let secs = (seconds % 60.0) as u32;

    if hours > 0 {
        format!("{hours}h {minutes}m {secs}s")
    } else if minutes > 0 {
        format!("{minutes}m {secs}s")
    } else {
        format!("{secs}s")
    }
}

pub fn arch(arch: &ImageArch) -> &'static str {
    match arch {
        ImageArch::Amd64 => "x86_64",
        ImageArch::Arm64 => "arm64",
        ImageArch::I386 => "i386",
        ImageArch::Mips => "mips",
        ImageArch::Mips64 => "mips64",
        ImageArch::S390x => "s390x",
    }
}

pub fn media_type(media_type: &block_utils::MediaType) -> &'static str {
    match media_type {
        block_utils::MediaType::SolidState => "SSD",
        block_utils::MediaType::Rotational => "HDD",
        block_utils::MediaType::NVME => "NVMe",
        block_utils::MediaType::Ram => "RAM",
        _ => "Unknown",
    }
}

/// The icon of a kind of device (see `Icons` in theme.slint).
pub fn media_icon(media_type: &block_utils::MediaType) -> &'static str {
    match media_type {
        block_utils::MediaType::SolidState => "ssd",
        block_utils::MediaType::NVME => "nvme",
        block_utils::MediaType::Ram => "ram",
        _ => "hdd",
    }
}

fn cpu(cpu_usage: Option<f32>) -> Option<String> {
    cpu_usage.map(|cpu| format!("CPU {cpu:.0}%"))
}

/// What a build is doing, or why it stopped.
pub fn build_detail(build: &BuildStatus) -> String {
    let detail = match (&build.error, &build.hold) {
        (Some(error), _) => format!("Error: {error}"),
        (None, Some(hold)) => format!("Held: {}", hold.reason),
        (None, None) if build.state.is_active() => match (build.phase, build.phase_progress) {
            (BuildPhase::Converting, Some(progress)) => {
                format!("Converting the image: {progress}%")
            }
            (BuildPhase::Converting, None) => "Converting the image".into(),
            (BuildPhase::Merging, _) => "Merging the elements".into(),
            (BuildPhase::Reorganizing, _) => "Laying it out like the previous image".into(),
            (BuildPhase::Storing, _) => "Storing the image".into(),
            _ if build.vm.is_none() => "Preparing".into(),
            _ if build.command > 0 => format!("Running command {}", build.command),
            _ => "Starting".into(),
        },
        _ => String::new(),
    };
    [Some(detail), cpu(build.cpu_usage)]
        .into_iter()
        .flatten()
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(" · ")
}

pub fn build_state(build: &BuildStatus) -> &'static str {
    match build.state {
        BuildState::Running => "building",
        BuildState::Held => "held",
        BuildState::Succeeded => "built",
        BuildState::Failed => "build failed",
    }
}

pub fn vm_state(vm: &TestVmStatus) -> &'static str {
    match vm.state {
        TestVmState::Preparing => "preparing",
        TestVmState::Running => "running",
        TestVmState::Stopped => "stopped",
        TestVmState::Failed => "failed",
    }
}

/// What a test VM is doing, or why it stopped.
pub fn vm_detail(vm: &TestVmStatus) -> String {
    let detail = match (&vm.error, vm.state, vm.progress) {
        (Some(error), _, _) => format!("Error: {error}"),
        (None, TestVmState::Preparing, Some(progress)) => {
            format!("Expanding the image: {progress}%")
        }
        (None, TestVmState::Preparing, None) => "Preparing the disk".into(),
        (None, TestVmState::Running, _) => "Enter to open its console, S to stop it".into(),
        (None, TestVmState::Stopped, _) => "Stopped; its changes were discarded".into(),
        _ => String::new(),
    };
    [Some(detail), cpu(vm.cpu_usage)]
        .into_iter()
        .flatten()
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(" · ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::registry::protocol::{BuildListResponse, TestVmListResponse};

    #[test]
    fn sizes_use_binary_units() {
        assert_eq!(size(0), "0 B");
        assert_eq!(size(1023), "1023 B");
        assert_eq!(size(1536), "1.5 KiB");
        assert_eq!(size(5 << 40), "5.0 TiB");
        assert_eq!(size(5 << 50), "5120.0 TiB");
    }

    #[test]
    fn timestamps_are_utc() {
        assert_eq!(timestamp(1764820380), "2025-12-04 03:53 UTC");
    }

    #[test]
    fn durations_drop_empty_units() {
        assert_eq!(duration(5.0), "5s");
        assert_eq!(duration(65.0), "1m 5s");
        assert_eq!(duration(3725.0), "1h 2m 5s");
    }

    #[test]
    fn builds_tell_what_they_are_doing() {
        let builds: BuildListResponse = serde_json::from_str(
            r#"{"builds": [{
                "id": "abc", "name": "alpine", "tag": "v1", "state": "held",
                "command": 3, "hold": {"reason": "hold!() marker", "failed": false},
                "error": null, "vm": null, "cpu_usage": 150.4, "created": 1,
                "finished": null
            }, {
                "id": "def", "name": "debian", "tag": "v2", "state": "running",
                "command": 7, "hold": null, "error": null,
                "vm": {"vnc_port": 5901, "ssh_port": 2222, "ssh_private_key": "key"},
                "phase": "running", "created": 1, "finished": null
            }, {
                "id": "ghi", "name": "arch", "tag": "v3", "state": "running",
                "command": 0, "hold": null, "error": null, "vm": null,
                "created": 1, "finished": null
            }, {
                "id": "jkl", "name": "nix", "tag": "v4", "state": "running",
                "command": 12, "hold": null, "error": null, "vm": null,
                "phase": "converting", "phase_progress": 42,
                "created": 1, "finished": null
            }]}"#,
        )
        .unwrap();
        let [held, running, preparing, converting] = &builds.builds[..] else {
            panic!("expected four builds");
        };
        assert_eq!(build_detail(held), "Held: hold!() marker · CPU 150%");
        assert_eq!(build_state(held), "held");
        assert_eq!(build_detail(running), "Running command 7");
        // Registries from before build phases are preparing
        assert_eq!(preparing.phase, BuildPhase::Preparing);
        assert_eq!(build_detail(preparing), "Preparing");
        assert_eq!(build_detail(converting), "Converting the image: 42%");
    }

    #[test]
    fn vms_tell_what_they_are_doing() {
        let vms: TestVmListResponse = serde_json::from_str(
            r#"{"vms": [{
                "id": "abc", "name": "alpine", "tag": "v1", "state": "preparing",
                "progress": 42, "error": null, "created": 1, "finished": null
            }, {
                "id": "ghi", "name": "debian", "tag": "v2", "state": "failed",
                "error": "QEMU exited", "created": 1, "finished": 2
            }]}"#,
        )
        .unwrap();
        let [preparing, failed] = &vms.vms[..] else {
            panic!("expected two VMs");
        };
        assert_eq!(vm_detail(preparing), "Expanding the image: 42%");
        assert_eq!(vm_state(failed), "failed");
        assert_eq!(vm_detail(failed), "Error: QEMU exited");
    }
}
