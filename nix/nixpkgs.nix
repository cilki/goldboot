# Pinned nixpkgs (nixos-26.05) shared by shell.nix and the Docker build, so the
# containers run exactly what the dev shell provides.
import (fetchTarball {
  url =
    "https://github.com/NixOS/nixpkgs/archive/90465a9eff07498f9617c2a97f2a048a421ea0e7.tar.gz";
  sha256 = "08ik2iql8jxgjab0azdkpim82v4jdvcf08zn8hm1d2rf3mqr18q3";
}) { }
