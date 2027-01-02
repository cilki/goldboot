use crate::builder::options::vm::{Cpus, Memory};
use anyhow::{Context, Result, bail};
use goldboot_image::{ImageArch, NetbootAssets};
use serde::{Deserialize, Serialize};
use smart_default::SmartDefault;
use std::collections::HashMap;
use strum::Display;
use validator::Validate;

use crate::{
    builder::{
        Builder,
        options::{
            arch::Arch, hostname::Hostname, image_name::ImageName, iso::Iso, locale::Locale,
            luks::Luks, minimum_size::MinimumSize, netboot::Netboot, ntp::Ntp, packages::Packages,
            timezone::Timezone, unix_users::UnixUsers,
        },
        netboot,
        qemu::{GuestConnection, OsCategory, QemuBuilder, serial_tty},
        sources::http_get,
        ssh::SshConnection,
    },
    enter, screenshot, wait_text_ocr, wait_text_serial,
};

use super::{BuildImage, BuildOutput};
use crate::builder::prompt::Prompt;

/// Produces [Alpine Linux](https://www.alpinelinux.org) images.
#[goldboot_macros::Os(architectures(Amd64, Arm64), alloy)]
#[derive(Clone, Serialize, Deserialize, Validate, Debug, SmartDefault, goldboot_macros::Prompt)]
#[serde(default)]
pub struct AlpineLinux {
    /// Name of the image this element is built into. Elements that share a
    /// name become one multiboot image.
    pub name: ImageName,

    #[serde(default)]
    pub arch: Arch,

    pub minimum_size: MinimumSize,

    /// Virtual CPUs of the VM that builds the image
    #[serde(default)]
    pub cpus: Cpus,

    /// Memory of the VM that builds the image
    #[serde(default)]
    pub memory: Memory,

    pub edition: AlpineEdition,
    #[serde(default)]
    pub hostname: Hostname,
    pub release: AlpineRelease,

    /// User accounts: `root`, whose password is set, and any others to create
    #[serde(default)]
    #[validate(nested)]
    #[default(UnixUsers::with_root("root"))]
    pub users: UnixUsers,

    /// Packages to install
    pub packages: Option<Packages>,

    /// System timezone
    #[serde(default)]
    pub timezone: Timezone,

    /// Locale and keyboard settings
    #[serde(default)]
    pub locale: Locale,

    /// Enable NTP time synchronization
    #[serde(default)]
    pub ntp: Ntp,

    /// Netboot machines into the image from the registry
    pub netboot: Option<Netboot>,

    /// LUKS disk encryption
    pub luks: Option<Luks>,

    /// Install media. Defaults to the ISO of `edition` for `arch` from the
    /// latest point release of `release`.
    pub iso: Option<Iso>,
}

/// The ISO of the default edition and release.
fn default_iso() -> Iso {
    Iso::with_sha256(
        "https://dl-cdn.alpinelinux.org/alpine/v3.25/releases/x86_64/alpine-standard-3.25.1-x86_64.iso",
        "13057c3b790989a1a37a7543818545152a78d6eb7e90c8cbe7b48e98fc19fbc9",
    )
    .unwrap()
}

impl AlpineLinux {
    /// The install media: the configured ISO, or else the edition's ISO from
    /// the release, looked up for any but the default.
    fn iso(&self) -> Result<Iso> {
        match &self.iso {
            Some(iso) => Ok(iso.clone()),
            None if matches!(self.edition, AlpineEdition::Standard)
                && matches!(self.release, AlpineRelease::V3_25)
                && self.arch.0 == ImageArch::Amd64 =>
            {
                Ok(default_iso())
            }
            None => fetch_alpine_iso(self.release, self.edition, self.arch.0),
        }
    }
}

/// Find the ISO of an edition from a release's latest point release.
fn fetch_alpine_iso(
    release: AlpineRelease,
    edition: AlpineEdition,
    arch: ImageArch,
) -> Result<Iso> {
    let arch = arch.gnu_name();
    let branch = match release {
        AlpineRelease::V3_25 => "v3.25",
        AlpineRelease::V3_24 => "v3.24",
        AlpineRelease::V3_23 => "v3.23",
        AlpineRelease::V3_22 => "v3.22",
        AlpineRelease::V3_21 => "v3.21",
        AlpineRelease::V3_20 => "v3.20",
        AlpineRelease::V3_19 => "v3.19",
        AlpineRelease::Edge => {
            bail!("Alpine edge has no release ISOs; give an `iso` to install it from")
        }
    };
    let flavor = match edition {
        AlpineEdition::Standard => "alpine-standard",
        AlpineEdition::Extended => "alpine-extended",
        AlpineEdition::Xen => "alpine-xen",
        AlpineEdition::RaspberryPi => {
            bail!("The Raspberry Pi edition of Alpine has no ISO to install it from")
        }
    };
    let directory = format!("https://dl-cdn.alpinelinux.org/alpine/{branch}/releases/{arch}");

    let releases = http_get(&format!("{directory}/latest-releases.yaml"))?.text()?;
    let Some((file, sha256)) = find_release_file(&releases, flavor) else {
        bail!("No {flavor} ISO listed in {directory}/latest-releases.yaml");
    };
    tracing::info!(file, "Using the latest Alpine point release");
    Iso::with_sha256(&format!("{directory}/{file}"), sha256)
}

/// The file name and SHA256 of a flavor's ISO in `latest-releases.yaml`: a
/// list of flat mappings, one per file of the release.
fn find_release_file<'a>(releases: &'a str, flavor: &str) -> Option<(&'a str, &'a str)> {
    releases.split("\n-").find_map(|entry| {
        let field = |name: &str| {
            entry.lines().find_map(|line| {
                let (key, value) = line.trim().split_once(':')?;
                (key == name).then(|| value.trim())
            })
        };
        let file = field("file")?;
        (field("flavor")? == flavor && file.ends_with(".iso")).then_some((file, field("sha256")?))
    })
}

/// The kernel modules and files that the netboot initrd has besides those of
/// mkinitfs' own features.
const NETBOOT_MODULES: &str = "\
kernel/drivers/nvme/host/nvme-tcp.ko*
kernel/drivers/net/usb
kernel/fs/overlayfs
kernel/net/packet/af_packet.ko*
kernel/arch/*/crypto/crc32*
kernel/crypto/crc32*
";
const NETBOOT_FILES: &str = "/usr/share/udhcpc/default.script\n";

/// Make an initrd that mounts the root filesystem from the registry, and
/// collect it along with the kernel. It's made in memory, because the installed
/// system has no use for it.
fn netboot_payload(ssh: &mut SshConnection) -> Result<NetbootAssets> {
    let init = netboot::init(ssh)?;
    ssh.run("mkdir -p /run/netboot/features")?;
    ssh.upload(init.as_bytes(), "/run/netboot/init")?;
    ssh.upload(
        NETBOOT_MODULES.as_bytes(),
        "/run/netboot/features/goldboot.modules",
    )?;
    ssh.upload(
        NETBOOT_FILES.as_bytes(),
        "/run/netboot/features/goldboot.files",
    )?;
    ssh.run(
        "mkinitfs -i /run/netboot/init -P /run/netboot/features \
         -F 'base ext4 network usb virtio goldboot' -o /run/netboot/initrd $(uname -r)",
    )?;

    // Named after the flavor, e.g. `lts`
    let release = ssh.exec_capture("uname -r")?;
    let (_, flavor) = release
        .trim()
        .rsplit_once('-')
        .with_context(|| format!("netboot: unexpected kernel release '{release}'"))?;
    let assets = netboot::collect(ssh, &format!("/boot/vmlinuz-{flavor}"), "/run/netboot/initrd")?;
    ssh.run("rm -r /run/netboot")?;
    Ok(assets)
}

/// Set the keymap of the installed system's console.
fn set_keymap(ssh: &mut SshConnection, keymap: &str) -> Result<()> {
    ssh.run("apk add --quiet --virtual .keymaps kbd-bkeymaps")?;
    let files = ssh.exec_capture("cd /usr/share/bkeymaps && ls */*.bmap.gz")?;
    // Given a keymap it doesn't find, setup-keymap asks for another forever
    let layout = keymap_layout(&files, keymap)?;
    ssh.run(&format!("setup-keymap {layout} {keymap}"))?;
    ssh.run("apk del --quiet .keymaps")
}

/// The layout that a keymap belongs to, which is the directory it's in.
/// `files` lists all of them, as `<layout>/<keymap>.bmap.gz`.
fn keymap_layout<'a>(files: &'a str, keymap: &str) -> Result<&'a str> {
    let keymaps = || {
        files
            .lines()
            .filter_map(|file| file.strip_suffix(".bmap.gz")?.split_once('/'))
    };
    if let Some((layout, _)) = keymaps().find(|(_, name)| *name == keymap) {
        return Ok(layout);
    }
    let similar: Vec<&str> = keymaps()
        .filter(|(layout, _)| keymap.split('-').next() == Some(*layout))
        .map(|(_, name)| name)
        .collect();
    if similar.is_empty() {
        bail!(
            "Alpine has no keymap '{keymap}' (see /usr/share/bkeymaps in its kbd-bkeymaps package)"
        );
    }
    bail!(
        "Alpine has no keymap '{keymap}', only {}",
        similar.join(", ")
    );
}

impl BuildImage for AlpineLinux {
    fn build(&self, worker: &Builder) -> Result<BuildOutput> {
        // An encrypted root needs the passphrase fed to setup-disk, typed at
        // every boot, and a GRUB core image with cryptodisk support, none of
        // which is done yet
        if self.luks.is_some() {
            bail!("LUKS encryption isn't supported for Alpine Linux yet");
        }

        // The names GRUB's target and the loaders on the ESP go by
        let (grub_target, efi_arch) = match self.arch.0 {
            ImageArch::Amd64 => ("x86_64-efi", "x64"),
            ImageArch::Arm64 => ("arm64-efi", "aa64"),
            arch => bail!("goldboot can't build Alpine Linux for {arch}"),
        };

        let qemu_builder = QemuBuilder::new(worker, OsCategory::Linux)
            .with_iso(&self.iso()?)?
            // Forward the host SSH port to the installed system's sshd so
            // the post-install configuration can connect after the reboot.
            .forward_ssh(22);
        let public_key = qemu_builder.ssh_public_key()?;

        // The config drive (/dev/vdb) carries the goldboot public key used
        // to reach the installed system over SSH.
        let mut qemu = qemu_builder
            .drive_files(HashMap::from([("public_key".to_string(), public_key)]))?
            .start()?;

        // Send boot command
        #[rustfmt::skip]
		qemu.vnc.run(vec![
			// How long the ISO takes to boot depends on the host, and what's
			// typed before the login prompt is up is lost
			wait_text_ocr!("login:"),
			// Root login
			enter!("root"),
			// Configure install
			// The keymap is set after the install, because setup-alpine would
			// load it here too, and what's typed below is for a US keyboard
			enter!("export KEYMAPOPTS='none'"),
			enter!(format!("export HOSTNAMEOPTS='-n {}'", self.hostname.0)),
			enter!(format!("export INTERFACESOPTS='
auto lo
iface lo inet loopback

auto eth0
iface eth0 inet dhcp
    hostname {}'", self.hostname.0)
			),
			enter!("export DNSOPTS='1.1.1.1'"),
			enter!(format!("export TIMEZONEOPTS='-z {}'", self.timezone.0)),
			enter!("export PROXYOPTS='none'"),
			// The first mirror is the official CDN; random mirrors (-r) fail
			// often. setup-alpine downloads the list unless it's given one,
			// and can't install anything when that fails. Enable the community
			// repository too (sudo and many packages live there).
			enter!("export MIRRORS='http://cdn.alpinelinux.org/'"),
			enter!("export APKREPOSOPTS='-c -1'"),
			enter!("export SSHDOPTS='-c openssh'"),
			// setup-alpine skips NTP under KVM, so it's set up after the install
			enter!("export NTPOPTS='-c none'"),
			enter!("export DISKOPTS='-m sys /dev/vda'"),
			// Start install (password, password confirmation, no user account,
			// erase-disk confirmation). The password is a placeholder until
			// the users' are set over SSH. Mirror the installer output to the
			// serial port so we can wait for it without OCR.
			enter!(format!("echo -e 'goldboot\ngoldboot\nno\ny' | setup-alpine 2>&1 | tee {}", serial_tty(self.arch.0))),
			wait_text_serial!("Installation is complete"),
			// Authorize the goldboot key on the installed system
			enter!("mount -t ext4 /dev/vda3 /mnt"),
			enter!("mkdir /goldboot && mount /dev/vdb /goldboot"),
			enter!("mkdir -p /mnt/root/.ssh && cp /goldboot/public_key /mnt/root/.ssh/authorized_keys"),
			enter!("chmod 700 /mnt/root/.ssh && chmod 600 /mnt/root/.ssh/authorized_keys"),
			enter!("umount /goldboot"),
			// Reboot into the installation. setup-alpine doesn't register a boot
			// entry, so add one for the removable-media loader on the ESP and
			// boot it next (the firmware would otherwise go back to the ISO).
			enter!("umount /mnt"),
			enter!(format!("apk add efibootmgr && efibootmgr -n $(efibootmgr -c -d /dev/vda -p 1 -L goldboot -l '\\EFI\\boot\\boot{efi_arch}.efi' | awk '/ goldboot/{{print substr($1,5,4)}}') && reboot")),
		])?;

        // Wait for SSH
        let mut ssh = qemu.ssh("root")?;
        // The installed system's console, before anything blanks it
        qemu.vnc.run(vec![screenshot!()])?;

        // Rebuild the GRUB core image with a filesystem-UUID search prefix.
        // grub-install embeds a partition-index prefix like
        // "(,gpt3)/boot/grub", which breaks when the multiboot merge
        // renumbers partitions; searching by UUID is index-independent.
        let rebuild_grub = format!("GRUB_TARGET={grub_target}\nEFI_ARCH={efi_arch}\n")
            + r#"set -e
ROOT_DEV=$(awk '$2=="/"{print $1}' /proc/mounts)
ROOT_UUID=$(blkid "$ROOT_DEV" | sed -n 's/.*UUID="\([^"]*\)".*/\1/p')
ESP=$(awk '$3=="vfat"{print $2; exit}' /proc/mounts)
[ -n "$ESP" ] || { mount -a; ESP=$(awk '$3=="vfat"{print $2; exit}' /proc/mounts); }
printf 'search.fs_uuid %s root\nset prefix=($root)/boot/grub\n' "$ROOT_UUID" > /tmp/load.cfg
grub-mkimage -O "$GRUB_TARGET" -p '' -c /tmp/load.cfg -o "$ESP/EFI/alpine/grub$EFI_ARCH.efi" \
    disk part_gpt fat ext2 search search_fs_uuid normal configfile linux echo test sleep
[ ! -f "$ESP/EFI/boot/boot$EFI_ARCH.efi" ] || cp "$ESP/EFI/alpine/grub$EFI_ARCH.efi" "$ESP/EFI/boot/boot$EFI_ARCH.efi""#;
        let code = ssh.exec(&rebuild_grub)?;
        if code != 0 {
            bail!("Failed to rebuild GRUB core image (exit code {code})");
        }

        // setup-alpine only puts the drivers of the build VM's kind of disk in
        // the initramfs, next to those for SATA, SCSI and USB
        ssh.run("sed -i 's/^features=\"/&nvme mmc /' /etc/mkinitfs/mkinitfs.conf && mkinitfs")?;

        set_keymap(&mut ssh, &self.locale.keyboard)?;

        // Install extra packages
        if let Some(packages) = &self.packages {
            if !packages.0.is_empty() {
                ssh.run(&format!("apk add {}", packages.0.join(" ")))?;
            }
        }

        if self.ntp.0 {
            ssh.run("apk add openntpd && rc-update add openntpd default")?;
        }

        // Create extra users
        for user in self.users.others() {
            ssh.run(&format!("adduser -D {}", user.username))?;
            if user.sudo {
                ssh.run("apk add sudo && echo '%wheel ALL=(ALL:ALL) ALL' > /etc/sudoers.d/wheel")?;
                ssh.run(&format!("addgroup {} wheel", user.username))?;
            }
        }
        self.users.set_passwords(&mut ssh)?;

        // Capture the netboot payload from the installed system
        let netboot = if self.netboot.is_some() {
            Some(netboot_payload(&mut ssh)?)
        } else {
            None
        };

        // The build's key must not stay authorized in the image
        ssh.run("rm -f /root/.ssh/authorized_keys")?;

        // Shutdown
        qemu.shutdown(ssh, "poweroff")?;
        Ok(BuildOutput { netboot })
    }
}

#[derive(Clone, Copy, Serialize, Deserialize, Debug, Display, Default, goldboot_macros::Prompt)]
#[prompt("Choose an edition")]
pub enum AlpineEdition {
    #[default]
    Standard,
    Extended,
    RaspberryPi,
    Xen,
}

#[derive(Clone, Copy, Serialize, Deserialize, Debug, Default)]
pub enum AlpineRelease {
    #[default]
    #[serde(rename = "v3.25")]
    V3_25,
    #[serde(rename = "v3.24")]
    V3_24,
    #[serde(rename = "v3.23")]
    V3_23,
    #[serde(rename = "v3.22")]
    V3_22,
    #[serde(rename = "v3.21")]
    V3_21,
    #[serde(rename = "v3.20")]
    V3_20,
    #[serde(rename = "v3.19")]
    V3_19,
    Edge,
}

impl Prompt for AlpineRelease {}

#[cfg(test)]
mod tests {
    use super::*;

    const RELEASES: &str = r#"---
-
  title: "Mini root filesystem"
  desc: |
    Minimal root filesystem.
    For use in containers
  branch: v3.21
  flavor: alpine-minirootfs
  file: alpine-minirootfs-3.21.10-x86_64.tar.gz
  time: 09:27:25
  sha256: d225c786541b5ae5ba006ef541701d9ecc7e732bd16317c08adfb93212345efa
-
  title: "Standard"
  desc: |
    Alpine as it was intended.
  branch: v3.21
  flavor: alpine-standard
  file: alpine-standard-3.21.10-x86_64.iso
  time: 09:28:14
  sha256: cd2b641ceccb5bc8e0d9a564c71a7befa2eb34784caf202a6d17f8c6372efa98
"#;

    #[test]
    fn release_file_is_found_by_flavor() {
        assert_eq!(
            find_release_file(RELEASES, "alpine-standard"),
            Some((
                "alpine-standard-3.21.10-x86_64.iso",
                "cd2b641ceccb5bc8e0d9a564c71a7befa2eb34784caf202a6d17f8c6372efa98"
            ))
        );
        // Not an ISO
        assert_eq!(find_release_file(RELEASES, "alpine-minirootfs"), None);
        assert_eq!(find_release_file(RELEASES, "alpine-extended"), None);
    }

    #[test]
    fn keymap_is_found_in_its_layout() {
        let files = "de/de-nodeadkeys.bmap.gz\nde/de.bmap.gz\nfi/fi-classic.bmap.gz\nus/us.bmap.gz";
        for (keymap, layout) in [("us", "us"), ("de", "de"), ("de-nodeadkeys", "de")] {
            assert_eq!(keymap_layout(files, keymap).unwrap(), layout);
        }
        for (keymap, message) in [
            ("de-latin1", "only de-nodeadkeys, de"),
            ("fi", "only fi-classic"),
            ("german", "kbd-bkeymaps"),
            ("", "kbd-bkeymaps"),
        ] {
            let e = keymap_layout(files, keymap).unwrap_err();
            assert!(e.to_string().contains(message), "{keymap}: {e:#}");
        }
    }

    #[test]
    fn default_release_uses_the_pinned_iso() -> Result<()> {
        assert_eq!(AlpineLinux::default().iso()?.url, default_iso().url);
        Ok(())
    }
}
