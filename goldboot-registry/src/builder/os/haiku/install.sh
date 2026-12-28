#!/bin/sh
# Installs Haiku from its live system onto the build VM's disk, the way its
# Installer does. It runs twice: the kernel only reads a partition table when
# it starts, so the first run writes one and restarts the system. Expects
# GB_HOSTNAME.

set -eu

disk=/dev/disk/nvme/0
# Not in /tmp, which is part of what gets copied (/boot/system/cache/tmp)
target=/goldboot-target
esp=/goldboot-esp

if [ ! -e "$disk/1" ]; then
    # Haiku has no command that partitions a disk, so write the partition
    # table ourselves: an EFI system partition, then the system up to the end
    # of the disk, where it can grow after a deploy.
    python3 - "$disk/raw" <<'EOF'
import os, struct, sys, uuid, zlib

SECTOR = 512
ALIGN = 2048
ESP_SECTORS = 64 * 2048

fd = os.open(sys.argv[1], os.O_RDWR)
sectors = os.lseek(fd, 0, os.SEEK_END) // SECTOR
if sectors < 4 * ESP_SECTORS:
    sys.exit(f"{sys.argv[1]} has {sectors} sectors, which is too small")

last_usable = sectors - 34
system_start = ALIGN + ESP_SECTORS
system_end = (last_usable + 1) // ALIGN * ALIGN - 1
partitions = [
    ("C12A7328-F81F-11D2-BA4B-00A0C93EC93B", ALIGN, system_start - 1, "EFI System Partition"),
    ("42465331-3BA3-10F1-802A-4861696B7521", system_start, system_end, "Haiku"),
]
entries = b"".join(
    struct.pack(
        "<16s16sQQQ72s",
        uuid.UUID(kind).bytes_le,
        uuid.uuid4().bytes_le,
        start,
        end,
        0,
        name.encode("utf-16le"),
    )
    for kind, start, end, name in partitions
).ljust(128 * 128, b"\0")
disk_guid = uuid.uuid4().bytes_le


def header(this, other, entries_at):
    fields = lambda crc: struct.pack(
        "<8sIIIIQQQQ16sQIII",
        b"EFI PART", 0x10000, 92, crc, 0,
        this, other, 34, last_usable, disk_guid,
        entries_at, 128, 128, zlib.crc32(entries),
    )
    return fields(zlib.crc32(fields(0))).ljust(SECTOR, b"\0")


# The protective MBR: one partition over the whole disk
mbr = bytearray(SECTOR)
mbr[446:462] = struct.pack(
    "<B3sB3sII", 0, b"\x00\x02\x00", 0xEE, b"\xff\xff\xff", 1, min(sectors - 1, 0xFFFFFFFF)
)
mbr[510:512] = b"\x55\xaa"

for sector, data in [
    (0, bytes(mbr)),
    (1, header(1, sectors - 1, 2)),
    (2, entries),
    (sectors - 33, entries),
    (sectors - 1, header(sectors - 1, 1, sectors - 33)),
]:
    os.lseek(fd, sector * SECTOR, os.SEEK_SET)
    os.write(fd, data)
os.fsync(fd)
os.close(fd)
EOF

    sync
    echo "goldboot: haiku partitioned"
    shutdown -r
    exit 0
fi

mkfs -q -t fat "$disk/0" ESP
mkfs -q -t bfs "$disk/1" Haiku
mkdir -p "$target" "$esp"
mount -t bfs "$disk/1" "$target"
mount -t fat "$disk/0" "$esp"

# What Installer does from here on. Queries need the indices of the system.
mkindex -d "$target" --copy-from /boot

# Everything on the install media but the optional packages and sources.
# /boot/system and /boot/home/config show their packages' contents, which
# aren't files of the volume: only the directories that are get copied.
source_device=$(stat -c %d /boot)
copy() {
    for entry in "/boot$1"/* "/boot$1"/.[!.]*; do
        [ -e "$entry" ] || [ -L "$entry" ] || continue
        name=$1/${entry##*/}
        case $name in
        /_packages_ | /_sources_ | /rr_moved | /boot.catalog | /haiku-boot-floppy.image) ;;
        /system | /home | /home/config)
            mkdir "$target$name"
            copyattr "$entry" "$target$name"
            copy "$name"
            ;;
        *)
            if [ "$(stat -c %d "$entry")" = "$source_device" ]; then
                copyattr -r -d "$entry" "$target$1/"
            fi
            ;;
        esac
    done
}
copy ""

# What only makes sense on the system it was made on, which gets its own
rm -rf "$target/system/var/swap" "$target/system/var/shared_memory" \
    "$target"/system/var/log/syslog* "$target"/system/settings/ssh/ssh_host_*
rm -f "$target/home/Desktop/Installer"
mkdir -p "$target/system/cache/tmp" "$target/system/packages/administrative"

# Copied packages haven't been set up; the first boot does that
echo 'First Boot written by goldboot.' >"$target/system/packages/administrative/FirstBootProcessingNeeded"

echo "$GB_HOSTNAME" >"$target/system/settings/network/hostname"

# For firmware that boots from a BIOS
makebootable "$target"

# Where firmware looks on a disk it has no boot entry for
mkdir -p "$esp/EFI/BOOT"
cp /boot/system/data/platform_loaders/haiku_loader.efi "$esp/EFI/BOOT/BOOTX64.EFI"

sync
unmount "$esp"
unmount "$target"
sync

echo "goldboot: haiku installed"
