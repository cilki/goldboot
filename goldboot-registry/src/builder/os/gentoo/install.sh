#!/bin/sh
# Install Gentoo onto /dev/vda from a stage 3 archive and the packages of
# Gentoo's binary host, run as root from the live system of the minimal
# installation CD. Takes:
#   GB_HOSTNAME
#   GB_USERS          more users, one per line as name:sudo
#   GB_PASSWORDS      root's and their passwords, as chpasswd reads them
#   GB_PACKAGES       packages to install, space separated
#   GB_INIT           openrc or systemd
#   GB_KEYBOARD       a keymap, e.g. us
#   GB_LANG           e.g. en_US.UTF-8
#   GB_TIMEZONE       e.g. America/New_York
#   GB_NTP            true or false
set -eu

DISK=/dev/vda
ESP=${DISK}1
ROOT=${DISK}2
TARGET=/mnt/gentoo
AUTOBUILDS=https://distfiles.gentoo.org/releases/amd64/autobuilds

fail() {
	echo "$*" >&2
	exit 1
}

sfdisk "$DISK" <<EOF
label: gpt
size=256M, type=uefi, name=EFI
type=linux, name=gentoo
EOF
udevadm settle
mkfs.vfat -F 32 -n EFI "$ESP"
mkfs.ext4 -q -F -L gentoo "$ROOT"
mkdir -p "$TARGET"
mount "$ROOT" "$TARGET"
mkdir -p "$TARGET/efi"
mount "$ESP" "$TARGET/efi"

# The newest stage 3, signed with the key that the live system came with
stage3=$(wget -qO- "$AUTOBUILDS/latest-stage3-amd64-$GB_INIT.txt" |
	awk '$1 ~ /\.tar\.xz$/ { print $1; exit }')
[ -n "$stage3" ] || fail "Gentoo lists no stage 3 for $GB_INIT"
archive=$TARGET/${stage3##*/}
wget -q -O "$archive" "$AUTOBUILDS/$stage3"
wget -q -O "$archive.asc" "$AUTOBUILDS/$stage3.asc"
GNUPGHOME=$(mktemp -d)
export GNUPGHOME
gpg --quiet --import /usr/share/openpgp-keys/gentoo-release.asc
gpg --verify "$archive.asc" "$archive"
tar xpf "$archive" --xattrs-include='*.*' --numeric-owner -C "$TARGET"
rm "$archive" "$archive.asc"

cat >>"$TARGET/etc/portage/make.conf" <<EOF

# Install Gentoo's own builds of packages where it has them
FEATURES="\${FEATURES} getbinpkg binpkg-request-signature"
EOF
mkdir -p "$TARGET/etc/portage/package.use" "$TARGET/etc/portage/package.license"
# Kernels come with an initramfs and an entry in GRUB's menu
echo 'sys-kernel/installkernel dracut grub' >"$TARGET/etc/portage/package.use/installkernel"
# Uncompressed, the firmware takes 2 GiB
echo 'sys-kernel/linux-firmware compress-zstd deduplicate' \
	>"$TARGET/etc/portage/package.use/linux-firmware"
echo 'sys-kernel/linux-firmware linux-fw-redistributable' \
	>"$TARGET/etc/portage/package.license/linux-firmware"

# The image is deployed to other hardware than the build VM's
mkdir -p "$TARGET/etc/dracut.conf.d"
echo 'hostonly="no"' >"$TARGET/etc/dracut.conf.d/goldboot.conf"

cat >"$TARGET/etc/fstab" <<EOF
UUID=$(blkid -s UUID -o value "$ROOT") / ext4 defaults 0 1
UUID=$(blkid -s UUID -o value "$ESP") /efi vfat defaults 0 2
EOF

cp -L /etc/resolv.conf "$TARGET/etc/resolv.conf"
mount -t proc /proc "$TARGET/proc"
for d in sys dev run; do
	mount --rbind "/$d" "$TARGET/$d"
	mount --make-rslave "$TARGET/$d"
done
# With the firmware's variables, GRUB's menu gets an entry for each of the
# build VM's boot entries
umount "$TARGET/sys/firmware/efi/efivars"

# In a login shell, for the environment that Portage's tools expect
in_target() {
	chroot "$TARGET" /bin/bash -lc '"$@"' in_target "$@"
}

# Portage's default draws a progress bar for every download. The variables are
# Portage's to expand.
# shellcheck disable=SC2016
export FETCHCOMMAND='wget -nv -t 3 -T 60 -O "${DISTDIR}/${FILE}" "${URI}"'
# shellcheck disable=SC2016
export RESUMECOMMAND='wget -nv -c -t 3 -T 60 -O "${DISTDIR}/${FILE}" "${URI}"'

in_target emerge-webrsync --quiet

packages="sys-kernel/gentoo-kernel-bin sys-kernel/linux-firmware sys-boot/grub
	net-misc/dhcpcd app-admin/sudo"
# systemd synchronizes the time itself
[ "$GB_NTP" != true ] || [ "$GB_INIT" = systemd ] || packages="$packages net-misc/chrony"
# shellcheck disable=SC2086
in_target emerge --quiet --noreplace $packages $GB_PACKAGES

printf '%s\n' "$GB_HOSTNAME" >"$TARGET/etc/hostname"

[ -f "$TARGET/usr/share/zoneinfo/$GB_TIMEZONE" ] || fail "There's no time zone '$GB_TIMEZONE'"
ln -sfn "../usr/share/zoneinfo/$GB_TIMEZONE" "$TARGET/etc/localtime"

charset=${GB_LANG#*.}
grep -qx "$GB_LANG $charset" "$TARGET/usr/share/i18n/SUPPORTED" ||
	fail "Gentoo has no locale '$GB_LANG'"
printf '%s %s\n' "$GB_LANG" "$charset" >>"$TARGET/etc/locale.gen"
in_target locale-gen --quiet

find "$TARGET/usr/share/keymaps" -name "$GB_KEYBOARD.map.gz" | grep -q . ||
	fail "Gentoo has no keymap '$GB_KEYBOARD'"

case "$GB_INIT" in
systemd)
	printf 'LANG=%s\n' "$GB_LANG" >"$TARGET/etc/locale.conf"
	printf 'KEYMAP=%s\n' "$GB_KEYBOARD" >"$TARGET/etc/vconsole.conf"
	in_target systemctl preset-all --preset-mode=enable-only
	in_target systemctl enable dhcpcd
	# Masked, because the first boot enables what the presets name again
	[ "$GB_NTP" = true ] || in_target systemctl mask systemd-timesyncd
	# Every machine the image is deployed to makes its own
	echo uninitialized >"$TARGET/etc/machine-id"
	;;
*)
	printf 'LANG="%s"\n' "$GB_LANG" >"$TARGET/etc/env.d/02locale"
	in_target env-update
	printf '%s\n' "$GB_TIMEZONE" >"$TARGET/etc/timezone"
	printf 'hostname="%s"\n' "$GB_HOSTNAME" >"$TARGET/etc/conf.d/hostname"
	sed -i "s/^keymap=.*/keymap=\"$GB_KEYBOARD\"/" "$TARGET/etc/conf.d/keymaps"
	in_target rc-update add dhcpcd default
	[ "$GB_NTP" != true ] || in_target rc-update add chronyd default
	;;
esac

printf '%s\n' "$GB_USERS" | while IFS=: read -r name sudo; do
	[ -n "$name" ] || continue
	in_target useradd -m -s /bin/bash "$name"
	if [ "$sudo" = 1 ]; then
		in_target usermod -aG wheel "$name"
	fi
done
# Hashed like PAM does, which chpasswd otherwise goes through, and which
# objects to passwords it finds weak
printf '%s\n' "$GB_PASSWORDS" | chroot "$TARGET" chpasswd -c YESCRYPT
mkdir -p "$TARGET/etc/sudoers.d"
echo '%wheel ALL=(ALL:ALL) ALL' >"$TARGET/etc/sudoers.d/wheel"
chmod 440 "$TARGET/etc/sudoers.d/wheel"

# Where firmware looks by default, because deployed images start out with
# empty NVRAM
in_target grub-install --target=x86_64-efi --efi-directory=/efi --removable --no-nvram
in_target grub-mkconfig -o /boot/grub/grub.cfg
test -f "$TARGET/efi/EFI/BOOT/BOOTX64.EFI"
grep -q '^[[:space:]]*linux[[:space:]]' "$TARGET/boot/grub/grub.cfg"

# The build VM's resolver
rm "$TARGET/etc/resolv.conf"
rm -rf "$TARGET"/var/cache/distfiles/* "$TARGET"/var/cache/binpkgs/* "$TARGET"/var/tmp/portage/*
fstrim "$TARGET"
umount -R "$TARGET"
sync
