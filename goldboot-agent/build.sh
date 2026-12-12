#!/bin/sh
# Builds goldboot-agent for every platform, into goldboot-registry/assets/agent
# or the directory given:
#
#   nix-shell --run ./build.sh
#
# shell.nix provides the compilers: Zig, whose `zig cc` brings the C library
# of each target (musl for Linux, linker stubs of the system's for macOS and
# the BSDs), and the mingw-w64 GCCs that link against msvcrt.dll for old
# Windows.

set -eu

# Target names and what they produce change between Zig releases
ZIG_VERSION=0.17.1

# Binary, then the Zig target or the GCC that builds it, then flags. The CPUs
# and OS versions are the oldest the toolchain can target, so the binaries
# also run in guests from the 2000s where it can. The registry looks a binary
# up as agent-<os>-<arch>, with the architecture named like goldboot's
# ImageArch (as Debian does).
TARGETS="
agent-linux-amd64        x86_64-linux-musl
agent-linux-arm          arm-linux-musleabi        -mcpu=arm1176jz_s
agent-linux-arm64        aarch64-linux-musl
agent-linux-arm64be      aarch64_be-linux-musl
agent-linux-armeb        armeb-linux-musleabi      -mcpu=arm1176jz_s
agent-linux-hexagon      hexagon-linux-musl
agent-linux-i386         x86-linux-musl            -mcpu=i486
agent-linux-loong64      loongarch64-linux-musl
agent-linux-mips         mips-linux-musleabi       -mcpu=mips2
agent-linux-mips64       mips64-linux-muslabi64    -mcpu=mips3
agent-linux-mips64el     mips64el-linux-muslabi64  -mcpu=mips3
agent-linux-mipsel       mipsel-linux-musleabi     -mcpu=mips2
agent-linux-powerpc      powerpc-linux-musleabi    -mcpu=ppc
agent-linux-ppc64        powerpc64-linux-musl      -mcpu=ppc64
agent-linux-ppc64el      powerpc64le-linux-musl
agent-linux-riscv32      riscv32-linux-musl
agent-linux-riscv64      riscv64-linux-musl
agent-linux-s390x        s390x-linux-musl          -mcpu=z10
agent-windows-amd64.exe  x86_64-w64-mingw32-gcc
agent-windows-arm64.exe  aarch64-windows-gnu
agent-windows-i386.exe   i686-w64-mingw32-gcc
agent-darwin-amd64       x86_64-macos.10.8
agent-darwin-arm64       aarch64-macos.11.0
agent-freebsd-amd64      x86_64-freebsd.14.0
agent-freebsd-arm        arm-freebsd.14.0-eabihf
agent-freebsd-arm64      aarch64-freebsd.14.0
agent-freebsd-i386       x86-freebsd.14.0
agent-freebsd-ppc64      powerpc64-freebsd.14.0
agent-freebsd-ppc64el    powerpc64le-freebsd.14.0
agent-freebsd-riscv64    riscv64-freebsd.14.0
agent-netbsd-amd64       x86_64-netbsd.10.1
agent-netbsd-arm         arm-netbsd.10.1-eabi
agent-netbsd-arm64       aarch64-netbsd.10.1
agent-netbsd-arm64be     aarch64_be-netbsd.10.1
agent-netbsd-armeb       armeb-netbsd.10.1-eabi
agent-netbsd-i386        x86-netbsd.10.1
agent-netbsd-mips        mips-netbsd.10.1-eabi
agent-netbsd-mipsel      mipsel-netbsd.10.1-eabi
agent-netbsd-powerpc     powerpc-netbsd.10.1-eabihf
agent-netbsd-riscv32     riscv32-netbsd.11.0
agent-netbsd-riscv64     riscv64-netbsd.11.0
"

src=$(cd "$(dirname "$0")" && pwd)
out=${1:-$src/../goldboot-registry/assets/agent}

if [ "$(zig version 2>/dev/null)" != "$ZIG_VERSION" ]; then
    echo "build.sh: needs Zig $ZIG_VERSION; run it with nix-shell --run ./build.sh" >&2
    exit 1
fi

mkdir -p "$out"
echo "$TARGETS" | while read -r name target flags; do
    [ -n "$name" ] || continue
    case $target in
    *-gcc) cc=$target ;;
    *) cc="zig cc -target $target" ;;
    esac
    libs=
    case $name in
    # Install media ship different C libraries, or none
    agent-linux-*) flags="$flags -static" ;;
    agent-windows-*) flags="$flags -static" libs=-lws2_32 ;;
    # macOS has no static libc, and Zig none for the BSDs. The system's is
    # on every install, and on FreeBSD's install media.
    agent-darwin-* | agent-freebsd-* | agent-netbsd-*) ;;
    esac
    echo "Building $name"
    # shellcheck disable=SC2086
    $cc -O2 -s $flags -o "$out/$name" "$src/agent.c" $libs </dev/null
done

echo "Built into $out:"
ls -l "$out"
