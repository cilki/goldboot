//! The documents archinstall is run with. They're written as the JSON
//! archinstall reads, so a user's own archinstall config merges into ours
//! key by key, whatever it holds.

use super::{ArchLinux, ArchLinuxAudio, ArchLinuxBootloaderKind, ArchLinuxProfile};
use crate::builder::options::partition_layout::PartitionLayout;
use serde_json::{Value, json};
use uuid::Uuid;

/// What archinstall takes apart from its config (`--creds`): the passwords.
pub fn credentials(os: &ArchLinux) -> Value {
    let mut credentials = json!({ "!root-password": os.users.root_password() });
    if let PartitionLayout::UefiLuks { passphrase } = &os.partition_layout {
        credentials["encryption_password"] = json!(passphrase);
    }
    let users: Vec<Value> = os
        .users
        .others()
        .map(|user| {
            json!({
                "username": user.username,
                "!password": user.password.expose(),
                "sudo": user.sudo,
            })
        })
        .collect();
    if !users.is_empty() {
        credentials["!users"] = users.into();
    }
    credentials
}

/// Converts a `PartitionLayout` into archinstall's `disk_config` and, for an
/// encrypted layout, its `disk_encryption`. The root partition's obj_id is
/// shared between both so that archinstall correctly associates the
/// encryption entry with the right partition.
///
/// archinstall wants every partition MiB-aligned with an explicit length, so
/// the partitions are laid out back to back from 1 MiB, and the root partition
/// is sized to fill the disk (`disk_bytes`) up to the 1 MiB archinstall
/// reserves for the backup GPT.
fn disk_config(layout: &PartitionLayout, disk_bytes: u64) -> (Value, Option<Value>) {
    let disk_mib = (disk_bytes / (1024 * 1024)) as i64;
    let mib = |value: i64| {
        json!({
            "sector_size": { "value": 512, "unit": "B" },
            "unit": "MiB",
            "value": value,
        })
    };

    let mut partitions: Vec<Value> = Vec::new();
    let mut start = 1;
    // Append a partition after the previous one and return its obj_id. A
    // `size` of None fills the rest of the disk.
    let mut add = |fs_type: &str, flags: &[&str], mountpoint: &str, size: Option<i64>| {
        let size = size.unwrap_or(disk_mib - 1 - start);
        let obj_id = Uuid::new_v4().to_string();
        partitions.push(json!({
            "btrfs": [],
            "flags": flags,
            "fs_type": fs_type,
            "obj_id": obj_id,
            "size": mib(size),
            "mount_options": [],
            "mountpoint": mountpoint,
            "start": mib(start),
            "status": "create",
            "type": "primary",
            "dev_path": format!("/dev/vda{}", partitions.len() + 1),
        }));
        start += size;
        obj_id
    };

    add("fat32", &["boot", "esp"], "/boot", Some(512));
    if let PartitionLayout::UefiWithSwap { swap_size_mib } = layout {
        add("linux-swap", &["swap"], "", Some(*swap_size_mib as i64));
    }
    let root_obj_id = add("ext4", &[], "/", None);

    let disk_encryption = match layout {
        PartitionLayout::UefiLuks { .. } => Some(json!({
            "partitions": [root_obj_id],
            "lvm_volumes": [],
            "encryption_type": "luks",
        })),
        PartitionLayout::Uefi | PartitionLayout::UefiWithSwap { .. } => None,
    };

    (
        json!({
            "config_type": "manual_partitioning",
            "device_modifications": [{
                "device": "/dev/vda",
                "partitions": partitions,
                "wipe": true,
            }],
        }),
        disk_encryption,
    )
}

/// archinstall's `profile`. It has a few top-level profiles, and the desktops
/// are details of the one named "Desktop". It looks all of them up by their
/// exact name, and installs nothing for a name it doesn't know.
fn profile(profile: &ArchLinuxProfile) -> Value {
    let details = |names: &[String]| -> Vec<String> {
        names
            .iter()
            .map(|name| match name.to_lowercase().as_str() {
                "gnome" => "GNOME",
                "i3" => "i3-wm",
                "kde" | "plasma" => "KDE Plasma",
                "sway" => "Sway",
                "xfce" => "Xfce4",
                _ => name,
            })
            .map(String::from)
            .collect()
    };
    let top_level = ["Desktop", "Minimal", "Server", "Xorg"]
        .into_iter()
        .find(|name| name.eq_ignore_ascii_case(&profile.name));
    match top_level {
        Some(name) => json!({ "main": name, "details": details(&profile.details) }),
        None => json!({
            "main": "Desktop",
            "details": details(&[&[profile.name.clone()], &profile.details[..]].concat()),
        }),
    }
}

/// archinstall's config (`--config`) for the given options.
pub fn config(os: &ArchLinux) -> Value {
    let (disk_config, disk_encryption) =
        disk_config(&os.partition_layout, os.minimum_size.clone().into());

    let mut config = json!({
        "archinstall-language": "English",
        "audio_config": os.audio.as_ref().map(|audio| json!({
            "audio": match audio {
                ArchLinuxAudio::Pipewire => "pipewire",
                ArchLinuxAudio::Pulseaudio => "pulseaudio",
            },
        })),
        "bootloader_config": {
            "bootloader": match os.bootloader.kind {
                ArchLinuxBootloaderKind::Grub => "Grub",
                ArchLinuxBootloaderKind::Systemd => "Systemd-boot",
            },
            "uki": os.bootloader.uki,
            "removable": os.bootloader.removable,
        },
        "debug": true,
        "disk_config": disk_config,
        "hostname": os.hostname.0,
        "kernels": os.kernels.0,
        "locale_config": {
            "kb_layout": os.locale.keyboard,
            "sys_enc": os.locale.encoding,
            "sys_lang": os.locale.language,
        },
        "mirror_config": { "mirror_regions": {} },
        "network_config": { "type": "nm" },
        "no_pkg_lookups": false,
        "ntp": os.ntp.0,
        "offline": false,
        "packages": os.packages.as_ref().map_or(&[][..], |packages| &packages.0),
        "profile_config": os.profile.as_ref().map(|options| json!({
            "gfx_driver": options.gfx_driver.as_deref().unwrap_or_default(),
            "greeter": options.greeter.as_deref().unwrap_or_default(),
            "profile": profile(options),
        })),
        "silent": true,
        "swap": { "enabled": os.swap.enabled, "algorithm": os.swap.algorithm },
        "timezone": os.timezone.0,
    });
    if let Some(disk_encryption) = disk_encryption {
        config["disk_encryption"] = disk_encryption;
    }
    if os.parallel_downloads.0 > 0 {
        config["pacman_config"] = json!({ "parallel_downloads": os.parallel_downloads.0 });
    }
    if let Some(mirrorlist) = &os.mirrorlist {
        config["mirror_config"]["custom_servers"] = mirrorlist
            .servers()
            .map(|url| json!({ "url": url }))
            .collect();
    }
    config
}

#[cfg(test)]
mod tests {
    use super::super::{ArchLinuxMirrorlist, ArchLinuxParallelDownloads};
    use super::*;
    use crate::builder::options::unix_users::{UnixUser, UnixUsers};
    use roniker::Secret;

    #[test]
    fn credentials_carry_the_passphrase_and_users() {
        assert_eq!(
            credentials(&ArchLinux::default()),
            json!({ "!root-password": "root" })
        );

        let os = ArchLinux {
            partition_layout: PartitionLayout::UefiLuks {
                passphrase: "secret".to_string(),
            },
            users: UnixUsers(vec![
                UnixUser {
                    username: "alice".to_string(),
                    password: Secret::new("hunter2".to_string()),
                    sudo: true,
                },
                UnixUser {
                    username: "root".to_string(),
                    password: Secret::new("toor".to_string()),
                    sudo: false,
                },
            ]),
            ..Default::default()
        };
        assert_eq!(
            credentials(&os),
            json!({
                "!root-password": "toor",
                "encryption_password": "secret",
                "!users": [{ "username": "alice", "!password": "hunter2", "sudo": true }],
            })
        );
    }

    #[test]
    fn sections_without_a_setting_are_left_out() {
        let config = config(&ArchLinux::default());
        assert!(config.get("disk_encryption").is_none());
        assert_eq!(config["mirror_config"], json!({ "mirror_regions": {} }));
        assert_eq!(config["audio_config"], Value::Null);
        assert_eq!(config["profile_config"], Value::Null);
        assert!(config.get("pacman_config").is_none());
    }

    /// In the form archinstall parses, as in its examples/config-sample.json
    #[test]
    fn mirrors_and_downloads_reach_pacman() {
        let config = config(&ArchLinux {
            mirrorlist: Some(ArchLinuxMirrorlist {
                mirrors: vec![
                    "https://mirror.rackspace.com/archlinux/".to_string(),
                    "https://example.com/archlinux".to_string(),
                    "https://example.com/$arch/$repo".to_string(),
                ],
            }),
            parallel_downloads: ArchLinuxParallelDownloads(9),
            ..Default::default()
        });
        assert_eq!(
            config["mirror_config"]["custom_servers"],
            json!([
                { "url": "https://mirror.rackspace.com/archlinux/$repo/os/$arch" },
                { "url": "https://example.com/archlinux/$repo/os/$arch" },
                { "url": "https://example.com/$arch/$repo" },
            ])
        );
        assert_eq!(config["pacman_config"], json!({ "parallel_downloads": 9 }));
    }

    #[test]
    fn profiles_have_archinstalls_names() {
        for (name, details, expected) in [
            (
                "kde",
                &[][..],
                json!({ "main": "Desktop", "details": ["KDE Plasma"] }),
            ),
            (
                "Hyprland",
                &["i3"],
                json!({ "main": "Desktop", "details": ["Hyprland", "i3-wm"] }),
            ),
            (
                "Desktop",
                &["GNOME"],
                json!({ "main": "Desktop", "details": ["GNOME"] }),
            ),
            (
                "server",
                &["sshd"],
                json!({ "main": "Server", "details": ["sshd"] }),
            ),
            ("minimal", &[], json!({ "main": "Minimal", "details": [] })),
        ] {
            let options = ArchLinuxProfile {
                name: name.to_string(),
                details: details.iter().map(|d| d.to_string()).collect(),
                ..Default::default()
            };
            assert_eq!(profile(&options), expected, "{name}");
        }
    }

    #[test]
    fn a_users_config_is_merged_whole() {
        let mut config = config(&ArchLinux::default());
        super::super::json_merge(
            &mut config,
            json!({
                "hostname": "custom",
                "bootloader_config": { "uki": true },
                // Nothing goldboot sets itself
                "services": ["sshd"],
            }),
        );
        assert_eq!(config["hostname"], "custom");
        assert_eq!(
            config["bootloader_config"],
            json!({ "bootloader": "Grub", "uki": true, "removable": true })
        );
        assert_eq!(config["services"], json!(["sshd"]));
    }

    #[test]
    fn partitions_are_aligned_and_fill_the_disk() {
        let (config, _) = disk_config(
            &PartitionLayout::UefiWithSwap {
                swap_size_mib: 1024,
            },
            8_000_000_000,
        );
        let parts = config["device_modifications"][0]["partitions"]
            .as_array()
            .unwrap();
        let disk_mib = 8_000_000_000 / (1024 * 1024);
        let value = |size: &Value| size["value"].as_i64().unwrap();
        let root = parts.last().unwrap();
        assert_eq!(value(&root["start"]), 513 + 1024);
        assert_eq!(value(&root["start"]) + value(&root["size"]), disk_mib - 1);
        assert!(
            parts
                .iter()
                .all(|p| value(&p["size"]) > 0 && p["size"]["unit"] == "MiB")
        );
    }

    #[test]
    fn luks_encrypts_the_root_partition() {
        let (config, encryption) = disk_config(
            &PartitionLayout::UefiLuks {
                passphrase: "secret".to_string(),
            },
            8_000_000_000,
        );
        let parts = config["device_modifications"][0]["partitions"]
            .as_array()
            .unwrap();
        let layout: Vec<_> = parts
            .iter()
            .map(|p| {
                (
                    p["dev_path"].as_str().unwrap(),
                    p["fs_type"].as_str().unwrap(),
                    p["mountpoint"].as_str().unwrap(),
                    p["start"]["value"].as_i64().unwrap(),
                )
            })
            .collect();
        assert_eq!(
            layout,
            [
                ("/dev/vda1", "fat32", "/boot", 1),
                ("/dev/vda2", "ext4", "/", 513)
            ]
        );
        assert_eq!(
            encryption.unwrap()["partitions"],
            json!([parts[1]["obj_id"]])
        );
    }
}
