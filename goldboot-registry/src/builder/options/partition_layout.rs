use anyhow::Result;
use serde::{Deserialize, Serialize};
use smart_default::SmartDefault;

use crate::builder::prompt::{Prompt, Prompter};

/// Disk partitioning layout. All variants target GPT and UEFI firmware.
#[derive(Clone, Serialize, Deserialize, Debug, SmartDefault)]
pub enum PartitionLayout {
    /// GPT: 512 MB EFI system partition + ext4 root
    #[default]
    Uefi,

    /// GPT: 512 MB EFI + swap partition + ext4 root
    UefiWithSwap {
        /// Swap partition size in MiB
        #[default = 4096]
        swap_size_mib: u64,
    },

    /// GPT: 512 MB EFI + LUKS2-encrypted ext4 root
    UefiLuks { passphrase: String },
}

impl PartitionLayout {
    /// Shell commands to partition, format, and mount `device` at `/mnt`.
    /// Used by builders that operate from a live shell (e.g. NixOS). The
    /// filesystems are labeled so a configuration can mount them by label:
    /// the EFI system partition and the root as given, and swap `swap`.
    /// Mounts name their filesystem type because a filesystem made a moment
    /// before isn't detected yet, and mount then only tries the types
    /// already loaded.
    pub fn mount_commands(&self, device: &str, boot_label: &str, root_label: &str) -> Vec<String> {
        match self {
            PartitionLayout::Uefi => vec![
                format!("sgdisk -n1:0:+512M -t1:ef00 -n2:0:0 -t2:8300 {device}"),
                format!("mkfs.fat -F32 -n {boot_label} {device}1"),
                format!("mkfs.ext4 -L {root_label} {device}2"),
                format!("mount -t ext4 {device}2 /mnt"),
                "mkdir -p /mnt/boot".into(),
                format!("mount -t vfat {device}1 /mnt/boot"),
            ],
            PartitionLayout::UefiWithSwap { swap_size_mib } => vec![
                format!(
                    "sgdisk -n1:0:+512M -t1:ef00 -n2:0:+{swap_size_mib}M -t2:8200 -n3:0:0 -t3:8300 {device}"
                ),
                format!("mkfs.fat -F32 -n {boot_label} {device}1"),
                format!("mkswap -L swap {device}2"),
                format!("swapon {device}2"),
                format!("mkfs.ext4 -L {root_label} {device}3"),
                format!("mount -t ext4 {device}3 /mnt"),
                "mkdir -p /mnt/boot".into(),
                format!("mount -t vfat {device}1 /mnt/boot"),
            ],
            PartitionLayout::UefiLuks { passphrase } => vec![
                format!("sgdisk -n1:0:+512M -t1:ef00 -n2:0:0 -t2:8309 {device}"),
                format!("mkfs.fat -F32 -n {boot_label} {device}1"),
                format!("echo -n '{passphrase}' | cryptsetup luksFormat {device}2 -"),
                format!("echo -n '{passphrase}' | cryptsetup luksOpen {device}2 root -"),
                format!("mkfs.ext4 -L {root_label} /dev/mapper/root"),
                "mount -t ext4 /dev/mapper/root /mnt".into(),
                "mkdir -p /mnt/boot".into(),
                format!("mount -t vfat {device}1 /mnt/boot"),
            ],
        }
    }
}

impl Prompt for PartitionLayout {
    fn prompt(&mut self, prompter: &mut dyn Prompter) -> Result<()> {
        let labels = [
            "UEFI (EFI + ext4 root)",
            "UEFI with swap (EFI + swap + ext4 root)",
            "UEFI with LUKS (EFI + encrypted ext4 root)",
        ]
        .map(String::from);

        *self = match prompter.select("Partition layout", &labels, 0)? {
            0 => PartitionLayout::Uefi,
            1 => PartitionLayout::UefiWithSwap {
                swap_size_mib: loop {
                    match prompter
                        .input("Swap partition size (MiB)", Some("4096"), false)?
                        .parse()
                    {
                        Ok(size) => break size,
                        Err(e) => prompter.notify(&format!("Invalid size: {e}")),
                    }
                },
            },
            _ => PartitionLayout::UefiLuks {
                passphrase: prompter.password("LUKS passphrase", false)?,
            },
        };

        Ok(())
    }
}
