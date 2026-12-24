#!/bin/sh
# Install Pop!_OS onto /dev/vda with distinst, the installer's own backend,
# then configure the installed system from a chroot. Run as root from the live
# session. Takes:
#   GB_HOSTNAME, GB_KEYBOARD, GB_LANG, GB_TIMEZONE
#   GB_USERNAME, GB_PASSWORD  the primary user, which distinst creates
#   GB_ROOT_PASSWORD          root's password
#   GB_USERS                  more users, one per line as name:sudo:password
#   GB_PACKAGES               packages to install, space separated
#   GB_NTP                    "true" to keep time synchronization enabled
set -eux

DISK=/dev/vda
TARGET=/mnt/goldboot

# The ESP holds the kernels, so it's as large as the installer makes it.
# distinst installs systemd-boot to the removable-media path as well.
distinst \
	-s /cdrom/casper/filesystem.squashfs \
	-r /cdrom/casper/filesystem.manifest-remove \
	-h "$GB_HOSTNAME" \
	-k "$GB_KEYBOARD" \
	-l "$GB_LANG" \
	--tz "$GB_TIMEZONE" \
	-b "$DISK" \
	-t "$DISK:gpt" \
	-n "$DISK:primary:start:1024M:fat32:mount=/boot/efi:flags=esp" \
	-n "$DISK:primary:1024M:end:ext4:mount=/" \
	--username "$GB_USERNAME" \
	--realname "$GB_USERNAME" \
	--password "$GB_PASSWORD" \
	--profile_icon /usr/share/pixmaps/faces/pop-robot.png

mkdir -p "$TARGET"
mount "${DISK}2" "$TARGET"
mount "${DISK}1" "$TARGET/boot/efi"
test -f "$TARGET/boot/efi/EFI/BOOT/BOOTX64.EFI"
# /run for the live system's resolver, which the installed resolv.conf points
# to
for d in dev dev/pts proc sys run; do
	mount --bind "/$d" "$TARGET/$d"
done

in_target() {
	chroot "$TARGET" env DEBIAN_FRONTEND=noninteractive "$@"
}

# distinst writes the zone's data to /etc/timezone and leaves /etc/localtime
# at UTC
test -f "$TARGET/usr/share/zoneinfo/$GB_TIMEZONE"
ln -sfn "/usr/share/zoneinfo/$GB_TIMEZONE" "$TARGET/etc/localtime"
printf '%s\n' "$GB_TIMEZONE" >"$TARGET/etc/timezone"

printf '%s\n' "root:$GB_ROOT_PASSWORD" | in_target chpasswd

printf '%s\n' "$GB_USERS" | while IFS= read -r user; do
	# Not split by read, which can drop a colon the password ends in
	name=${user%%:*} user=${user#*:}
	sudo=${user%%:*} password=${user#*:}
	[ -n "$name" ] || continue
	in_target useradd -m -s /bin/bash "$name"
	printf '%s\n' "$name:$password" | in_target chpasswd
	if [ "$sudo" = 1 ]; then
		in_target usermod -aG sudo "$name"
	fi
done

if [ -n "$GB_PACKAGES" ]; then
	in_target apt-get -y update
	# shellcheck disable=SC2086
	in_target apt-get -y install $GB_PACKAGES
	in_target apt-get -y clean
fi

if [ "$GB_NTP" != true ]; then
	in_target systemctl mask systemd-timesyncd.service
fi

for d in run sys proc dev/pts dev boot/efi; do
	umount "$TARGET/$d"
done
umount "$TARGET"
sync
