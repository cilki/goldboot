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
  [--pxe] [--tftp-bind 0.0.0.0:69] [--pxe-stub [ARCH=]PATH]... \
  [--web-dir DIR]
```

### Builds

`goldboot build` uploads its context directory (the one holding
`goldboot.ron`) and the registry builds it in a QEMU virtual machine on its
own host. The finished image goes straight into the registry's storage.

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

Build state lives under `<data-dir>/.build/`: working disks with their UEFI
variable stores and SSH keys (kept between builds of the same image so they
can resume from a checkpoint) and downloaded install media. A build resumes
its VM from the last checkpoint only while the image's configuration is
unchanged; otherwise it starts over. Deleting it is always safe when no build
is running.

A build started with `goldboot build --hold` pauses with its VM alive at
`hold!()` markers and when a command fails. While it is held, the
`goldboot vm` subcommands inspect the VM (`screenshot`, `text`, `serial`) and
drive it (`enter`, `input`, `key`, `wait-ocr`, ...) before resuming it with
`continue`. This is how new OS builders are developed; see `AGENTS.md`.

The OS types themselves live only in this crate. The client's `goldboot init`
and `goldboot lsp` are thin wrappers over `/v1/os` and `/v1/schema`.

### Web UI

`goldboot-registry-web` is a browser UI, written with Slint and compiled to
WebAssembly, that shows the images in the library and the registry's builds,
each with its VM's screen and CPU usage, refreshed every two seconds. Build it
(this needs the `wasm32-unknown-unknown` Rust target and a `wasm-bindgen` CLI
matching the `wasm-bindgen` version in `Cargo.lock`) and point the registry at
the output:

```sh
goldboot-registry-web/build.sh target/web
goldboot-registry --web-dir target/web
```

The UI is then served at `/`, next to the API under `/v1` it reads from, so the
same reverse proxy covers both. Without `--web-dir`, only the API is served.

`GET /v1/builds` reports each build's `cpu_usage`: the CPU its VM used since
the previous request, in percent of one host CPU (a VM keeping two vCPUs busy
reads 200).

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
