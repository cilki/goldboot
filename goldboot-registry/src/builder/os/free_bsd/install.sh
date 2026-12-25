#!/bin/sh
# Install FreeBSD onto vtbd0 with its own installer, run as root from the live
# system of the install media. Takes:
#   GB_HOSTNAME
#   GB_ROOT_PASSWORD  root's password
#   GB_USERS          more users, one per line as name:sudo:password
#   GB_PACKAGES       packages to install with pkg, space separated
#   GB_RC_CONF        settings for rc.conf, one per line as name=value
#   GB_KEYBOARD       a keymap from /usr/share/vt/keymaps, without .kbd
#   GB_LANG           e.g. en_US.UTF-8
#   GB_TIMEZONE       e.g. America/New_York
#   GB_NTP            true or false
set -eu

export nonInteractive=YES
export BSDINSTALL_LOG=/tmp/bsdinstall.log

if [ -e /usr/freebsd-dist/base.txz ]; then
	components='export DISTRIBUTIONS="kernel.txz base.txz"'
else
	# Since FreeBSD 15, the media have packages of the base system instead
	export BSDINSTALL_PKG_REPOS_DIR=/usr/freebsd-packages/repos
	components='export COMPONENTS=base'
fi

# The variables of the installer, then what to run in the installed system.
# ZFS finds its disks by what's on them, so it doesn't matter what they're
# called on the machine the image is deployed to.
cp /etc/resolv.conf /tmp/goldboot-resolv.conf
cat >/tmp/installerconfig <<EOC
export ZFSBOOT_DISKS=vtbd0
export ZFSBOOT_SWAP_SIZE=0
$components

# The installer has just deleted it
cp /tmp/goldboot-resolv.conf "\$BSDINSTALL_TMPETC/resolv.conf"

# It shows its log when it fails, and waits for someone to close it
f_dialog_textbox() { :; }

EOC
cat >>/tmp/installerconfig <<'EOC'
#!/bin/sh
set -eu

fail() {
	echo "$*" >&2
	exit 1
}

sysrc "hostname=$GB_HOSTNAME"
# The network interface is called something else on other hardware
sysrc ifconfig_DEFAULT=SYNCDHCP
sysrc "ifconfig_DEFAULT_ipv6=inet6 accept_rtadv"

[ -e "/usr/share/vt/keymaps/$GB_KEYBOARD.kbd" ] ||
	fail "FreeBSD has no keymap '$GB_KEYBOARD' (see /usr/share/vt/keymaps)"
sysrc "keymap=$GB_KEYBOARD"

[ -d "/usr/share/locale/$GB_LANG" ] || fail "FreeBSD has no locale '$GB_LANG'"
sed -i '' -e "/^default:/,/[^\\]\$/ {
	s/:lang=[^:]*:/:lang=$GB_LANG:/
	s/:charset=[^:]*:/:charset=${GB_LANG#*.}:/
}" /etc/login.conf
cap_mkdb /etc/login.conf

[ -f "/usr/share/zoneinfo/$GB_TIMEZONE" ] || fail "There's no time zone '$GB_TIMEZONE'"
tzsetup -s "$GB_TIMEZONE"

if [ "$GB_NTP" = true ]; then
	sysrc ntpd_enable=YES ntpd_sync_on_start=YES
fi

# Grow into the disk the image is deployed to when it first boots
sysrc growfs_enable=YES
touch /firstboot

printf '%s\n' "$GB_ROOT_PASSWORD" | pw usermod -n root -h 0
printf '%s\n' "$GB_USERS" | while IFS= read -r user; do
	# Not split by read, which can drop a colon the password ends in
	name=${user%%:*} user=${user#*:}
	sudo=${user%%:*} password=${user#*:}
	[ -n "$name" ] || continue
	printf '%s\n' "$password" | pw useradd -n "$name" -m -s /bin/sh -h 0
	if [ "$sudo" = 1 ]; then
		pw groupmod wheel -m "$name"
		touch /tmp/goldboot-sudo
	fi
done
if [ -e /tmp/goldboot-sudo ]; then
	rm /tmp/goldboot-sudo
	GB_PACKAGES="$GB_PACKAGES sudo"
	mkdir -p /usr/local/etc/sudoers.d
	echo '%wheel ALL=(ALL:ALL) ALL' >/usr/local/etc/sudoers.d/wheel
fi

if [ -n "$GB_PACKAGES" ]; then
	export ASSUME_ALWAYS_YES=yes
	# Packages run each other's commands when they're installed
	export PATH="$PATH:/usr/local/sbin:/usr/local/bin"
	# shellcheck disable=SC2086
	pkg install $GB_PACKAGES
	pkg clean -a
fi

# After the packages, whose services they can enable
printf '%s\n' "$GB_RC_CONF" | while IFS= read -r setting; do
	[ -z "$setting" ] || sysrc "$setting"
done

# It's the build VM's
rm -f /etc/resolv.conf
EOC

bsdinstall script /tmp/installerconfig || {
	cat "$BSDINSTALL_LOG" >&2
	exit 1
}
