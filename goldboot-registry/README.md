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
  [--pxe] [--tftp-bind 0.0.0.0:69] [--pxe-stub [ARCH=]PATH]...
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
`goldboot` UI and choose **Test in a VM**, then open the VM's console to see
its screen and use it with your keyboard and mouse. Nothing the guest writes is
kept: the VM boots from a qcow2 overlay whose backing file is the image, and
the overlay is deleted as soon as the VM stops (when the guest powers off, or
on **Stop and discard**).

A VM gets the same virtual hardware the image was built on (virtio for Linux,
IDE and e1000e for Windows) and a fresh UEFI variable store, like the empty
NVRAM of new hardware. The backing file is the image expanded into a raw disk
under `<data-dir>/.build/vms/base/`; it's read-only, shared by every VM of the
image, and deleted once the image is no longer in the library. Encrypted
images can't be booted yet.

The API behind it:

- `POST /v1/vms` with `{"name": ..., "tag": ...}` boots an image, and
  `GET /v1/vms` and `GET /v1/vms/{id}` report the VMs (`preparing` while the
  image is expanded, with its `progress`, then `running`, then `stopped` or
  `failed`).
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
  client's own system would act on. A reverse proxy must pass WebSocket upgrades on
  (see the nginx example in the top-level README).

### PXE netboot

With `--pxe`, the registry also runs a TFTP server that netboots machines
straight into images it hosts. For each mapped MAC address it assembles a
UKI (Unified Kernel Image: systemd-boot EFI stub + kernel + initrd +
command line in one EFI binary) from the image's *netboot section* and
serves it as the network boot program.

Requirements:

- The image must be built with `netboot: true` in its OS config (the build
  captures the kernel, initrd, and kernel command line from the installed
  system) and must be **unencrypted**.
- A systemd-boot EFI stub on the registry host, passed with `--pxe-stub`
  (package `systemd-boot`; e.g.
  `/usr/lib/systemd/boot/efi/linuxx64.efi.stub`). A bare path means amd64;
  prefix with an architecture for others:
  `--pxe-stub arm64=/usr/lib/systemd/boot/efi/linuxaa64.efi.stub`.
- The TFTP server must be reachable on UDP port 69 (PXE firmware always
  dials 69). Either grant the capability
  (`setcap cap_net_bind_service=+ep goldboot-registry`) or publish the
  port from a container (`-p 69:69/udp`).

Manage MAC→image mappings through the HTTP API:

```sh
# Map a machine to an image (MAC forms aa:bb:.., aa-bb-.., aabb.ccdd.eeff all work)
curl -X PUT http://registry:3000/v1/pxe/52:54:00:12:34:56 \
  -H 'Content-Type: application/json' \
  -d '{"name": "alpine", "tag": "v1"}'

# Optionally override the kernel command line captured at build time
curl -X PUT http://registry:3000/v1/pxe/52:54:00:12:34:56 \
  -H 'Content-Type: application/json' \
  -d '{"name": "alpine", "tag": "v1", "cmdline": "root=UUID=... single"}'

# List / inspect / remove
curl http://registry:3000/v1/pxe
curl http://registry:3000/v1/pxe/52-54-00-12-34-56
curl -X DELETE http://registry:3000/v1/pxe/52-54-00-12-34-56

# Fetch the assembled UKI directly (debugging, or UEFI HTTP boot)
curl -o boot.efi http://registry:3000/v1/pxe/52-54-00-12-34-56/uki
```

TFTP requests carry no MAC address, so the request path itself names the
target: `<aa-bb-cc-dd-ee-ff>.efi`. Your DHCP server hands each host a
bootfile name containing its own MAC. With dnsmasq (DHCP only — TFTP is
served by the registry itself at `192.168.1.2` here):

```
# Tag UEFI x86-64 clients
dhcp-match=set:efi-x64,option:client-arch,7

# Per host: fixed address, tag, and a bootfile named after its MAC
dhcp-host=52:54:00:12:34:56,set:host1,192.168.1.50
dhcp-boot=tag:host1,tag:efi-x64,52-54-00-12-34-56.efi,,192.168.1.2
```

Assembled UKIs are cached under `<data-dir>/.pxe/cache/`, keyed by image
content, command line, and stub — re-pushing an image or editing a mapping
automatically misses stale entries, and deleting the cache directory is
always safe.

**Security note:** TFTP cannot sit behind the nginx front, so `--pxe`
exposes an unauthenticated surface: anyone who can reach UDP 69 and knows
(or guesses) a mapped MAC can download that machine's UKI, which contains
the image's kernel, initrd, and command line. Netboot images are
unencrypted by design — don't bake secrets into them, and keep the TFTP
port on a trusted network segment. Every TFTP request is logged with its
peer address.
