#!/bin/bash

set -e
set -x

exec 1>&2

# Don't block forever if we don't have enough entropy
ln -sf /dev/urandom /dev/random

# Synchronize time
timedatectl set-ntp true

# Wait for time sync
while [ "$(timedatectl show --property=NTPSynchronized --value)" != "yes" ]; do
	sleep 5
done

# Wait for pacman-init to complete
while ! systemctl show pacman-init.service | grep SubState=exited; do
	sleep 5
done

pacman -Sy --noconfirm --noprogressbar archinstall

# Check the config before the install, which goes on without the profiles
# archinstall doesn't know
archinstall --dry-run --silent --config /tmp/config.json --creds /tmp/creds.json
if grep 'No profile definition found' /var/log/archinstall/install.log; then
	exit 1
fi

archinstall --debug --silent --config /tmp/config.json --creds /tmp/creds.json

# It also exits with 0 when it gave up before installing anything
mountpoint /mnt

# archinstall generates fstab with `genfstab -f /mnt`, whose filter drops swap
# partitions (they have no mountpoint), so add the ones it activated
swapon --show=NAME --noheadings | grep '^/dev/vd' | while read -r dev; do
	echo "UUID=$(blkid -s UUID -o value "$dev") none swap defaults 0 0" >>/mnt/etc/fstab
done
