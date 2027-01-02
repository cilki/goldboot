## Project structure

goldboot is split like Docker: `goldboot` is a client and `goldboot-registry` is
the daemon that does the builds and stores the images. The client only talks to
the registry over HTTP and never launches it.

- `goldboot/` — the client (CLI, GUI, UKI mode) plus the HTTP protocol types
  shared with the registry (`goldboot/src/registry/protocol.rs`)
- `goldboot/ui/` — the Slint UI, shared by the desktop GUI (winit) and UKI
  mode (LinuxKMS, drawn straight to the display); `goldboot/src/gui/` drives
  it. The registry has no UI of its own: this one browses its library and
  builds, deploys images, and opens consoles of test VMs.
- `goldboot/flake.nix` — builds the UKI (`goldboot/uki/`) from the working tree;
  `nix run .#run-uki` in `goldboot/` boots it in QEMU
- `goldboot-registry/` — the daemon: HTTP API (`src/api/`), build manager
  (`src/builds.rs`), test VMs booted from library images (`src/vms.rs`, with
  the VNC-to-WebSocket display bridge in `src/display.rs`), which only last
  while a client has their display open, image storage, PXE
- `goldboot-registry/src/builder/` — everything that builds: QEMU, VNC, serial,
  the guest agent and SSH, and the OS definitions
- `goldboot-agent/` — the C program build VMs run in place of an SSH server
  (no authentication or encryption; see its README for the protocol). Its
  binaries, built for every platform by `goldboot-agent/build.sh` (inside
  the `nix-shell` of that directory), are checked in at
  `goldboot-registry/assets/agent/`,
  which `goldboot-registry/build.rs` turns into a FAT16 image built into the
  registry
- `goldboot-registry/src/builder/os/` — one module per supported OS
- `goldboot-registry/src/builder/options/` — shared config types (`Locale`,
  `Timezone`, `Ntp`, `Packages`, `Pacman`, `Aur`, `UnixUsers`, `WindowsUsers`, etc.)
- `goldboot-image/` — image format library
- `goldboot-macros/` — proc macros (`#[Os(...)]`, `#[derive(Prompt)]`)
- `Dockerfile` — both Docker images, each a target of its own (`goldboot`, the
  default, and `goldboot-registry`)
- `nix/` — the pinned nixpkgs and the runtime dependencies, shared by
  `shell.nix` and the Docker images. A program or library that a binary starts
  to need goes in `runtime.nix` or `profile.nix`

The OS types exist only in the registry crate. `goldboot init` and
`goldboot lsp` get what they need from the registry (`/v1/os`, `/v1/schema`), so
a prompt implemented on an OS or option type must go through the `Prompter` it
is given (`builder/prompt.rs`) rather than touching the terminal.

## Build context

`goldboot build [-f <config>] [<dir>]` uploads `<dir>`, without what git
ignores, and tells the registry where the config is in it when that isn't
`goldboot.ron` at the top (`config` on `POST /v1/builds`). In a builder,
`Builder::context_root` is the registry's copy of the upload, `context_dir` is
the directory of the config, which the paths in a config are relative to, and
`config_path` is the config. A build that puts files of the context into an
image (see `FlakeRef::archive` in `builder/os/nix`) has to leave the config
out, because its secrets are in plaintext there.

An option that names a file or directory of the context is a `ContextPath`
(`options::context_path`), not a `PathBuf` or a `String`. A config with one
that's empty or absolute isn't read, and `Builder::context_path(&path)` gives
where it leads, which fails for a path that leaves the context (with `..` or
through a link) or leads to nothing. Call that when the file is needed rather
than when the build starts, because pre-steps may create the file. `PathBuf`
is for other paths, like one in the image (`NixSecret::path`).

## Secrets

A config field that holds a secret is declared as `roniker::Secret` (see
`NixSecret` in `builder/os/nix`), written `Plaintext("...")` and kept in the
file as `Encrypted("...")`, encrypted with a passphrase. Encryption only
happens in the client:

- `goldboot edit` (`goldboot/src/cli/cmd/edit.rs`) opens a config in the
  user's editor with its secrets decrypted and saves it with all of them
  encrypted. The editor is run through `roniker::editor`, which makes
  `goldboot lsp` the config's language server for that session in Helix and
  Neovim; the LSP gets the registry `goldboot edit` was given through
  `GOLDBOOT_REGISTRY*` in the editor's environment.
- `goldboot build` decrypts the config and uploads that in place of the file
  on disk, so the registry only reads `Plaintext` secrets and never has the
  passphrase.

The passphrase comes from `--passphrase-file`, `$GOLDBOOT_PASSPHRASE` or a
prompt (`cmd/passphrase.rs`). A `Secret` serializes as a placeholder, so
secrets stay out of the checkpoint record and API responses, and a change to
a secret alone doesn't discard checkpoints.

## Adding a new OS

1. Create `goldboot-registry/src/builder/os/<name>/mod.rs`.
2. Annotate the struct with `#[goldboot_macros::Os(architectures(...))]` and
   derive
   `Clone, Serialize, Deserialize, Validate, Debug, SmartDefault, goldboot_macros::Prompt`.
   An enum of releases or editions derives `goldboot_macros::Prompt` too, with
   its question in `#[prompt("Choose Debian edition")]`.
3. Give it a `name: ImageName` field (`options::image_name`), which every OS
   needs: it names the image the element is built into, and `#[Os]` reads it.
   Use shared option types from `builder::options` where applicable (hostname,
   locale, timezone, ntp, packages, unix_users, iso, size, arch), and
   `ContextPath` for a file of the build context (see "Build context"). The root
   password is that of the `root` entry of `UnixUsers`, which validation
   requires; create accounts from `UnixUsers::others()`. Once the installed
   system can be reached, `UnixUsers::set_passwords(&mut guest)` sets every
   password without a shell interpreting it or the build's log showing it.
   `#[Os]` also reads `minimum_size: MinimumSize`, the size of its disk, and
   `cpus: Cpus` and `memory: Memory` (`options::vm`), the size of its build
   VM; the registry reduces them to what its machine can spare
   (`builder::resources`). It checks these, `arch` and `hostname` when a build
   is submitted, and `timezone` and the language of `locale` of an OS with
   `UnixUsers`; mark other options to check with `#[validate(...)]`.
   Configs are read and written with `roniker::ron_options()`, the
   extensions `goldboot lsp` checks against, so a newtype is written as its
   value (`minimum_size: "16G"`, not `MinimumSize("16G")`). Parse RON in
   tests with it too.
   An OS that can be netbooted has `netboot: Option<Netboot>`, which `#[Os]`
   reads too, and returns the kernel and an initrd in its `BuildOutput`. The
   initrd has the init from `builder::netboot::init`, which gets the root
   filesystem from the registry's NVMe/TCP server (`src/pxe/nvme.rs`), and what
   that needs: busybox with udhcpc's script, network drivers, `nvme-tcp`,
   `overlay`, and the filesystem's module (see `netboot_payload` in
   `alpine_linux`).
4. Implement `BuildImage` with a `build()` method. We need to manipulate the VM
   until we get to a shell so we can finish the install through goldboot-agent
   (`prepare_agent()` attaches its drive, `qemu.start_agent()` starts it from a
   root shell, `qemu.agent()` connects) or, once an installed system runs its
   own SSH server, over SSH (`forward_ssh(22)`, `qemu.ssh(user)`). The agent's
   drive goes on virtio for Linux and FreeBSD, USB 3 for Windows, and a
   floppy disk for ReactOS; for a guest without
   drivers for those, pick another `DriveBus` with `prepare_agent_on(bus)`
   (`UsbEhci` for USB 2, or `Ide` on x86, which keeps the drive with the
   element's build state because QEMU can't make IDE disks read-only). To wait for
   given text, prefer `wait_text_serial!` when the guest can direct output to
   the serial console (e.g. by piping installer output through
   `tee`, to the device `qemu::serial_tty(arch)` names); fall back to
   `wait_text_ocr!`, which OCRs the screen and is much more compute intensive.
   Either way, use `run(...)`, which fails the build on a nonzero exit;
   `exec(...)` only returns the exit code. An OS installed by an `install.sh`
   run in its live system (e.g. `tiny_core`) ends its `build()` with
   `install_from_live_system(...)`, called once a root shell is on the screen.
   A live system with systemd 256 or newer can start the agent itself in place
   of one of its services (`QemuBuilder::agent_replaces`, see `steam_os`), which
   needs neither a login nor OCR.
   Scripts that install a Linux distribution into a chroot start with
   `os/live.sh`, which has the steps they share (see `void_linux`).
   A live system that runs systemd gives its services mount namespaces of
   their own, which keep what the script mounts after it unmounts it, and can
   have a firewall that keeps the build from the agent (see `open_suse`).
   An installer that reads its answers from a labeled drive (e.g. Fedora's, with
   `labeled_drive_files`) needs no agent and nothing typed. Distributions
   installed by Anaconda share `KickstartInstall` in `builder/kickstart.rs`,
   and only say where their packages come from (see `rocky_linux`); those
   installed by the Debian installer share `PreseedInstall` in
   `builder/preseed.rs` the same way (see `kali`), and say which boot loader
   their install media has (`BootMenu`: Devuan's is Syslinux). Installers can
   leave a copy of their answers in the image, so check that no passwords are
   in it. All of these take the options that Unix systems have in common
   (hostname, users, packages, timezone, locale, ntp) as one `SystemOptions`,
   which `#[Os]` makes of the fields with those names (`self.system()`).
   Put a `screenshot!()` right after the install completes, while the screen
   shows the installed system: it's the picture of the image the UI shows.
   Without one, `qemu.shutdown(...)` takes it just before shutdown, when the
   guest may already have blanked the screen.
5. Register the module in `goldboot-registry/src/builder/os/mod.rs`.

The disk is on virtio, or on NVMe for an OS without virtio drivers
(`DiskBus::for_os` in `builder/qemu.rs`, which test VMs go by too). NixOS is one
of those: its initrd only has the drivers of its configuration and a default
set, which includes NVMe but not virtio. ReactOS has drivers for neither, so
its disk is on IDE.

Build VMs boot UEFI firmware from the host (see "Firmware" below) and keep
their EFI variables between reboots, but a deployed image starts out on
hardware with empty NVRAM. Install the bootloader to the removable-media path
(`EFI/BOOT/BOOTX64.EFI`), and never hardcode boot entry numbers: when the VM
must boot something specific next, create the entry and set `BootNext` to it
(see `alpine_linux`).

An OS that only boots from a BIOS (ReactOS) is named in `ovmf::needs_bios`.
Its build VMs and test VMs get QEMU's BIOS in place of UEFI firmware, its
images only boot on machines with a BIOS or a CSM, and it can't be an element
of a multiboot image.

### Developing `build()` against a live VM

The VNC commands of a `build()` are worked out by driving a real VM. Start with
a `build()` that sets up the `QemuBuilder`, runs the commands known so far, and
ends its `qemu.vnc.run(vec![...])` with `hold!()`:

```rust
let mut qemu = QemuBuilder::new(worker, OsCategory::Linux)
    .with_iso(&self.iso)?
    .prepare_agent()?
    .start()?;

qemu.vnc.run(vec![
    wait!(30),
    hold!(),
])?;
```

Then loop:

1. Run the registry from the working tree in the background, on a scratch data
   directory: `cargo run --release -p goldboot-registry -- --data-dir /tmp/goldboot-data`
   (inside `nix-shell`, which provides QEMU and its firmware). A debug build
   runs OCR so slowly that `wait_text_ocr!` misses boot menus with timeouts. It must be
   restarted after every change to a builder, because the builders are
   compiled into it. Give it a `TMPDIR` that outlives the shell you start it
   from.
2. In a directory holding a `goldboot.ron` for the new OS, run
   `goldboot build --hold .`. It returns once the build is held at the
   `hold!()` (or at a command that failed).
3. Look at the VM: `goldboot vm screenshot` writes a PNG to read,
   `goldboot vm text` prints the screen as OCR sees it (write `wait_text_ocr!`
   patterns against this, not against the picture; a space in one also matches
   where OCR sees none, which changes from one screen to the next), and
   `goldboot vm serial` prints the serial console.
4. Drive it: `goldboot vm enter 'text'`, `input`, `tab`, `key f12` /
   `key ctrl+alt+delete`, `wait 10`, `wait-ocr 'regex'`, `wait-serial 'regex'`.
   Each subcommand is one macro, and runs through the same code as a `build()`.
5. `goldboot vm history` prints the steps that succeeded as macro lines. Paste
   them into `build()` ahead of the `hold!()`.
6. `goldboot vm checkpoint <name>` snapshots the VM; pair it with
   `worker.has_checkpoint("<name>")` / `qemu.checkpoint("<name>")` in `build()`
   (see `arch_linux`) so the next build resumes there instead of reinstalling.
   A resumed build restores the whole VM (memory included) from the last
   checkpoint, and `has_checkpoint` tells `build()` which steps to skip.
   Checkpoints are discarded when the image's configuration changes, but not
   when the builder's code does: pass `--clean` after changing a step that a
   checkpoint already covers. `goldboot vm restore <name>` rolls a held VM back
   to retry a step.
7. `goldboot vm abort`, restart the registry, and build again. Once the VM
   reaches a shell, start the agent and finish the install through it, remove
   the `hold!()`,
   and run a plain `goldboot build .` — a `hold!()` left in a `build()` fails
   builds that don't pass `--hold`.

Then check the result: `goldboot deploy <name>:<tag> --output disk.raw
--confirm` writes the image to a file. Boot it in QEMU with a fresh copy of the
firmware's variable store to make sure it boots with empty NVRAM, once with the
disk on NVMe: an initramfs made in the build VM may only have the drivers of its
virtio disk. mkinitcpio always adds NVMe's, so look for others in it too (e.g.
`sdhci-pci`, `vmw_pvscsi`). Read files out of its partitions (e.g. with
`debugfs`) to check that each setting in the config took effect.

`goldboot vm continue` resumes a held build's script (`--retry` re-runs the
command that failed), and `goldboot vm status` shows the host port forwarded
to the VM's agent or SSH server.
Waits give up after a timeout (`--timeout` for the `vm wait-*` subcommands), so
a pattern that never matches fails instead of hanging.

### Windows guests

Windows has no virtio drivers, so `OsCategory::Windows` VMs get an e1000e NIC
and an NVMe disk, and files reach the guest on USB drives
(`QemuBuilder::usb_files`), where Setup also looks for `Autounattend.xml`.
`prepare_agent()` attaches the agent's drive (with `goldboot-agent.cmd`) over
USB; run `WINDOWS_START_AGENT` at the first logon (see `builder/windows`) and
wait for `AGENT_READY` on the serial console before connecting.
Commands sent through the agent run in `cmd.exe` from a temporary batch file,
so batch rules apply (they can contain double quotes; `%` is doubled). The
unattend types live in
`goldboot-registry/src/builder/unattend.rs`.

`windows_10` and `windows_11` only hold their options. The build they share is
`WindowsInstall` in `goldboot-registry/src/builder/windows/`: the answer file,
then everything else through the agent. What differs is what Windows 11 requires of the
machine: a TPM (`tpm`), and the checks of Setup that the build VM doesn't pass
(`skipped_checks`).

The agent only serves the build. An image's own SSH server is `ssh_server`
(`options::windows_ssh_server`): Windows' OpenSSH Server feature, with each
user's `authorized_keys` in `C:\ProgramData\ssh\authorized_keys\<user>` (a
user's profile doesn't exist yet at build time). The build deletes the host
keys sshd made, so each deployed machine makes its own.

`registry` (`options::windows_registry`) sets registry values with a generated
PowerShell script, which runs through the agent after everything else is
installed.
`HKCU` values go to the default user's hive (`C:\Users\Default\NTUSER.DAT`),
because no user has a profile at build time.

### ReactOS guests

`OsCategory::ReactOs` VMs have the hardware of the Windows XP era: a BIOS, an
IDE disk, and an e1000 NIC. ReactOS only gives a hard disk a drive letter when
it has a partition table, so the agent's drive is a floppy disk (`A:`) with
only the agent for the VM's platform and `goldboot-agent.cmd`. Commands sent
through the agent run directly rather than from a batch file.

`net user` only sets a password when it creates an account: for one that
exists, it says the command succeeded and changes nothing. The built-in
Administrator starts out with the hash of no password, which lets any password
in, so `react_os` writes a random hash to the account's `NTPwd` value in the
SAM hive. When adding a release, deploy an image built with `users` and check
that Administrator can't log on with a wrong password or none.

ReactOS sometimes loses a write to the FAT while its setup copies files, and a
file without its clusters keeps the installed system from starting (a blue
screen in `ftfd.dll` when it's a font). `react_os` therefore runs `chkdsk`
before the first restart and copies what it names again from the install media.

### Plan 9 and Haiku guests

Neither has a goldboot-agent, so their builds type everything and wait for
what the guest writes to the serial port.

`plan9` (9front) gets the kernel's console on the serial port by pressing a
key while the boot loader starts, which makes it ask for settings, and giving
it `console=0`. The installer's questions and a shell are then on the serial
port, as long as the install media starts without a window system
(`vgasize=text`). The installer writes the settings it was started with to the
image's `plan9.ini`, which the build replaces. An image must start on a disk
whose name the build can't know (`sdF0` on virtio, `sdE0` on AHCI, `sdN0` on
NVMe): hjfs is the one file system that does, with a `plan9.ini` that has no
`bootargs`. cwfs records the names of its disks, and gefs only mounts with
boot arguments, which name the disk.

`haiku` installs from the live system of the install media, where the build
opens a terminal through the Deskbar's menu and runs `install.sh`, fetched
from the build's HTTP server (`builder/http.rs`). Haiku doesn't find a virtio
disk, so its disk is on NVMe, and it has no command to partition one or to
have the kernel read a partition table again: the script writes a GPT with
Python, restarts the live system, and installs on its second run. QEMU can't
snapshot a VM with an NVMe disk, so `goldboot vm checkpoint` fails there.

## Block layout

When the library already has an image of the same name, a build lays out the new
image's ext4 filesystems like the newest of those, so files that didn't change
keep their blocks and deploying over it only writes what changed
(`goldboot-registry/src/builder/reorganize.rs`). `builder/ext4.rs` edits the
previous image's filesystem with the `rust-fs-ext4` crate until it holds the new
files, e2fsck checks it, and every file is compared with the new image's before
the result takes the place of the new filesystem. It all happens on raw copies
of the disks, without mounting anything. A filesystem with a feature the crate
only reads (`casefold`, which SteamOS's `/home` has, `encrypt`, quotas) is left
as it was built, and the others are still laid out. If anything fails, the
build logs a warning and stores the image as it was built. The crate is young
and pinned: when moving to a newer version, build an image twice and boot the
second one.

A deploy hashes the whole disk before it downloads anything, then asks the
registry for just the clusters of the blocks that differ, as byte ranges in one
request (`ImageHandle::stream_write`, `POST .../clusters`). A regular file is
emptied first, so deploying to one always downloads everything.

## Firmware

The registry doesn't bundle UEFI firmware. `builder/ovmf.rs` finds it for each
architecture through the QEMU firmware descriptors
(`share/qemu/firmware/*.json`) installed by QEMU and the distribution's edk2
packages; `--ovmf-path [ARCH=]CODE[,VARS]` overrides that. The nix shell's
`qemu` provides firmware for every architecture it emulates, so cross builds
work there.

## ISO library

Install media that can't easily be downloaded (e.g. Windows) is stored in the
registry and referenced from a config as
`Iso(url: "registry:<name>:<tag>", checksum: Some("sha256:..."))`. The tag is
required. Names and tags follow the same rules as image names (no leading dot);
by convention they're `<os>:<release>[-<variant>]-<arch>`, e.g.
`windows-11:24h2-amd64`.

- `goldboot iso push <file> <name>:<tag> [--replace]` uploads one and prints
  the line to reference it with; `goldboot iso list`, `info`, and `delete`
  manage the library. The GUI doesn't show it.
- The registry keeps them at `<data_dir>/.iso/<name>/<tag>.iso`
  (`goldboot-registry/src/isos.rs`), next to a `<tag>.iso.json` with the
  SHA256. ISOs copied there by hand are hashed the first time it's needed.
- `QemuBuilder::with_iso` resolves `registry:` URLs through the library; other
  URLs go through the download cache (`builder/sources.rs`). Media compressed
  with gzip or bzip2, or in a zip archive by itself, is decompressed into the
  download cache.
- `QemuBuilder::with_disk_image` does the same for install media that's a raw
  disk image (e.g. `steam_os`), which it attaches as a USB drive. What the VM
  writes to the drive isn't kept, so these builds can't use checkpoints.
- Ask mirrors for anything (checksum lists included) with `sources::http_get`,
  which says who's asking: some refuse requests without a `User-Agent`.
- `Iso::with_sha256` makes an ISO of a URL and a hash. For one whose hash has to
  be looked up, `Iso::listed_in` takes a known URL and `Iso::newest` finds the
  newest version in a directory; both read the mirror's checksum file.

## Updating for a new upstream OS release

1. **Add the new release variant** to the release enum (e.g. `V3_24`,
   `Bookworm`) at the top of the enum so it sorts newest-first.
2. **Keep EOL releases**
3. **Update the default variant** to the newest stable release.
4. **Update the default ISO** — find the new ISO filename, URL, and sha256
   checksum from the upstream mirror and update the `#[default(Iso { ... })]` on
   the `iso` field, or `default_iso()` where `iso` is optional (e.g. `debian`,
   `ubuntu`, `alpine_linux`). There, a config that leaves out `iso` gets the
   pinned ISO for the default release, and any other release's ISO is looked
   up from upstream when the build starts. `rocky_linux`, `alma_linux`,
   `oracle_linux`, `kali`, `devuan`, `gentoo` and `open_suse` pin none, because
   their mirrors only keep the latest ISO where it can be found: every ISO is
   looked up.
5. Run `cargo check` to confirm everything compiles.

# TODO

- Figure out how to package goldboot.efi so it's available to `goldboot install`
- Finish remaining builders
- Finish multiboot builds
- Bring back encrypted builds (the registry can't serve encrypted images yet)

## Open investigations

- `plan9` pins the checksum of an ISO downloaded over HTTP, because 9front
  publishes none to compare it with. Compare it with another mirror's.
- `windows_11`: resuming from the `install` checkpoint fails. The VM is
  restored, but SSH never answers ("No SSH connection to
  Administrator@localhost:<port> after 600s ... Session(-9)"), so builds need
  `--clean` to get past it. Possible causes to rule out: the TPM state lives in
  a fresh temp directory on each run and isn't part of the checkpoint, and the
  guest's network or clock after `loadvm`.
- `windows_11` `ssh_server` hasn't been through a real build yet. Check that
  Windows' sshd expands `%u` in `AuthorizedKeysFile` (log in with a key as an
  administrator and as a normal user on a deployed image), and that it makes
  new host keys on first start. If `%u` doesn't work, fall back to
  `administrators_authorized_keys` for administrators.
- `registry` hasn't been through a real build yet. Check an `HKLM` value and
  an `HKCU` value (as a user who first logs on to a deployed image), and that
  the default user's hive unloads.
- `windows_10` hasn't been through a real build yet. It's the `windows_11`
  build without the TPM and without the skipped checks, so check that Setup
  gets through the out-of-box experience unattended to the first logon, and
  `debloat`, which runs Win11Debloat's defaults for Windows 11.
- `open_suse` installs openSUSE's signed boot loader (shim), but its images
  have only been started with Secure Boot off. Start one on firmware that has
  Microsoft's keys enrolled.
- `aur` (`options::aur`) has only been through a real build of `steam_os`. For
  `arch_linux`, its script was tried in an Arch Linux ARM chroot.
