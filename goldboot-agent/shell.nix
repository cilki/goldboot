# The compilers build.sh needs, from a pinned nixpkgs so that building again
# gives the same binaries:
#
#   nix-shell --run ./build.sh
{ pkgs ? import (fetchTarball {
  url =
    "https://github.com/NixOS/nixpkgs/archive/a349d4b3ce421fa2a68b233bf13609665ebf0884.tar.gz";
  sha256 = "1xmp76sdbga06xqd9vallq5d8jscg8hsrqnfiyk6qpl2jz47a8qa";
}) { } }:

let
  # GCC for mingw-w64 that links against msvcrt.dll, for Windows before 10.
  # Only the compiler goes in the shell: as packages of it, the two toolchains
  # would add their flags to each other's environment. All that leaves out is
  # where GCC's thread library is, which it links every program against.
  mingw = cross:
    pkgs.writeShellScriptBin "${cross.stdenv.cc.targetPrefix}gcc" ''
      exec ${cross.stdenv.cc}/bin/${cross.stdenv.cc.targetPrefix}gcc -L${cross.windows.mcfgthreads}/lib "$@"
    '';
in pkgs.mkShellNoCC {
  packages = [
    pkgs.zig_0_17
    (mingw pkgs.pkgsCross.mingw-msvcrt-i686)
    (mingw pkgs.pkgsCross.mingw-msvcrt-x86_64)
  ];
}
