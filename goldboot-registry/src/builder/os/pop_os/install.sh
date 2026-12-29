# shellcheck shell=sh source=../live.sh
# Install Pop!_OS onto /dev/vda with distinst, the installer's own backend,
# then configure the installed system from a chroot. Run from the live session.
# Takes, besides what live.sh lists:
#   GB_USERNAME, GB_PASSWORD  the primary user, which distinst creates
set -eux

# The ESP holds the kernels, so it's as large as the installer makes it.
# distinst installs systemd-boot to the removable-media path as well. The
# password is a placeholder until chpasswd sets them all.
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
	--password goldboot \
	--profile_icon /usr/share/pixmaps/faces/pop-robot.png

mkdir -p "$TARGET"
mount "$ROOT" "$TARGET"
mount "$ESP" "$TARGET/boot/efi"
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
set_timezone
printf '%s\n' "$GB_TIMEZONE" >"$TARGET/etc/timezone"

create_users sudo
# In a here-document, which `set -x` doesn't write to the build's log
in_target chpasswd <<EOF
$GB_USERNAME:$GB_PASSWORD
$GB_PASSWORDS
EOF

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
