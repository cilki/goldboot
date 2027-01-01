{
  description = "Goldboot - Immutable infrastructure for bare metal";

  inputs = {
    # goldboot and goldboot-uki are packaged in nixpkgs; this flake only
    # rebuilds them from the working tree. Until the packages land upstream,
    # this points at the branch they live on.
    nixpkgs.url = "github:cilki/nixpkgs/goldboot";
    flake-utils.url = "github:numtide/flake-utils";
  };

  outputs = { self, nixpkgs, flake-utils }:
    flake-utils.lib.eachSystem [ "x86_64-linux" "aarch64-linux" ] (system:
      let
        pkgs = import nixpkgs { inherit system; };

        # nixpkgs' goldboot, built from this working tree instead of a tag
        goldboot = pkgs.goldboot.overrideAttrs (old: {
          src = ../.;
          cargoDeps = pkgs.rustPlatform.importCargoLock {
            lockFile = ../Cargo.lock;
          };
          # Slint finds fonts with fontconfig
          buildInputs = old.buildInputs ++ [ pkgs.fontconfig ];
        });

        # The UKI feature build, the initramfs, and ukify are defined in
        # ./uki/package.nix; the init scripts it installs come from ./uki.
        goldboot-uki = pkgs.callPackage ./uki/package.nix { inherit goldboot; };

        # Boots the UKI in QEMU with an empty disk to deploy to. It reaches a
        # registry on this machine at http://10.0.2.2:3000. Arguments are passed
        # on to QEMU.
        run-uki = with pkgs.stdenv.hostPlatform;
          pkgs.writeShellScriptBin "run-uki" ''
            set -e
            dir=$(mktemp -d)
            trap 'rm -rf "$dir"' EXIT

            install -D ${goldboot-uki}/goldboot.efi "$dir/esp/EFI/BOOT/BOOT${efiArch}.EFI"
            install -m 644 ${pkgs.OVMF.variables} "$dir/vars.fd"
            truncate -s 10G "$dir/target"

            ${pkgs.qemu}/bin/qemu-system-${qemuArch} \
              -nodefaults -enable-kvm -cpu host -smp 4 -m 8G \
              -machine ${if isAarch64 then "virt" else "q35"} \
              -drive if=pflash,format=raw,file=${pkgs.OVMF.firmware},readonly=on \
              -drive if=pflash,format=raw,file="$dir/vars.fd" \
              -drive format=raw,file=fat:rw:"$dir/esp" \
              -drive if=virtio,format=raw,file="$dir/target" \
              -netdev user,id=net -device virtio-net-pci,netdev=net \
              -device virtio-gpu-pci -device usb-ehci -device usb-kbd \
              -display gtk,gl=off -serial stdio "$@"
          '';

      in {
        packages = {
          default = goldboot-uki;
          goldboot-initramfs = goldboot-uki.initrd;
          inherit goldboot goldboot-uki run-uki;
        };
      });
}
