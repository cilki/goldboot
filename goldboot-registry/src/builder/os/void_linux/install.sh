#!/bin/sh
# Install Void Linux onto /dev/vda, run as root from its live system. Takes:
#   GB_HOSTNAME
#   GB_ROOT_PASSWORD  root's password
#   GB_USERS          more users, one per line as name:sudo:password
#   GB_PACKAGES       packages to install, space separated
#   GB_LIBC           glibc or musl
#   GB_KEYBOARD       a keymap, e.g. us
#   GB_LANG           e.g. en_US.UTF-8
#   GB_TIMEZONE       e.g. America/New_York
#   GB_NTP            true or false
set -eu

DISK=/dev/vda
ESP=${DISK}1
ROOT=${DISK}2
TARGET=/mnt/goldboot

LIVE_REPO=https://repo-default.voidlinux.org/current
case "$GB_LIBC" in
musl) XBPS_TARGET_ARCH=x86_64-musl REPO=$LIVE_REPO/musl ;;
*) XBPS_TARGET_ARCH=x86_64 REPO=$LIVE_REPO ;;
esac

fail() {
	echo "$*" >&2
	exit 1
}

# The ISO's can be too old for the repository
xbps-install -Syu -R "$LIVE_REPO" xbps

sfdisk "$DISK" <<EOF
label: gpt
size=256M, type=uefi, name=EFI
type=linux, name=void
EOF
udevadm settle
mkfs.vfat -F 32 -n EFI "$ESP"
mkfs.ext4 -q -F -L void "$ROOT"
mkdir -p "$TARGET"
mount "$ROOT" "$TARGET"
mkdir -p "$TARGET/boot/efi"
mount "$ESP" "$TARGET/boot/efi"

# The keys that packages are signed with
mkdir -p "$TARGET/var/db/xbps/keys"
cp /var/db/xbps/keys/* "$TARGET/var/db/xbps/keys/"

# The image is deployed to other hardware than the build VM's
mkdir -p "$TARGET/etc/dracut.conf.d"
echo 'hostonly=no' >"$TARGET/etc/dracut.conf.d/goldboot.conf"

[ "$GB_NTP" != true ] || GB_PACKAGES="$GB_PACKAGES chrony"
# shellcheck disable=SC2086
XBPS_ARCH=$XBPS_TARGET_ARCH xbps-install -Sy -R "$REPO" -r "$TARGET" \
	base-system grub-x86_64-efi $GB_PACKAGES

for d in dev proc sys; do
	mount --rbind "/$d" "$TARGET/$d"
	mount --make-rslave "$TARGET/$d"
done

in_target() {
	chroot "$TARGET" "$@"
}

printf '%s\n' "$GB_HOSTNAME" >"$TARGET/etc/hostname"

[ -f "$TARGET/usr/share/zoneinfo/$GB_TIMEZONE" ] || fail "There's no time zone '$GB_TIMEZONE'"
ln -sfn "/usr/share/zoneinfo/$GB_TIMEZONE" "$TARGET/etc/localtime"

find "$TARGET/usr/share/kbd/keymaps" -name "$GB_KEYBOARD.map.gz" | grep -q . ||
	fail "Void has no keymap '$GB_KEYBOARD'"
printf 'KEYMAP="%s"\n' "$GB_KEYBOARD" >>"$TARGET/etc/rc.conf"

if [ "$GB_LIBC" != musl ]; then
	grep -q "^#* *$GB_LANG " "$TARGET/etc/default/libc-locales" ||
		fail "Void has no locale '$GB_LANG'"
	sed -i "s/^#* *\($GB_LANG .*\)/\1/" "$TARGET/etc/default/libc-locales"
	printf 'LANG=%s\n' "$GB_LANG" >"$TARGET/etc/locale.conf"
fi

cat >"$TARGET/etc/fstab" <<EOF
UUID=$(blkid -s UUID -o value "$ROOT") / ext4 defaults 0 1
UUID=$(blkid -s UUID -o value "$ESP") /boot/efi vfat defaults 0 2
tmpfs /tmp tmpfs defaults,nosuid,nodev 0 0
EOF

printf '%s\n' "root:$GB_ROOT_PASSWORD" | in_target chpasswd -c SHA512
printf '%s\n' "$GB_USERS" | while IFS= read -r user; do
	# Not split by read, which can drop a colon the password ends in
	name=${user%%:*} user=${user#*:}
	sudo=${user%%:*} password=${user#*:}
	[ -n "$name" ] || continue
	in_target useradd -m -s /bin/bash "$name"
	printf '%s\n' "$name:$password" | in_target chpasswd -c SHA512
	if [ "$sudo" = 1 ]; then
		in_target usermod -aG wheel "$name"
	fi
done
echo '%wheel ALL=(ALL:ALL) ALL' >"$TARGET/etc/sudoers.d/wheel"
chmod 440 "$TARGET/etc/sudoers.d/wheel"

services=dhcpcd
[ "$GB_NTP" != true ] || services="$services chronyd"
for service in $services; do
	ln -sfn "/etc/sv/$service" "$TARGET/etc/runit/runsvdir/default/$service"
done

# Where firmware looks by default, because deployed images start out with
# empty NVRAM
in_target grub-install --target=x86_64-efi --efi-directory=/boot/efi \
	--removable --no-nvram
# Generates the locales, the initramfs and GRUB's menu
in_target xbps-reconfigure -fa
test -f "$TARGET/boot/efi/EFI/BOOT/BOOTX64.EFI"
grep -q vmlinuz "$TARGET/boot/grub/grub.cfg"

rm -rf "$TARGET"/var/cache/xbps/*
fstrim "$TARGET"
umount -R "$TARGET"
sync
