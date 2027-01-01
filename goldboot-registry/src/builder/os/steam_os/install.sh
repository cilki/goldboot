#!/bin/bash
# Install SteamOS onto /dev/vda with the recovery image's own installer, then
# configure the installed system from a chroot. Run as root from the recovery
# system. Takes:
#   GB_HOSTNAME
#   GB_USERS          more users, one per line as name:sudo
#   GB_PASSWORDS      root's and their passwords, as chpasswd reads them
#   GB_PACKAGES       packages to install with pacman, space separated
#   GB_AUR            packages to install from the AUR, space separated
#   GB_AUR_SCRIPT     the script that builds those
set -euo pipefail

DISK=/dev/vda
TOOLS=/home/deck/tools
INSTALLER="$TOOLS/goldboot_device.sh"

# The installer reads TERM without a default
export TERM=dumb
export NOPROMPT=1

cp "$TOOLS/repair_device.sh" "$INSTALLER"

# Edit the installer, failing if a later release no longer has what's edited
edit() {
	grep -qE -- "$1" "$INSTALLER" || {
		echo "The installer has nothing matching '$1'" >&2
		exit 1
	}
	sed -i -E "s@$1@$2@" "$INSTALLER"
}

edit '^DISK=.*' "DISK=$DISK"
edit '^DISK_SUFFIX=.*' 'DISK_SUFFIX='
# Fill the disk with the home partition rather than leaving it at 100M
edit 'size= *\$\{PART_SIZE_HOME\}MiB, *' ''
# Fail rather than keep an error on the screen
edit 'sleep infinity' 'exit 1'
# The disk is blank, and can't be sanitized like a real NVMe drive
edit '^  sanitize_all$' '  :'
# Firmware updates are for the machine the installer runs on
edit '/usr/bin/jupiter-biosupdate$' '/usr/bin/true'
edit '"/usr/bin/jupiter-controller-update"' '/usr/bin/true'
# There's more to do before shutting down
edit '^  prompt_reboot .*' '  :'

"$INSTALLER" all

# Installs packages from inside the installed system, and those in
# /run/goldboot-aur from the AUR. Takes the home partition and the packages.
PACMAN_INSTALL=$(
	cat <<-'EOF'
		home=$1
		shift
		# Only for the install, because it has a private key that every
		# machine the image is deployed to would share
		keyring=/tmp/goldboot-gnupg
		cache=/home/.goldboot-pacman
		db=$(pacman-conf DBPath)

		steamos-readonly disable
		mount --bind /run/goldboot-resolv.conf /etc/resolv.conf
		# /var is too small for the downloads
		mount "$home" /home
		mkdir -p "$cache"

		# At boot, SteamOS covers /opt, /var/log and others with directories
		# on the home partition, which would hide what packages put there
		offloads=()
		overwrite=()
		for unit in /usr/lib/systemd/system/steamos-offload.target.wants/*.mount; do
			what=$(sed -n 's/^What=//p' "$unit")
			where=$(sed -n 's/^Where=//p' "$unit")
			case "$where" in
			/var/*) mkdir -p "$where" ;;
			*) [ -d "$where" ] || continue ;;
			esac
			mkdir -p "$what"
			mount --bind "$what" "$where"
			offloads+=("$where")
			# The other copy of the system may have put the same files there
			overwrite+=(--overwrite "${where#/}/*")
		done

		pacman-key --gpgdir "$keyring" --init
		pacman-key --gpgdir "$keyring" --populate
		# Not -u, which would replace the kernel and the rest of the release
		pacman -Sy --gpgdir "$keyring"
		if [ $# -gt 0 ]; then
			pacman -S --needed --noconfirm --noprogressbar \
				--gpgdir "$keyring" --cachedir "$cache" "${overwrite[@]}" -- "$@"
		fi

		if [ -s /run/goldboot-aur/packages ]; then
			# SteamOS leaves headers out of its image and has no room for a
			# compiler, so build in a new system made from its repositories.
			# Both copies of the system get what's built for the first one.
			if [ ! -e "$cache/aur" ]; then
				root=$cache/aur-root
				mkdir -p "$root$db" "$root"/{dev,proc,sys,run,etc}
				# pacman looks for the file system that / is on, which has to
				# be mounted there. If it weren't private, what's mounted in it
				# would be in the directory below it too, and stay there.
				mount --bind "$root" "$root"
				mount --make-private "$root"
				mount -t proc proc "$root/proc"
				mount --rbind /sys "$root/sys"
				mount --rbind /dev "$root/dev"
				mount --make-rslave "$root/sys"
				mount --make-rslave "$root/dev"
				pacman -Sy --noconfirm --noprogressbar --root "$root" --dbpath "$root$db" \
					--gpgdir "$keyring" --cachedir "$cache" -- base base-devel git

				gpgconf --homedir "$keyring" --kill all
				gpgdir=$(pacman-conf GPGDir)
				rm -rf "$root$gpgdir"
				mkdir -p "$root${gpgdir%/}"
				cp -a "$keyring/." "$root$gpgdir"
				cp /etc/pacman.conf "$root/etc/"
				cp -r /etc/pacman.d/mirrorlist* "$root/etc/pacman.d/"
				cp /etc/resolv.conf "$root/etc/resolv.conf"
				cp /run/goldboot-aur/build.sh "$root/build.sh"

				GB_AUR_OUT=/built chroot "$root" /bin/bash /build.sh \
					$(cat /run/goldboot-aur/packages)
				gpgconf --homedir "$root$gpgdir" --kill all
				umount -R "$root"
				mv "$root/built" "$cache/aur"
				rm -rf --one-file-system "$root"
			fi
			pacman -U --needed --noconfirm --noprogressbar \
				--gpgdir "$keyring" --cachedir "$cache" "${overwrite[@]}" -- "$cache"/aur/*
		fi

		# The agent would keep the system from being unmounted
		gpgconf --homedir "$keyring" --kill all
		rm -rf "$db/sync"
		umount "${offloads[@]}" /home /etc/resolv.conf
		steamos-readonly enable
	EOF
)
cp -L /etc/resolv.conf /run/goldboot-resolv.conf
mkdir -p /run/goldboot-aur
printf '%s' "$GB_AUR" >/run/goldboot-aur/packages
printf '%s' "$GB_AUR_SCRIPT" >/run/goldboot-aur/build.sh

# SteamOS updates itself by switching between two copies of the system, each
# with its own /etc, so configure both
for partset in A B; do
	in_target() {
		steamos-chroot --disk "$DISK" --partset "$partset" -- "$@"
	}

	printf '%s\n' "$GB_HOSTNAME" | in_target tee /etc/hostname >/dev/null

	# Homes are on a partition the copies share, so IDs have to match
	uid=1001
	while IFS=: read -r name sudo; do
		[ -n "$name" ] || continue
		if ! in_target id "$name" >/dev/null 2>&1; then
			in_target useradd -M -U -u "$uid" -s /bin/bash "$name"
			uid=$((uid + 1))
		fi
		if [ "$sudo" = 1 ]; then
			in_target usermod -aG wheel "$name"
		fi
	done <<<"$GB_USERS"
	in_target chpasswd <<<"$GB_PASSWORDS"

	if [ -n "$GB_PACKAGES$GB_AUR" ]; then
		# shellcheck disable=SC2086
		in_target bash -euxo pipefail -c "$PACMAN_INSTALL" -- "${DISK}8" $GB_PACKAGES
	fi
done

# SteamOS makes deck's home itself on first boot
mkdir -p /tmp/goldboot-home
mount "${DISK}8" /tmp/goldboot-home
rm -rf /tmp/goldboot-home/.goldboot-pacman
uid=1001
while IFS=: read -r name _; do
	if [ -z "$name" ] || id "$name" >/dev/null 2>&1; then
		continue
	fi
	cp -rT /etc/skel "/tmp/goldboot-home/$name"
	chown -R "$uid:$uid" "/tmp/goldboot-home/$name"
	chmod 700 "/tmp/goldboot-home/$name"
	uid=$((uid + 1))
done <<<"$GB_USERS"
# Leave what was deleted out of the image
fstrim /tmp/goldboot-home
umount /tmp/goldboot-home
sync
