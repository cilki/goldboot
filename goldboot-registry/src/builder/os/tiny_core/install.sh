#!/bin/sh
# Frugal install of Tiny Core onto /dev/vda, run as root from the live system
# booted from the TinyCorePure64 ISO. Takes:
#   GB_HOSTNAME      hostname, set with the host= boot code
#   GB_ROOT_PASSWORD root's password
#   GB_GUI           "1" to install the ISO's X/GUI extensions (cde)
#   GB_PACKAGES      extensions to install, space separated
#   GB_USERS         users, one per line as name:sudo:password (sudo is 0 or 1)
set -eux

DISK=/dev/vda
ESP=${DISK}1
ROOT=${DISK}2

# tce-load refuses to run as root
tce() {
	su tc -c "tce-load $*"
}

# Set a password with SHA-512 (busybox's chpasswd defaults to DES, which only
# uses the first eight characters)
set_password() {
	echo "$1:$2" | chpasswd -c sha512 || echo "$1:$2" | chpasswd -m
}

# Tools for the install, loaded into the live system only
tce -wi gdisk dosfstools e2fsprogs grub2-multi

# The ISO, for the kernel, the initrd and the GUI extensions
mkdir -p /mnt/sr0
grep -q ' /mnt/sr0 ' /proc/mounts || mount -t iso9660 -o ro /dev/sr0 /mnt/sr0
[ -f /mnt/sr0/boot/vmlinuz64 ]

# GPT: an ESP and the partition holding everything else
sgdisk -Z "$DISK"
sgdisk -n1:0:+64M -t1:ef00 -c1:EFI -n2:0:0 -t2:8300 -c2:tinycore "$DISK"
udevadm settle 2>/dev/null || mdev -s
mkfs.vfat -F 32 -n EFI "$ESP"
mkfs.ext4 -F -L tinycore "$ROOT"
mkdir -p /mnt/esp /mnt/root
mount -t vfat "$ESP" /mnt/esp
mount -t ext4 "$ROOT" /mnt/root
ROOT_UUID=$(blkid -s UUID -o value "$ROOT" 2>/dev/null || blkid "$ROOT" | sed -n 's/.* UUID="\([^"]*\)".*/\1/p')
[ -n "$ROOT_UUID" ]

# The kernel and initrd, and the extensions loaded at boot
mkdir -p /mnt/root/boot/grub /mnt/root/tce/optional
cp /mnt/sr0/boot/vmlinuz64 /mnt/sr0/boot/corepure64.gz /mnt/root/boot/
touch /mnt/root/tce/onboot.lst
if [ "$GB_GUI" = 1 ]; then
	cp /mnt/sr0/cde/optional/* /mnt/root/tce/optional/
	cat /mnt/sr0/cde/onboot.lst >>/mnt/root/tce/onboot.lst
fi
chown -R tc:staff /mnt/root/tce
chmod -R g+w /mnt/root/tce

# Further extensions go to the installed tce directory, from where they're
# loaded at boot
if [ -n "$GB_PACKAGES" ]; then
	ln -sfn /mnt/root/tce /etc/sysconfig/tcedir
	for package in $GB_PACKAGES; do
		tce -w "$package"
		echo "${package%.tcz}.tcz" >>/mnt/root/tce/onboot.lst
	done
fi

# Users and passwords live in /etc, which the initrd recreates at every boot,
# so they're kept in the backup that Tiny Core restores from the tce directory
set_password root "$GB_ROOT_PASSWORD"
printf '%s\n' "$GB_USERS" | while IFS= read -r user; do
	# Not split by read, which can drop a colon the password ends in
	name=${user%%:*} user=${user#*:}
	sudo=${user%%:*} password=${user#*:}
	[ -n "$name" ] || continue
	adduser -D -G staff "$name"
	set_password "$name" "$password"
	mkdir -p "/home/$name"
	if [ "$sudo" = 1 ]; then
		echo "$name ALL=(ALL) ALL" >>/etc/sudoers
	fi
done
cat >/opt/.filetool.lst <<EOF
opt
home
etc/passwd
etc/shadow
etc/group
etc/gshadow
etc/sudoers
EOF
for f in etc/gshadow; do [ -e "/$f" ] || sed -i "\|^$f\$|d" /opt/.filetool.lst; done
tar -C / -czf /mnt/root/tce/mydata.tgz -T /opt/.filetool.lst
chown tc:staff /mnt/root/tce/mydata.tgz

# GRUB at the removable-media path, finding the root partition by UUID so the
# partition's number doesn't matter
cat >/tmp/load.cfg <<EOF
search.fs_uuid $ROOT_UUID root
set prefix=(\$root)/boot/grub
EOF
mkdir -p /mnt/esp/EFI/BOOT
grub-mkimage -O x86_64-efi -p '' -c /tmp/load.cfg -o /mnt/esp/EFI/BOOT/BOOTX64.EFI \
	part_gpt fat ext2 search search_fs_uuid normal configfile linux echo test sleep
CDE=
[ "$GB_GUI" = 1 ] && CDE=" vga=791 video=vesafb:ywrap,mtrr:3"
cat >/mnt/root/boot/grub/grub.cfg <<EOF
set timeout=3
menuentry "Tiny Core" {
	linux /boot/vmlinuz64 quiet tce=UUID=$ROOT_UUID host=$GB_HOSTNAME$CDE
	initrd /boot/corepure64.gz
}
EOF

sync
umount /mnt/esp /mnt/root
