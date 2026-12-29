# shellcheck shell=sh source=../live.sh
# Install openSUSE onto /dev/vda with zypper, from the live system of a
# Tumbleweed Rescue CD. Takes, besides what live.sh lists:
#   GB_RELEASE        tumbleweed, or a version of Leap, e.g. 16.0
set -eu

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

# The live system's services have mount namespaces of their own, where copies
# of the mounts below would keep the disk busy after they're unmounted here
mount --make-rprivate /

make_filesystems opensuse 512M /boot/efi

# Package scripts expect a running system's file systems
mount_live dev proc sys
# Without the firmware's variables, the boot loader goes where firmware looks
# by default, because deployed images start out with empty NVRAM
umount "$TARGET/sys/firmware/efi/efivars"

zypp() {
	zypper --root "$TARGET" --non-interactive "$@"
}

use_generic_initramfs

# The initramfs and GRUB's menu name the root file system
write_fstab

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

set_timezone

check_keymap /usr/share/kbd/keymaps
printf 'KEYMAP=%s\n' "$GB_KEYBOARD" >"$TARGET/etc/vconsole.conf"

# The base system only has a few locales
has_locale() {
	in_target locale -a | grep -qix "$(echo "$GB_LANG" | sed 's/UTF-8$/utf8/')"
}
has_locale || zypp install glibc-locale
has_locale || fail "openSUSE has no locale '$GB_LANG'"
printf 'LANG=%s\n' "$GB_LANG" >"$TARGET/etc/locale.conf"

create_users wheel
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
finish
