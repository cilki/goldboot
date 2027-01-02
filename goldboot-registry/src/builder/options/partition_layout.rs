use anyhow::Result;
use serde::{Deserialize, Serialize};
use smart_default::SmartDefault;
use validator::{Validate, ValidationError, ValidationErrors};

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

/// Label of the LUKS container that holds the root filesystem.
const LUKS_LABEL: &str = "luks";

impl PartitionLayout {
    /// The passphrase of an encrypted root filesystem.
    pub fn passphrase(&self) -> Option<&str> {
        match self {
            PartitionLayout::UefiLuks { passphrase } => Some(passphrase),
            PartitionLayout::Uefi | PartitionLayout::UefiWithSwap { .. } => None,
        }
    }

    /// Shell commands to partition, format, and mount `device` at `/mnt`.
    /// Used by builders that operate from a live shell (e.g. NixOS). The
    /// filesystems are labeled so a configuration can mount them by label:
    /// the EFI system partition and the root as given, swap `swap`, and what
    /// an encrypted root is in `luks`. Its passphrase is read from
    /// `passphrase_file`.
    /// Mounts name their filesystem type because a filesystem made a moment
    /// before isn't detected yet, and mount then only tries the types
    /// already loaded.
    pub fn mount_commands(
        &self,
        device: &str,
        boot_label: &str,
        root_label: &str,
        passphrase_file: &str,
    ) -> Vec<String> {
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
            PartitionLayout::UefiLuks { .. } => vec![
                format!("sgdisk -n1:0:+512M -t1:ef00 -n2:0:0 -t2:8309 {device}"),
                format!("mkfs.fat -F32 -n {boot_label} {partition}1"),
                format!(
                    "cryptsetup luksFormat -q --label {LUKS_LABEL} {partition}2 {passphrase_file}"
                ),
                format!("cryptsetup luksOpen --key-file {passphrase_file} {partition}2 root"),
                format!("mkfs.ext4 -L {root_label} /dev/mapper/root"),
                "mount -t ext4 /dev/mapper/root /mnt".into(),
                "mkdir -p /mnt/boot".into(),
                format!("mount -t vfat {partition}1 /mnt/boot"),
            ],
        }
    }
}

impl Validate for PartitionLayout {
    fn validate(&self) -> std::result::Result<(), ValidationErrors> {
        let mut errors = ValidationErrors::new();
        // cryptsetup refuses one that's empty, and archinstall doesn't encrypt
        // anything without one. Someone has to type it into one line.
        if let Some(passphrase) = self.passphrase()
            && (passphrase.is_empty() || passphrase.contains(char::is_control))
        {
            errors.add(
                "passphrase",
                ValidationError::new("passphrase").with_message(
                    "The LUKS passphrase must be a line of text that isn't empty".into(),
                ),
            );
        }
        match errors.is_empty() {
            true => Ok(()),
            false => Err(errors),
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
            let commands = PartitionLayout::Uefi.mount_commands(device, "boot", "nixos", "/key");
            assert!(commands[0].ends_with(&format!(" {device}")), "{commands:?}");
            assert!(commands.contains(&format!("mkfs.ext4 -L nixos {root}")));
            assert!(commands.contains(&format!("mount -t ext4 {root} /mnt")));
        }
    }

    /// A passphrase can have quotes and everything else that means something
    /// to a shell, so it isn't in the commands.
    #[test]
    fn the_passphrase_is_read_from_a_file() {
        let layout = PartitionLayout::UefiLuks {
            passphrase: "it's $HOME".into(),
        };
        assert!(layout.validate().is_ok());
        let commands = layout.mount_commands("/dev/vda", "boot", "nixos", "/key");
        for command in [
            "cryptsetup luksFormat -q --label luks /dev/vda2 /key",
            "cryptsetup luksOpen --key-file /key /dev/vda2 root",
        ] {
            assert!(commands.iter().any(|c| c == command), "{commands:?}");
        }
        assert!(!commands.concat().contains("HOME"), "{commands:?}");
    }

    #[test]
    fn passphrases_that_cannot_be_typed_are_refused() {
        for passphrase in ["", "two\nlines"] {
            let layout = PartitionLayout::UefiLuks {
                passphrase: passphrase.into(),
            };
            assert!(layout.validate().is_err(), "{passphrase:?} accepted");
        }
    }
}
