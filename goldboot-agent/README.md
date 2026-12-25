# goldboot-agent

A small C program that runs commands and transfers files for
`goldboot-registry` while it builds an image in a VM that has no SSH server
yet (install media, Windows Setup). It replaces sshdog.

It has **no authentication or encryption**: the registry reaches it only
through QEMU's user-mode port forward on `127.0.0.1`. Never run it on a
network anyone else can reach.

## Building

`agent.c` is one file with no dependencies beyond libc (and Winsock on
Windows). Its binaries are checked in at `goldboot-registry/assets/agent/`,
named `agent-<os>-<arch>[.exe]`. The registry looks one up by the platform of
a build:

- `<os>`: `linux`, `windows`, `freebsd`, or `darwin`
- `<arch>`: an `ImageArch` in lowercase (`amd64`, `arm64`, `i386`, `mips`,
  `mips64`, `s390x`)

The binaries with other names are for platforms goldboot can't build yet.

`build.sh` builds all of them. `shell.nix` takes its compilers from a pinned
nixpkgs, so building again gives the same files:

```sh
nix-shell --run ./build.sh
```

| OS        | Architectures                                                                                                                                                                 | Runs on                              | Built with                                             |
| --------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ------------------------------------ | ------------------------------------------------------ |
| `linux`   | `amd64`, `arm`, `arm64`, `arm64be`, `armeb`, `hexagon`, `i386`, `loong64`, `mips`, `mips64`, `mips64el`, `mipsel`, `powerpc`, `ppc64`, `ppc64el`, `riscv32`, `riscv64`, `s390x` | any distribution                     | `zig cc`, statically against musl                      |
| `windows` | `amd64`, `i386`                                                                                                                                                               | Windows XP and later                 | mingw-w64 GCC, against `msvcrt.dll`                    |
| `windows` | `arm64`                                                                                                                                                                       | Windows 10 and later                 | `zig cc`, against the Universal CRT                    |
| `darwin`  | `amd64`, `arm64`                                                                                                                                                              | macOS 10.8 (`arm64`: 11) and later   | `zig cc`, against libSystem                            |
| `freebsd` | `amd64`, `arm`, `arm64`, `i386`, `ppc64`, `ppc64el`, `riscv64`                                                                                                                | FreeBSD 14.0 and later               | `zig cc`, against the system's libc                    |
| `netbsd`  | `amd64`, `arm`, `arm64`, `arm64be`, `armeb`, `i386`, `mips`, `mipsel`, `powerpc`, `riscv32`, `riscv64`                                                                        | NetBSD 10.1 (RISC-V: 11.0) and later | `zig cc`, against the system's libc                    |

Guests from the 2000s are why each binary targets the oldest CPU its compiler
can: a 486 for Linux `i386` and a Pentium Pro for Windows `i386`, ARMv6K for
`arm` and `armeb` (with the soft-float ABI, as for `mips`, `mipsel`, and
`powerpc`), MIPS II for `mips` and `mipsel`, MIPS III for `mips64` and
`mips64el`, a PowerPC 970 for `ppc64`, and a z10 for `s390x`. FreeBSD's `arm`
is ARMv7 with hardware floating point.

Zig sets the limits of the rest. It has no static libc for macOS and the BSDs,
none older than the versions above, and none for PowerPC or 32-bit x86 Macs.
A NetBSD binary therefore needs an installed or live system: the installer
runs from a RAM disk without the shared libc. OpenBSD is left out because a
binary only runs on the release it was linked for.

One binary can also be built by hand:

```sh
cc -O2 -static -o ../goldboot-registry/assets/agent/agent-linux-amd64 agent.c
x86_64-w64-mingw32-gcc -O2 -static -o ../goldboot-registry/assets/agent/agent-windows-amd64.exe agent.c -lws2_32
```

Link Linux binaries statically (e.g. against musl), because install media
ship different C libraries. `goldboot-registry`'s `build.rs` puts everything
in `assets/agent/` in a FAT16 image built into the registry, which build VMs
get as a drive. A build fails early when the registry has no agent for its
VM's platform.

## Running

```
agent-linux-amd64 [port]
```

It listens on all interfaces on the port (default 2222) and serves each
connection on its own process (POSIX) or thread (Windows). On Linux and
FreeBSD, `QemuProcess::start_agent` types the commands on the guest's screen: they
find the drive among the disks, mount it, and start the agent. On Windows,
the first logon runs `goldboot-agent.cmd` from the drive, which opens the
firewall, starts the agent, and writes `goldboot: agent ready` to COM1.

The drive is a FAT16 filesystem with no partition table, attached on the bus
a builder picks (`DriveBus`): virtio, USB 3, USB 2, or IDE.

## Protocol

Every connection carries one request. Integers are big-endian; a *string* is
a `u32` length followed by that many bytes (UTF-8).

1. The agent sends the greeting: the 8 bytes `GBAGENT` `0x01`. QEMU accepts
   connections to a forwarded port whether or not anything in the guest
   listens, so the greeting is how the client knows the agent is up.
2. The client sends one request:

| Op    | Request                                                             | Reply                                                            |
| ----- | ------------------------------------------------------------------- | ---------------------------------------------------------------- |
| `'x'` | `u32` count, count × (string name, string value), string command | any number of `'o'` string (stdout) and `'e'` string (stderr), then `'x'` `i32` exit code |
| `'p'` | string path, `u32` mode, `u64` size, size bytes                     | `'k'`                                                            |
| `'g'` | string path                                                         | `'d'` `u64` size, size bytes                                     |

Any request can be answered with `'f'` string (an error message) instead.

- **exec** (`'x'`) runs the command through `/bin/sh -c` (POSIX) or
  `cmd.exe /d /s /c "<command>"` (Windows), with the variables added to the
  agent's environment and stdin empty. A command killed by a signal exits
  with 128 + the signal number. The reply ends once the command exits and
  its output is drained, even if something it started in the background
  still holds its output open.
- **put** (`'p'`) creates or replaces a file with the given mode (ignored on
  Windows).
- **get** (`'g'`) reads a file.

The client is `AgentConnection` in `goldboot-registry/src/builder/agent.rs`.
