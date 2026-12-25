{ pkgs ? import ./nix/nixpkgs.nix }:

with pkgs;

let runtime = import ./nix/runtime.nix { inherit pkgs; };
in mkShell rec {
  nativeBuildInputs = [ pkg-config cargo rustc rust-analyzer rustfmt clippy ];
  buildInputs = [ cmake libclang openssl udev libinput fontconfig wayland libxkbcommon libGL ]
    ++ runtime.client ++ runtime.registry;
  LD_LIBRARY_PATH = lib.makeLibraryPath buildInputs;
  # Slint's winit backend dlopens its windowing libraries. sudo drops
  # LD_LIBRARY_PATH, so the GUI also finds them through the binary's RUNPATH
  # (like the nixpkgs package does).
  RUSTFLAGS = "-C link-arg=-Wl,-rpath,${lib.makeLibraryPath runtime.guiLibs}";
}
