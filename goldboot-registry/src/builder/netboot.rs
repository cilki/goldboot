//! Collects the netboot payload (kernel, initrd, kernel command line) from a
//! booted installed system over SSH, for embedding in the image's netboot
//! section.

use anyhow::{Context, Result, bail};
use goldboot_image::NetbootAssets;
use tracing::info;

use super::{qemu::GuestConnection, ssh::SshConnection};

/// The init of netboot initrds, which mounts the root filesystem from the
/// registry. It needs busybox, modprobe, and udhcpc with its script, and the
/// kernel modules it loads.
const INIT: &str = include_str!("../../assets/netboot/init");

/// Find the root filesystem of the system `ssh` is connected to, and return
/// the init that mounts it when netbooting.
pub fn init(ssh: &mut SshConnection) -> Result<String> {
    let root = ssh.exec_capture(r#"awk '$2=="/"{print $1, $3}' /proc/mounts | tail -n1"#)?;
    let (device, fstype) = root
        .trim()
        .split_once(' ')
        .with_context(|| format!("netboot: unexpected root mount '{root}'"))?;
    let partition = ssh.exec_capture(&format!(
        "cat /sys/class/block/$(basename $(readlink -f {device}))/partition"
    ))?;
    render_init(partition.trim(), fstype)
}

fn render_init(partition: &str, fstype: &str) -> Result<String> {
    if partition.parse::<u32>().is_err() {
        bail!("netboot: the root filesystem isn't on a partition");
    }
    Ok(INIT
        .replace("@PARTITION@", partition)
        .replace("@FSTYPE@", fstype))
}

/// Collect the netboot payload from the installed system. Must run while
/// SSH'd into the *installed* (rebooted) system after the bootloader is
/// finalized — `/proc/cmdline` there is the ground truth for what the
/// deployed disk boots with. `initrd_path` is an initrd with the [`init`].
pub fn collect(
    ssh: &mut SshConnection,
    kernel_path: &str,
    initrd_path: &str,
) -> Result<NetbootAssets> {
    let cmdline = strip_disk_args(
        &ssh.exec_capture("cat /proc/cmdline")
            .context("reading /proc/cmdline")?,
    );

    info!(
        kernel = %kernel_path,
        initrd = %initrd_path,
        %cmdline,
        "Collecting netboot payload"
    );
    let kernel = ssh
        .download(kernel_path)
        .with_context(|| format!("downloading kernel {kernel_path}"))?;
    let initrd = ssh
        .download(initrd_path)
        .with_context(|| format!("downloading initrd {initrd_path}"))?;

    Ok(NetbootAssets {
        kernel,
        initrd,
        cmdline,
        macs: vec![],
    })
}

/// Drop the arguments that are about booting from the disk: the one GRUB adds
/// (`BOOT_IMAGE`), and those that tell the installed system's own initrd how to
/// mount the root filesystem.
fn strip_disk_args(cmdline: &str) -> String {
    const DISK_ARGS: [&str; 5] = [
        "BOOT_IMAGE=",
        "root=",
        "rootfstype=",
        "rootflags=",
        "modules=",
    ];
    cmdline
        .split_whitespace()
        .filter(|arg| !DISK_ARGS.iter().any(|disk| arg.starts_with(disk)))
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_arguments_about_the_disk() {
        assert_eq!(
            strip_disk_args(
                "BOOT_IMAGE=/boot/vmlinuz-lts root=UUID=abc ro modules=ext4 quiet rootfstype=ext4\n"
            ),
            "ro quiet"
        );
    }

    #[test]
    fn init_knows_the_root_partition() -> Result<()> {
        let init = render_init("3", "ext4")?;
        assert!(init.contains("\nPARTITION=3\nFSTYPE=ext4\n"));
        assert!(!init.contains("=@"));
        // Not on a partition
        assert!(render_init("", "ext4").is_err());
        Ok(())
    }
}
