# The runtime environments the Docker images install with `nix-env -if`, one
# attribute for each image.
let
  pkgs = import ./nixpkgs.nix;
  runtime = import ./runtime.nix { inherit pkgs; };

  # The binaries are built outside of nix, so the libraries they're linked
  # against have to be listed for garbage collection to leave them
  profile = name: libs: paths:
    pkgs.buildEnv {
      name = "${name}-runtime";
      paths = paths ++ map pkgs.lib.getLib
        (libs ++ [ pkgs.stdenv.cc.libc pkgs.stdenv.cc.cc pkgs.openssl ]);
    };
in {
  goldboot =
    profile "goldboot" (runtime.guiLibs ++ [ pkgs.udev pkgs.fontconfig ])
    runtime.client;
  goldboot-registry = profile "goldboot-registry" [ ] runtime.registry;
}
