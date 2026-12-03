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
        goldboot = pkgs.goldboot.overrideAttrs (_: {
          src = ../.;
          cargoDeps = pkgs.rustPlatform.importCargoLock {
            lockFile = ../Cargo.lock;
            outputHashes = {
              "egui_term-0.1.0" =
                "sha256-LpaxSfr6S9nUgLw8KS2O/0wVDwV5SLn/XZqTElfXZ18=";
            };
          };
        });

        # The UKI feature build, the initramfs, and ukify are defined in
        # ./uki/package.nix; the init scripts it installs come from ./uki.
        goldboot-uki = pkgs.callPackage ./uki/package.nix { inherit goldboot; };

        # Create bootable ISO image with the UKI
        bootFile = if system == "x86_64-linux" then "BOOTX64.EFI" else "BOOTAA64.EFI";

        goldboot-iso = pkgs.stdenv.mkDerivation {
          name = "goldboot-iso";

          nativeBuildInputs = [ pkgs.xorriso pkgs.dosfstools pkgs.mtools ];

          buildCommand = ''
            mkdir -p $out iso/EFI/BOOT
            cp ${goldboot-uki}/goldboot.efi iso/EFI/BOOT/${bootFile}

            ${pkgs.xorriso}/bin/xorriso \
              -as mkisofs \
              -o $out/goldboot.iso \
              -isohybrid-mbr ${pkgs.syslinux}/share/syslinux/isohdpfx.bin \
              -c boot.cat \
              -b EFI/BOOT/${bootFile} \
              -no-emul-boot \
              -boot-load-size 4 \
              -boot-info-table \
              --efi-boot EFI/BOOT/${bootFile} \
              -efi-boot-part \
              --efi-boot-image \
              --protective-msdos-label \
              iso

            echo "ISO created at $out/goldboot.iso"
          '';
        };

        # Run scripts for QEMU testing
        run-x86_64 = pkgs.writeShellScriptBin "run-x86_64" ''
          # Set up ESP directory structure in temp directory
          ESP_DIR=$(mktemp -d)
          mkdir -p $ESP_DIR/EFI/Boot
          cp result/goldboot.efi $ESP_DIR/EFI/Boot/BootX64.efi

          # Create a FAT32 disk image from the images directory
          IMAGES_DIR=/var/lib/goldboot/images
          IMAGES_IMG=$(mktemp)
          IMAGES_SIZE=$(du -sb $IMAGES_DIR | cut -f1)
          IMAGES_SIZE=$((IMAGES_SIZE + 64*1024*1024))  # Add 64MB padding
          truncate -s $IMAGES_SIZE $IMAGES_IMG
          ${pkgs.dosfstools}/bin/mkfs.vfat -F 32 $IMAGES_IMG
          ${pkgs.mtools}/bin/mcopy -i $IMAGES_IMG -s $IMAGES_DIR/* ::

          # Unformatted target device file
          target_device=$(mktemp)
          truncate -s 10G $target_device

          qemu-system-x86_64 \
            -nodefaults --enable-kvm -m 8G -machine q35 -smp 4 \
            -drive if=pflash,format=raw,file=${pkgs.OVMF.fd}/FV/OVMF_CODE.fd,readonly=on \
            -drive if=pflash,format=raw,file=${pkgs.OVMF.fd}/FV/OVMF_VARS.fd,readonly=on \
            -drive format=raw,file=fat:rw:$ESP_DIR \
            -drive format=raw,file=$IMAGES_IMG,id=images,if=none,readonly=on \
            -device virtio-blk-pci,drive=images \
            -drive format=raw,file=$target_device,id=target,if=none \
            -device virtio-blk-pci,drive=target \
            -netdev user,id=user.0 -device virtio-net-pci,netdev=user.0 \
            -serial stdio \
            -device virtio-gpu-pci \
            -device usb-ehci \
            -device usb-kbd \
            -display gtk,gl=off

          rm -rf $ESP_DIR
          rm -f $IMAGES_IMG
        '';

        run-aarch64 = pkgs.writeShellScriptBin "run-aarch64" ''
          # Set up ESP directory structure in temp directory
          ESP_DIR=$(mktemp -d)
          mkdir -p $ESP_DIR/EFI/Boot
          cp result/goldboot.efi $ESP_DIR/EFI/Boot/BootAA64.efi

          qemu-system-aarch64 \
            -nodefaults --enable-kvm -m 8G -machine virt -cpu cortex-a72 -smp 4 \
            -drive if=pflash,format=raw,file=${pkgs.OVMF.fd}/FV/OVMF_CODE.fd,readonly=on \
            -drive if=pflash,format=raw,file=${pkgs.OVMF.fd}/FV/OVMF_VARS.fd,readonly=on \
            -drive format=raw,file=fat:rw:$ESP_DIR \
            -netdev user,id=user.0 -device virtio-net-pci,netdev=user.0 \
            -serial stdio -device isa-debug-exit,iobase=0xf4,iosize=0x04 -vga std

          rm -rf $ESP_DIR
        '';

      in {
        packages = {
          default = goldboot-uki;
          goldboot-initramfs = goldboot-uki.initrd;
          inherit goldboot goldboot-uki goldboot-iso;
        };

        # Development shell
        devShells.default = pkgs.mkShell {
          buildInputs = [
            # Testing/debugging tools
            pkgs.qemu
            pkgs.OVMF

            # Run scripts
            run-x86_64
            run-aarch64
          ];

          shellHook = ''
            echo "Goldboot UKI Development Environment"
            echo ""
            echo "Available commands:"
            echo "  nix build .#goldboot            - Build just the binary"
            echo "  nix build .#goldboot-uki        - Build the complete UKI"
            echo "  nix build                       - Build default (UKI image)"
            echo ""
            echo "Test with QEMU:"
            echo "  run-x86_64   - Run with QEMU x86_64"
            echo "  run-aarch64  - Run with QEMU aarch64"
          '';
        };
      });
}
