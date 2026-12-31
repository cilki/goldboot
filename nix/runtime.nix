# What the binaries need at runtime, shared between shell.nix and the Docker
# images (via profile.nix).
{ pkgs }:

with pkgs;
{
  # Slint's winit backend dlopens its windowing libraries
  guiLibs = [ wayland libxkbcommon libx11 libxcursor libxi libxcb ];

  client = [
    # Lists the files `goldboot build` leaves out of the context
    gitMinimal
    # partx, e2fsprogs, f2fs-tools, and ntfs3g grow the trailing partition's
    # filesystem after a deploy
    util-linux
    e2fsprogs
    f2fs-tools
    ntfs3g
  ];

  registry = [
    # Also provides the UEFI firmware for build VMs of every architecture
    # (share/qemu/edk2-*.fd), which the registry finds through the firmware
    # descriptors in share/qemu/firmware
    qemu
    # Emulates the TPM some OSes need (e.g. Windows 11)
    swtpm
    # e2fsck and tune2fs, for laying out images like the previous one
    e2fsprogs
  ];
}
