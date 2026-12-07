use serde::Deserialize;
use serde::Serialize;
use serde_json::Value;
use uuid::Uuid;

use crate::builder::options::partition_layout::PartitionLayout;

#[derive(Default, Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ArchinstallCredentials {
    #[serde(rename = "!root-password")]
    pub root_password: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub encryption_password: Option<String>,
    #[serde(rename = "!users", skip_serializing_if = "Option::is_none")]
    pub users: Option<Vec<User>>,
}

#[derive(Default, Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct User {
    pub username: String,
    #[serde(rename = "!password")]
    pub password: String,
    pub sudo: bool,
}

impl From<&super::ArchLinux> for ArchinstallCredentials {
    fn from(value: &super::ArchLinux) -> Self {
        let root_password = value.root_password.plaintext();
        Self {
            root_password,
            encryption_password: match &value.partition_layout {
                PartitionLayout::UefiLuks { passphrase } => Some(passphrase.clone()),
                _ => None,
            },
            users: value.users.as_ref().map(|users| {
                users
                    .0
                    .iter()
                    .map(|u| User {
                        username: u.username.clone(),
                        password: u.password.clone(),
                        sudo: u.sudo,
                    })
                    .collect()
            }),
        }
    }
}

#[derive(Default, Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AudioConfig {
    pub audio: String,
}

#[derive(Default, Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BootloaderConfig {
    pub bootloader: String,
    pub uki: bool,
    pub removable: bool,
}

#[derive(Default, Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DiskLayoutConfiguration {
    pub config_type: String,
    pub device_modifications: Vec<DeviceModification>,
}

#[derive(Default, Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DeviceModification {
    pub device: String,
    pub partitions: Vec<PartitionModification>,
    pub wipe: bool,
}

#[derive(Default, Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PartitionModification {
    pub btrfs: Vec<Value>,
    pub flags: Vec<String>,
    pub fs_type: String,
    pub obj_id: String,
    pub size: Size,
    pub mount_options: Vec<Value>,
    pub mountpoint: String,
    pub start: Size,
    pub status: String,
    #[serde(rename = "type")]
    pub type_field: String,
    pub dev_path: Option<String>,
}

#[derive(Default, Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SectorSize {
    pub value: u64,
    pub unit: String,
}

#[derive(Default, Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Size {
    pub sector_size: SectorSize,
    pub unit: String,
    pub value: i64,
}

#[derive(Default, Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NetworkConfig {
    #[serde(rename = "type")]
    pub type_field: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub nics: Vec<Nic>,
}

#[derive(Default, Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Nic {
    pub dhcp: bool,
    pub dns: Option<Vec<String>>,
    pub gateway: Option<String>,
    pub iface: Option<String>,
    pub ip: Option<String>,
}

#[derive(Default, Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LocaleConfig {
    pub kb_layout: String,
    pub sys_enc: String,
    pub sys_lang: String,
}

#[derive(Default, Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MirrorConfig {
    pub mirror_regions: Value,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub custom_servers: Vec<Value>,
}

#[derive(Default, Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProfileConfig {
    pub gfx_driver: String,
    pub greeter: String,
    pub profile: Profile,
}

#[derive(Default, Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Profile {
    pub details: Vec<String>,
    pub main: String,
}

#[derive(Default, Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DiskEncryption {
    pub partitions: Vec<String>,
    pub lvm_volumes: Vec<String>,
    pub encryption_type: String,
}

#[derive(Default, Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Swap {
    pub enabled: bool,
    pub algorithm: String,
}

#[derive(Default, Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ArchinstallConfig {
    #[serde(rename = "archinstall-language")]
    pub archinstall_language: String,
    pub audio_config: Option<AudioConfig>,
    pub bootloader_config: BootloaderConfig,
    pub debug: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub disk_encryption: Option<DiskEncryption>,
    pub disk_config: DiskLayoutConfiguration,
    pub hostname: String,
    pub kernels: Vec<String>,
    pub locale_config: LocaleConfig,
    pub mirror_config: MirrorConfig,
    pub network_config: NetworkConfig,
    pub no_pkg_lookups: bool,
    pub ntp: bool,
    pub offline: bool,
    pub packages: Vec<String>,
    #[serde(rename = "parallel downloads")]
    pub parallel_downloads: i64,
    pub profile_config: Option<ProfileConfig>,
    pub silent: bool,
    pub swap: Swap,
    pub timezone: String,
}

/// Converts a `PartitionLayout` into the archinstall disk_config and optional
/// disk_encryption structures. The root partition's obj_id is shared between
/// both so that archinstall correctly associates the encryption entry with the
/// right partition.
///
/// archinstall wants every partition MiB-aligned with an explicit length, so
/// the partitions are laid out back to back from 1 MiB, and the root partition
/// is sized to fill the disk (`disk_bytes`) up to the 1 MiB archinstall
/// reserves for the backup GPT.
fn disk_config_from(
    layout: &PartitionLayout,
    disk_bytes: u64,
) -> (DiskLayoutConfiguration, Option<DiskEncryption>) {
    let disk_mib = (disk_bytes / (1024 * 1024)) as i64;
    let mib = |value: i64| Size {
        sector_size: SectorSize {
            value: 512,
            unit: "B".to_string(),
        },
        unit: "MiB".to_string(),
        value,
    };

    let mut partitions: Vec<PartitionModification> = Vec::new();
    let mut start = 1;
    // Append a partition after the previous one and return its obj_id. A
    // `size` of None fills the rest of the disk.
    let mut add = |fs_type: &str, flags: &[&str], mountpoint: &str, size: Option<i64>| {
        let size = size.unwrap_or(disk_mib - 1 - start);
        let obj_id = Uuid::new_v4().to_string();
        partitions.push(PartitionModification {
            btrfs: vec![],
            flags: flags.iter().map(|f| f.to_string()).collect(),
            fs_type: fs_type.to_string(),
            obj_id: obj_id.clone(),
            size: mib(size),
            mount_options: vec![],
            mountpoint: mountpoint.to_string(),
            start: mib(start),
            status: "create".to_string(),
            type_field: "primary".to_string(),
            dev_path: Some(format!("/dev/vda{}", partitions.len() + 1)),
        });
        start += size;
        obj_id
    };

    add("fat32", &["boot", "esp"], "/boot", Some(512));
    if let PartitionLayout::UefiWithSwap { swap_size_mib } = layout {
        add("linux-swap", &["swap"], "", Some(*swap_size_mib as i64));
    }
    let root_obj_id = add("ext4", &[], "/", None);

    let disk_encryption = match layout {
        PartitionLayout::UefiLuks { .. } => Some(DiskEncryption {
            partitions: vec![root_obj_id],
            lvm_volumes: vec![],
            encryption_type: "luks".to_string(),
        }),
        PartitionLayout::Uefi | PartitionLayout::UefiWithSwap { .. } => None,
    };

    (
        DiskLayoutConfiguration {
            config_type: "manual_partitioning".to_string(),
            device_modifications: vec![DeviceModification {
                device: "/dev/vda".to_string(),
                wipe: true,
                partitions,
            }],
        },
        disk_encryption,
    )
}

impl From<&super::ArchLinux> for ArchinstallConfig {
    fn from(value: &super::ArchLinux) -> Self {
        use super::{ArchLinuxAudio, ArchLinuxBootloaderKind};

        let (disk_config, disk_encryption) =
            disk_config_from(&value.partition_layout, value.minimum_size.clone().into());

        Self {
            archinstall_language: "English".to_string(),
            audio_config: value.audio.as_ref().map(|a| AudioConfig {
                audio: match a {
                    ArchLinuxAudio::Pipewire => "pipewire".to_string(),
                    ArchLinuxAudio::Pulseaudio => "pulseaudio".to_string(),
                },
            }),
            bootloader_config: BootloaderConfig {
                bootloader: match value.bootloader.kind {
                    ArchLinuxBootloaderKind::Grub => "Grub".to_string(),
                    ArchLinuxBootloaderKind::Systemd => "Systemd-boot".to_string(),
                },
                uki: value.bootloader.uki,
                removable: value.bootloader.removable,
            },
            debug: true,
            disk_encryption,
            disk_config,
            hostname: value.hostname.0.clone(),
            kernels: value.kernels.0.clone(),
            locale_config: LocaleConfig {
                kb_layout: value.locale.keyboard.clone(),
                sys_enc: value.locale.encoding.clone(),
                sys_lang: value.locale.language.clone(),
            },
            mirror_config: MirrorConfig {
                mirror_regions: serde_json::json!({}),
                custom_servers: value
                    .mirrorlist
                    .as_ref()
                    .map(|m| m.mirrors.iter().map(|s| serde_json::json!(s)).collect())
                    .unwrap_or_default(),
            },
            network_config: NetworkConfig {
                type_field: "nm".to_string(),
                nics: vec![],
            },
            no_pkg_lookups: false,
            ntp: value.ntp.0,
            offline: false,
            packages: value.packages.clone().unwrap_or_default().0,
            parallel_downloads: value.parallel_downloads.0 as i64,
            profile_config: value.profile.as_ref().map(|p| ProfileConfig {
                gfx_driver: p.gfx_driver.clone().unwrap_or_default(),
                greeter: p.greeter.clone().unwrap_or_default(),
                profile: Profile {
                    main: p.name.clone(),
                    details: p.details.clone(),
                },
            }),
            silent: true,
            swap: Swap {
                enabled: value.swap.enabled,
                algorithm: value.swap.algorithm.clone(),
            },
            timezone: value.timezone.0.clone(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn partitions_are_aligned_and_fill_the_disk() {
        let (config, _) = disk_config_from(
            &PartitionLayout::UefiWithSwap {
                swap_size_mib: 1024,
            },
            8_000_000_000,
        );
        let parts = &config.device_modifications[0].partitions;
        let disk_mib = 8_000_000_000 / (1024 * 1024);
        let root = parts.last().unwrap();
        assert_eq!(root.start.value, 513 + 1024);
        assert_eq!(root.start.value + root.size.value, disk_mib - 1);
        assert!(
            parts
                .iter()
                .all(|p| p.size.value > 0 && p.size.unit == "MiB")
        );
    }

    #[test]
    fn luks_encrypts_the_root_partition() {
        let (config, encryption) = disk_config_from(
            &PartitionLayout::UefiLuks {
                passphrase: "secret".to_string(),
            },
            8_000_000_000,
        );
        let parts = &config.device_modifications[0].partitions;
        let layout: Vec<_> = parts
            .iter()
            .map(|p| {
                (
                    p.dev_path.as_deref().unwrap(),
                    p.fs_type.as_str(),
                    p.mountpoint.as_str(),
                    p.start.value,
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
        assert_eq!(encryption.unwrap().partitions, [parts[1].obj_id.clone()]);
    }
}
