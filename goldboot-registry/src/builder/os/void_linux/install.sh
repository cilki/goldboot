# shellcheck shell=sh source=../live.sh
# Install Void Linux onto /dev/vda from its live system. Takes, besides what
# live.sh lists:
#   GB_LIBC           glibc or musl
set -eu

LIVE_REPO=https://repo-default.voidlinux.org/current
case "$GB_LIBC" in
musl) XBPS_TARGET_ARCH=x86_64-musl REPO=$LIVE_REPO/musl ;;
*) XBPS_TARGET_ARCH=x86_64 REPO=$LIVE_REPO ;;
esac

# The ISO's can be too old for the repository
xbps-install -Syu -R "$LIVE_REPO" xbps

make_filesystems void 256M /boot/efi

# The keys that packages are signed with
mkdir -p "$TARGET/var/db/xbps/keys"
cp /var/db/xbps/keys/* "$TARGET/var/db/xbps/keys/"

use_generic_initramfs

[ "$GB_NTP" != true ] || GB_PACKAGES="$GB_PACKAGES chrony"
# shellcheck disable=SC2086
XBPS_ARCH=$XBPS_TARGET_ARCH xbps-install -Sy -R "$REPO" -r "$TARGET" \
	base-system grub-x86_64-efi $GB_PACKAGES

mount_live dev proc sys

printf '%s\n' "$GB_HOSTNAME" >"$TARGET/etc/hostname"

set_timezone

check_keymap /usr/share/kbd/keymaps
printf 'KEYMAP="%s"\n' "$GB_KEYBOARD" >>"$TARGET/etc/rc.conf"

if [ "$GB_LIBC" != musl ]; then
	grep -q "^#* *$GB_LANG " "$TARGET/etc/default/libc-locales" ||
		fail "Void has no locale '$GB_LANG'"
	sed -i "s/^#* *\($GB_LANG .*\)/\1/" "$TARGET/etc/default/libc-locales"
	printf 'LANG=%s\n' "$GB_LANG" >"$TARGET/etc/locale.conf"
fi

write_fstab
echo 'tmpfs /tmp tmpfs defaults,nosuid,nodev 0 0' >>"$TARGET/etc/fstab"

create_users wheel
printf '%s\n' "$GB_PASSWORDS" | in_target chpasswd -c SHA512
let_wheel_sudo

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
finish
