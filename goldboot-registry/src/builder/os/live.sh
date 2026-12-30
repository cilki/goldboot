#!/bin/sh
# What the install.sh of several distributions share, which this goes ahead of.
# They're run as root from a live system, and take:
#   GB_HOSTNAME
#   GB_USERS          more users, one per line as name:sudo
#   GB_PASSWORDS      root's and their passwords, as chpasswd reads them
#   GB_PACKAGES       packages to install, space separated
#   GB_KEYBOARD       a keymap, e.g. us
#   GB_LANG           e.g. en_US.UTF-8
#   GB_TIMEZONE       e.g. America/New_York
#   GB_NTP            true or false

DISK=/dev/vda
ESP=${DISK}1
ROOT=${DISK}2
TARGET=/mnt/goldboot

fail() {
	echo "$*" >&2
	exit 1
}

in_target() {
	chroot "$TARGET" "$@"
}

# Partition the disk and mount it at $TARGET. Takes the name of the root file
# system, the size of the ESP, and where the ESP is mounted.
make_filesystems() {
	ESP_DIR=$3
	sfdisk "$DISK" <<EOF
label: gpt
size=$2, type=uefi, name=EFI
type=linux, name=$1
EOF
	udevadm settle
	mkfs.vfat -F 32 -n EFI "$ESP"
	mkfs.ext4 -q -F -L "$1" "$ROOT"
	mkdir -p "$TARGET"
	mount "$ROOT" "$TARGET"
	mkdir -p "$TARGET$ESP_DIR"
	mount "$ESP" "$TARGET$ESP_DIR"
}

write_fstab() {
	mkdir -p "$TARGET/etc"
	cat >"$TARGET/etc/fstab" <<EOF
UUID=$(blkid -s UUID -o value "$ROOT") / ext4 defaults 0 1
UUID=$(blkid -s UUID -o value "$ESP") $ESP_DIR vfat defaults 0 2
EOF
}

# Mount the given directories of the live system for commands in $TARGET
mount_live() {
	for d in "$@"; do
		mkdir -p "$TARGET/$d"
		mount --rbind "/$d" "$TARGET/$d"
		mount --make-rslave "$TARGET/$d"
	done
}

# Have dracut make an initramfs for any hardware, because the image is deployed
# to other hardware than the build VM's
use_generic_initramfs() {
	mkdir -p "$TARGET/etc/dracut.conf.d"
	echo 'hostonly="no"' >"$TARGET/etc/dracut.conf.d/goldboot.conf"
}

set_timezone() {
	[ -f "$TARGET/usr/share/zoneinfo/$GB_TIMEZONE" ] ||
		fail "There's no time zone '$GB_TIMEZONE'"
	ln -sfn "../usr/share/zoneinfo/$GB_TIMEZONE" "$TARGET/etc/localtime"
}

# Fail unless the installed system has the keymap in the given directory
check_keymap() {
	find "$TARGET$1" -name "$GB_KEYBOARD.map.gz" | grep -q . ||
		fail "There's no keymap '$GB_KEYBOARD'"
}

# Create the users, without passwords. The ones with sudo join the given group.
create_users() {
	printf '%s\n' "$GB_USERS" | while IFS=: read -r name sudo; do
		[ -n "$name" ] || continue
		in_target useradd -m -s /bin/bash "$name"
		if [ "$sudo" = 1 ]; then
			in_target usermod -aG "$1" "$name"
		fi
	done
}

# Set everyone's password, with the given options of chpasswd. When these say how
# to hash, chpasswd hashes all it's given with one salt, so it gets one user at a
# time.
set_passwords() {
	printf '%s\n' "$GB_PASSWORDS" | while IFS= read -r line; do
		printf '%s\n' "$line" | in_target chpasswd "$@"
	done
}

let_wheel_sudo() {
	mkdir -p "$TARGET/etc/sudoers.d"
	echo '%wheel ALL=(ALL:ALL) ALL' >"$TARGET/etc/sudoers.d/wheel"
	chmod 440 "$TARGET/etc/sudoers.d/wheel"
}

# Leave the free space out of the image, and unmount it
finish() {
	fstrim "$TARGET"
	umount -R "$TARGET"
	sync
}

