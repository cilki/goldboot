## goldboot-registry

The daemon behind `goldboot`: an HTTP service that builds `goldboot` images in
virtual machines, stores them, and serves them.

The server speaks plain HTTP and performs no authentication of its own. TLS
termination and access control are expected to be handled by a reverse proxy
(typically nginx with HTTP Basic Auth). Because the API runs builds, anyone who
can reach it can run VMs and (through build pre-steps) commands on the host —
it binds to loopback by default, and should only be exposed through a proxy
that authenticates.

See the **Registry** section of the [top-level
README](../README.md#registry) for the recommended deployment, an nginx
config snippet, and client usage examples.

### Synopsis

```sh
goldboot-registry \
  --bind 127.0.0.1:3000 \
  --data-dir /var/lib/goldboot-registry \
  [--no-accel] [--ovmf-path [ARCH=]CODE[,VARS]]... [--goldboot-efi PATH] \
  [--max-upload-size <bytes>] \
  [--pxe] [--pxe-stub [ARCH=]PATH]... [--tftp-bind 0.0.0.0:69] \
  [--nvme-bind 0.0.0.0:4420] [--nvme-address IP:PORT]
```

### Builds

`goldboot build` uploads its context directory and the registry builds the
config in it in a QEMU virtual machine on its own host. The config is the
`goldboot.ron` at the top of the context, or the file at the path given as
`config` on `POST /v1/builds` (`goldboot build -f <config>`); the paths in a
config are relative to it. The finished image goes straight into the
registry's storage.

Every element of a `goldboot.ron` has the `name` of the image it's built
into, and elements that share a name make one multiboot image. Each image is
a build of its own, with its own VM and its own copy of the context, and the
builds of a config all start at once. `goldboot build --name <name>` (`name`
on `POST /v1/builds`) builds only that image.

Requirements on the registry host:

- `qemu-system-x86_64` / `qemu-system-aarch64` and `qemu-img`.
- UEFI firmware for every architecture you build. The registry doesn't bundle
  any; it finds it through the QEMU firmware descriptors
  (`share/qemu/firmware/*.json`) that QEMU itself or the distribution's edk2
  packages install (e.g. `ovmf`/`edk2-ovmf` and `aavmf`/`edk2-aarch64`). Use
  `--ovmf-path [ARCH=]CODE[,VARS]` to point at firmware elsewhere.
- Access to `/dev/kvm` for hardware acceleration (builds fall back to slow
  software emulation without it; `--no-accel` forces that).
- `swtpm` for OS types that need a TPM, and `ansible-playbook` for configs
  that use Ansible steps.
- `e2fsck` and `tune2fs` (e2fsprogs) to lay out an image like the previous one
  of the same name. Without them, images are stored as they were built.

The `cilki/goldboot-registry` Docker image has all of these except
`ansible-playbook`; give it KVM with `--device /dev/kvm`.

Build state lives under `<data-dir>/.build/`: working disks with their UEFI
variable stores and SSH keys (kept after a successful build only if they have a
checkpoint the next build of the image can resume from) and downloaded install
media. A build resumes
its VM from the last checkpoint only while the image's configuration is
unchanged; otherwise it starts over. Deleting it is always safe when no build
is running.

The ISO library lives under `<data-dir>/.iso/<name>/<tag>.iso`: install media
uploaded with `goldboot iso push` (or copied there by hand) that configs
reference as `registry:<name>:<tag>`. Each ISO has a `<tag>.iso.json` beside
it recording its SHA256; one copied in by hand gets it the first time a build
or `goldboot iso info` needs it.

A build started with `goldboot build --hold` pauses with its VM alive at
`hold!()` markers and when a command fails. While it is held, the
`goldboot vm` subcommands inspect the VM (`screenshot`, `text`, `serial`) and
drive it (`enter`, `input`, `key`, `wait-ocr`, ...) before resuming it with
`continue`. This is how new OS builders are developed; see `AGENTS.md`.

The OS types themselves live only in this crate. The client's `goldboot init`
and `goldboot lsp` are thin wrappers over `/v1/os` and `/v1/schema`.

### UI

The registry serves only the API. Its UI is the `goldboot` client's: run
`goldboot` without a command (or boot goldboot.efi) to see the images in the
library and the builds in progress, deploy an image, or try it out in a test
VM.

`GET /v1/builds` reports each build's `cpu_usage`: the CPU its VM used since
the previous request, in percent of one host CPU (a VM keeping two vCPUs busy
reads 200). A running build also reports its `progress` in percent, estimated
from how long the last successful build of the same image took (builds run
with `--hold` aren't counted); it's absent until there is one. That build's
duration is `expected_duration`, next to the `elapsed` time of this one and the
`cpu_time` its VMs have used so far, all in seconds.

### Test VMs

To try an image out before deploying it to hardware, select it in the
`goldboot` UI and press **T** (Test), which boots it in a VM and opens the VM's
console to see its screen and use it with your keyboard and mouse. Nothing the
guest writes is kept: the VM boots from a qcow2 overlay whose backing file is
the image, and the overlay is deleted as soon as the VM stops.

A VM only lasts as long as its console is open. Leaving the console stops it,
as does the guest powering off. The registry also stops a VM once the last
client of its display has disconnected (or stopped answering for 20 seconds),
and one whose display nobody opens within 30 seconds of it starting to run, so
a client that crashes or loses its connection leaves nothing running.

A VM gets the same virtual hardware the image was built on (virtio for Linux,
IDE and e1000e for Windows) and a fresh UEFI variable store, like the empty
NVRAM of new hardware. The backing file is the image expanded into a raw disk
under `<data-dir>/.build/vms/base/`; it's read-only, shared by every VM of the
image, and deleted once the image is no longer in the library. Encrypted
images can't be booted yet.

The API behind it:

- `POST /v1/vms` with `{"name": ..., "tag": ...}` boots an image, and
  `GET /v1/vms` and `GET /v1/vms/{id}` report the VMs (`preparing` while the
  image is expanded, with its `progress`, then `running` once its display can
  be opened, with its `cpu_usage`, then `stopped` or `failed`).
- `DELETE /v1/vms/{id}` stops a VM, and `POST /v1/vms/{id}/power` with
  `{"action": "reset"}` or `{"action": "powerdown"}` presses its reset or
  power button.
- `GET /v1/vms/{id}/screenshot` is a PNG of its screen.
- `GET /v1/vms/{id}/display` is a WebSocket. The registry sends binary
  messages: `0, width, height` when the screen changes size, and
  `1, x, y, width, height` followed by a PNG of the part of the screen that
  changed (every number a big-endian `u16`). The client sends JSON:
  `{"type": "key", "keysym": ..., "down": ...}` with an X11 keysym,
  `{"type": "pointer", "x": ..., "y": ..., "buttons": ...}`, and
  `{"type": "chord", "keys": "ctrl+alt+delete"}` for key combinations the
  client's own system would act on. The registry also sends WebSocket pings,
  which a client must answer to keep its VM. A reverse proxy must pass
  WebSocket upgrades on (see the nginx example in the top-level README).

### PXE netboot

With `--pxe`, the registry netboots machines into images it hosts, whether or
not they have a disk. The config of an image says which machines it's for, by
their MAC addresses:

```ron
AlpineLinux(
    name: "web",
    netboot: Netboot(macs: ["52:54:00:12:34:56", "3c:ec:ef:*"]),
    ...
)
```

A `*` stands for any octet, and at the end for all that remain, so `"*"` is
every machine. The option works the same for every OS that has it, which so far
is only `AlpineLinux`. Building the image, or pushing it from another registry,
is all it takes.

- Machines boot the newest build of an image, starting with their next boot. If
  the newest build has no `netboot` option, they don't boot the image anymore.
- When several images match a machine, it boots the one with the most specific
  pattern (the most octets that aren't `*`).
- When their patterns are equally specific, that's a conflict, and the machine
  boots the image that was built last. There's a warning about it in the log of
  the build, in `goldboot image list` and `goldboot image info`, in the
  `goldboot` UI, and in the registry's log.

A machine boots in two steps:

1. Its firmware fetches a UKI (Unified Kernel Image: systemd-boot EFI stub +
   kernel + initrd + command line in one EFI binary) over TFTP, which the
   registry assembles from the image's *netboot section*. The build made the
   initrd for this, and took the kernel and its command line from the installed
   system.
2. The initrd connects to the image's disk on the registry over NVMe/TCP and
   mounts the root filesystem from it. On a machine with several network
   interfaces, the one it booted from gets the name that the image's network
   configuration is for (e.g. `eth0`).

The disk is read-only and shared by all machines that boot the image. What a
machine writes stays in its memory and is gone when it reboots, so machines need
the memory for that. The image's `fstab` entries for disks are ignored, and disks
the machine has of its own aren't touched.

A running machine reads from the registry all the time. While the registry is
down, whatever needs the disk waits, and goes on once it's back. Machines keep
the build they booted, so don't delete it before they've rebooted into a newer
one: they'd lose their disk the next time the registry restarts.

Requirements:

- The image must be **unencrypted**, and can't be a multiboot image.
- A systemd-boot EFI stub on the registry host, passed with `--pxe-stub`
  (package `systemd-boot`; e.g.
  `/usr/lib/systemd/boot/efi/linuxx64.efi.stub`). A bare path means amd64;
  prefix with an architecture for others:
  `--pxe-stub arm64=/usr/lib/systemd/boot/efi/linuxaa64.efi.stub`.
- The TFTP server must be reachable on UDP port 69 (PXE firmware always
  dials 69). Either grant the capability
  (`setcap cap_net_bind_service=+ep goldboot-registry`) or publish the
  port from a container (`-p 69:69/udp`).
- The NVMe/TCP server must be reachable on TCP port 4420 (`--nvme-bind`).
  Machines are told to connect to the address they reached the registry at. In a
  container that publishes ports, or when machines use HTTP boot through a proxy,
  that's not an address they can reach: give the right one with
  `--nvme-address <ip>:4420`.
- A DHCP server that tells machines what to boot. With dnsmasq (DHCP only —
  TFTP is served by the registry itself at `192.168.1.2` here):

  ```
  # UEFI x86-64 clients
  dhcp-match=set:efi-x64,option:client-arch,7
  dhcp-boot=tag:efi-x64,netboot.efi,,192.168.1.2
  ```

`netboot.efi` is a different file for each machine. TFTP requests carry no MAC
address, so the registry looks it up in the kernel's ARP table, which has the
machines on the host's own networks. For machines behind a router, or if the
registry is in a container without `--network host`, DHCP has to give each
machine the file named after its MAC address instead:

```
dhcp-host=52:54:00:12:34:56,set:host1,192.168.1.50
dhcp-boot=tag:host1,tag:efi-x64,52-54-00-12-34-56.efi,,192.168.1.2
```

UEFI HTTP boot fetches the same UKI from the HTTP API instead of over TFTP. The
machine must be able to reach the API without logging in, so have the reverse
proxy let through only `GET` and `HEAD` requests for `/v1/pxe/<mac>/uki`:

```
# Tag UEFI x86-64 HTTP boot clients, which only accept offers for HTTPClient
dhcp-match=set:efi-http,option:client-arch,16
dhcp-option-force=tag:efi-http,60,HTTPClient

dhcp-host=52:54:00:12:34:56,set:host1,192.168.1.50
dhcp-boot=tag:host1,tag:efi-http,http://192.168.1.2:3000/v1/pxe/52-54-00-12-34-56/uki
```

To see which image a machine would boot:

```sh
curl http://registry:3000/v1/pxe/52:54:00:12:34:56
```

**Security note:** TFTP and NVMe/TCP cannot sit behind the nginx front, so
`--pxe` exposes unauthenticated surfaces: anyone who can reach UDP 69 and knows
(or guesses) the MAC address of a machine can download its UKI, and with the
image's ID that's in it, read the image's whole disk over TCP 4420, including
password hashes. Nothing can be written. Don't bake secrets into images that are
netbooted, and keep both ports on a trusted network segment: neither protocol is
encrypted. Every TFTP request and NVMe/TCP connection is logged with its peer
address.
