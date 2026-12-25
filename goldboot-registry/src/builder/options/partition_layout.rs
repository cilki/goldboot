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
        // A disk whose name ends in a digit has its partitions after a `p`
        let partition = match device.ends_with(|c: char| c.is_ascii_digit()) {
            true => format!("{device}p"),
            false => device.to_string(),
        };
        match self {
            PartitionLayout::Uefi => vec![
                format!("sgdisk -n1:0:+512M -t1:ef00 -n2:0:0 -t2:8300 {device}"),
                format!("mkfs.fat -F32 -n {boot_label} {partition}1"),
                format!("mkfs.ext4 -L {root_label} {partition}2"),
                format!("mount -t ext4 {partition}2 /mnt"),
                "mkdir -p /mnt/boot".into(),
                format!("mount -t vfat {partition}1 /mnt/boot"),
            ],
            PartitionLayout::UefiWithSwap { swap_size_mib } => vec![
                format!(
                    "sgdisk -n1:0:+512M -t1:ef00 -n2:0:+{swap_size_mib}M -t2:8200 -n3:0:0 -t3:8300 {device}"
                ),
                format!("mkfs.fat -F32 -n {boot_label} {partition}1"),
                format!("mkswap -L swap {partition}2"),
                format!("swapon {partition}2"),
                format!("mkfs.ext4 -L {root_label} {partition}3"),
                format!("mount -t ext4 {partition}3 /mnt"),
                "mkdir -p /mnt/boot".into(),
                format!("mount -t vfat {partition}1 /mnt/boot"),
            ],
            PartitionLayout::UefiLuks { passphrase } => vec![
                format!("sgdisk -n1:0:+512M -t1:ef00 -n2:0:0 -t2:8309 {device}"),
                format!("mkfs.fat -F32 -n {boot_label} {partition}1"),
                format!("echo -n '{passphrase}' | cryptsetup luksFormat {partition}2 -"),
                format!("echo -n '{passphrase}' | cryptsetup luksOpen {partition}2 root -"),
                format!("mkfs.ext4 -L {root_label} /dev/mapper/root"),
                "mount -t ext4 /dev/mapper/root /mnt".into(),
                "mkdir -p /mnt/boot".into(),
                format!("mount -t vfat {partition}1 /mnt/boot"),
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn partitions_are_named_after_the_disk() {
        for (device, root) in [
            ("/dev/vda", "/dev/vda2"),
            ("/dev/nvme0n1", "/dev/nvme0n1p2"),
        ] {
            let commands = PartitionLayout::Uefi.mount_commands(device, "boot", "nixos");
            assert!(commands[0].ends_with(&format!(" {device}")), "{commands:?}");
            assert!(commands.contains(&format!("mkfs.ext4 -L nixos {root}")));
            assert!(commands.contains(&format!("mount -t ext4 {root} /mnt")));
        }
    }
}
