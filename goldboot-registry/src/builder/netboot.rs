//! Collects the netboot payload (kernel, initrd, kernel command line) from a
//! booted installed system over SSH, for embedding in the image's netboot
//! section.

use anyhow::{Context, Result, bail};
use goldboot_image::NetbootAssets;
use tracing::info;

use super::ssh::SshConnection;

/// Collect the netboot payload from the installed system. Must run while
/// SSH'd into the *installed* (rebooted) system after the bootloader is
/// finalized — `/proc/cmdline` there is the ground truth for what the
/// deployed disk boots with.
pub fn collect(ssh: &mut SshConnection) -> Result<NetbootAssets> {
    let cmdline = ssh
        .exec_capture("cat /proc/cmdline")
        .context("reading /proc/cmdline")?;

    let kernel_path = ssh.exec_capture("ls -1 /boot/vmlinuz* 2>/dev/null | head -n1")?;
    if kernel_path.is_empty() {
        bail!("netboot: no kernel found matching /boot/vmlinuz*");
    }
    let initrd_path =
        ssh.exec_capture("ls -1 /boot/initramfs* /boot/initrd* 2>/dev/null | head -n1")?;
    if initrd_path.is_empty() {
        bail!("netboot: no initrd found matching /boot/initramfs* or /boot/initrd*");
    }

    info!(
        kernel = %kernel_path,
        initrd = %initrd_path,
        %cmdline,
        "Collecting netboot payload"
    );
    let kernel = ssh
        .download(&kernel_path)
        .with_context(|| format!("downloading kernel {kernel_path}"))?;
    let initrd = ssh
        .download(&initrd_path)
        .with_context(|| format!("downloading initrd {initrd_path}"))?;

    Ok(NetbootAssets {
        kernel,
        initrd,
        cmdline,
    })
}
