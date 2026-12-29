#!/bin/sh
# Install openSUSE onto /dev/vda with zypper, run as root from the live system
# of a Tumbleweed Rescue CD. Takes:
#   GB_HOSTNAME
#   GB_USERS          more users, one per line as name:sudo
#   GB_PASSWORDS      root's and their passwords, as chpasswd reads them
#   GB_PACKAGES       packages to install, space separated
#   GB_RELEASE        tumbleweed, or a version of Leap, e.g. 16.0
#   GB_KEYBOARD       a keymap, e.g. us
#   GB_LANG           e.g. en_US.UTF-8
#   GB_TIMEZONE       e.g. America/New_York
#   GB_NTP            true or false
set -eu

DISK=/dev/vda
ESP=${DISK}1
ROOT=${DISK}2
TARGET=/mnt/goldboot

case "$GB_RELEASE" in
tumbleweed)
	REPO=https://download.opensuse.org/tumbleweed/repo/oss
	REPOS_PACKAGE=openSUSE-repos-Tumbleweed
	;;
*)
	REPO=https://download.opensuse.org/distribution/leap/$GB_RELEASE/repo/oss/x86_64
	REPOS_PACKAGE=openSUSE-repos-Leap
	;;
esac

fail() {
	echo "$*" >&2
	exit 1
}

# The live system's services have mount namespaces of their own, where copies
# of the mounts below would keep the disk busy after they're unmounted here
mount --make-rprivate /

sfdisk "$DISK" <<EOF
label: gpt
size=512M, type=uefi, name=EFI
type=linux, name=opensuse
EOF
udevadm settle
mkfs.vfat -F 32 -n EFI "$ESP"
mkfs.ext4 -q -F -L opensuse "$ROOT"
mkdir -p "$TARGET"
mount "$ROOT" "$TARGET"
mkdir -p "$TARGET/boot/efi"
mount "$ESP" "$TARGET/boot/efi"

# Package scripts expect a running system's file systems
mkdir -p "$TARGET/dev" "$TARGET/proc" "$TARGET/sys"
for d in dev proc sys; do
	mount --rbind "/$d" "$TARGET/$d"
done
# Without the firmware's variables, the boot loader goes where firmware looks
# by default, because deployed images start out with empty NVRAM
umount "$TARGET/sys/firmware/efi/efivars"

in_target() {
	chroot "$TARGET" "$@"
}

zypp() {
	zypper --root "$TARGET" --non-interactive "$@"
}

# The image is deployed to other hardware than the build VM's
mkdir -p "$TARGET/etc/dracut.conf.d"
echo 'hostonly="no"' >"$TARGET/etc/dracut.conf.d/goldboot.conf"

# The initramfs and GRUB's menu name the root file system
mkdir -p "$TARGET/etc"
cat >"$TARGET/etc/fstab" <<EOF
UUID=$(blkid -s UUID -o value "$ROOT") / ext4 defaults 0 1
UUID=$(blkid -s UUID -o value "$ESP") /boot/efi vfat defaults 0 2
EOF

# The keys that packages are signed with, which the live system came with
rpm --root "$TARGET" --import /usr/lib/rpm/gnupg/keys/*.asc

# Only for the install: the release's own package configures its repositories
zypp addrepo "$REPO" goldboot
zypp refresh
# shellcheck disable=SC2086
zypp install patterns-base-enhanced_base patterns-base-selinux "$REPOS_PACKAGE" dracut \
	grub2-x86_64-efi shim NetworkManager chrony sudo-policy-wheel-auth-self \
	kbd timezone $GB_PACKAGES
# By itself, because the kernel's scripts use what the packages above install
zypp install kernel-default

printf '%s\n' "$GB_HOSTNAME" >"$TARGET/etc/hostname"

[ -f "$TARGET/usr/share/zoneinfo/$GB_TIMEZONE" ] || fail "There's no time zone '$GB_TIMEZONE'"
ln -sfn "/usr/share/zoneinfo/$GB_TIMEZONE" "$TARGET/etc/localtime"

find "$TARGET/usr/share/kbd/keymaps" -name "$GB_KEYBOARD.map.gz" | grep -q . ||
	fail "openSUSE has no keymap '$GB_KEYBOARD'"
printf 'KEYMAP=%s\n' "$GB_KEYBOARD" >"$TARGET/etc/vconsole.conf"

# The base system only has a few locales
has_locale() {
	in_target locale -a | grep -qix "$(echo "$GB_LANG" | sed 's/UTF-8$/utf8/')"
}
has_locale || zypp install glibc-locale
has_locale || fail "openSUSE has no locale '$GB_LANG'"
printf 'LANG=%s\n' "$GB_LANG" >"$TARGET/etc/locale.conf"

printf '%s\n' "$GB_USERS" | while IFS=: read -r name sudo; do
	[ -n "$name" ] || continue
	in_target useradd -m -s /bin/bash "$name"
	if [ "$sudo" = 1 ]; then
		in_target usermod -aG wheel "$name"
	fi
done
printf '%s\n' "$GB_PASSWORDS" | in_target chpasswd

in_target systemctl enable NetworkManager chronyd
# Masked, because the first boot enables what the presets name again
[ "$GB_NTP" = true ] || in_target systemctl mask chronyd

# What the installer sets up: a boot loader that Secure Boot lets through, and
# SELinux
cat >"$TARGET/etc/sysconfig/bootloader" <<EOF
LOADER_TYPE="grub2-efi"
SECURE_BOOT="yes"
EOF
sed -i 's/^GRUB_CMDLINE_LINUX_DEFAULT=.*/GRUB_CMDLINE_LINUX_DEFAULT="security=selinux selinux=1 enforcing=1"/' \
	"$TARGET/etc/default/grub"
in_target update-bootloader --install
in_target dracut --force --regenerate-all
in_target update-bootloader --config
test -f "$TARGET/boot/efi/EFI/BOOT/BOOTX64.EFI"
grep -q vmlinuz "$TARGET/boot/grub2/grub.cfg"

# The live system runs without SELinux, so nothing has a label yet
in_target setfiles -F -e /dev -e /proc -e /sys \
	/etc/selinux/targeted/contexts/files/file_contexts /

zypp removerepo goldboot
zypp clean --all
fstrim "$TARGET"
umount -R "$TARGET"
sync
