{ pkgs ? import (fetchTarball
  "https://github.com/NixOS/nixpkgs/archive/nixos-unstable.tar.gz") { } }:

with pkgs;

mkShell rec {
  nativeBuildInputs = [ pkg-config cargo rustc rust-analyzer rustfmt clippy ];
  # qemu also provides the UEFI firmware for build VMs of every architecture
  # (share/qemu/edk2-*.fd), which the registry finds through the firmware
  # descriptors in share/qemu/firmware. swtpm emulates the TPM some OSes need
  # (e.g. Windows 11).
  buildInputs = [ cmake libclang openssl udev libinput fontconfig wayland libxkbcommon libGL qemu swtpm ];
  LD_LIBRARY_PATH = lib.makeLibraryPath buildInputs;
}
