# The node image orchester-os (orchester.md §27).
#
#   nix build -f nix image        the disk image
#   nix build -f nix tests.boot   one image test (`just os-test boot`)
{
  nixpkgs ? import ./nixpkgs.nix,
}:
let
  pkgs = import nixpkgs { system = "x86_64-linux"; };
  inherit (pkgs) lib;
  orchester = pkgs.callPackage ./orchester.nix { };
  # Every NixOS module of the image, without the disk layout.
  modules = [
    ./os/system.nix
    ./os/orchester.nix
    ./os/state.nix
    { _module.args = { inherit orchester; }; }
  ];
  os = import (nixpkgs + "/nixos/lib/eval-config.nix") {
    system = null;
    modules = modules ++ [
      ./os/image.nix
      ./os/closure.nix
      { nixpkgs.pkgs = pkgs; }
    ];
  };
  test = file: pkgs.testers.runNixOSTest (import file { inherit modules os; });
  system-parts = pkgs.callPackage ./os/parts.nix { inherit (os) config; };
in
{
  inherit orchester;
  inherit (os.config.system.build) image toplevel;
  # What an update needs: both store partitions, their root hash and the UKI.
  inherit system-parts;
  # Programs for the one who makes a release: create the keys, and sign with
  # them.
  keys = pkgs.callPackage ./keys.nix { };
  sign = pkgs.callPackage ./sign.nix {
    inherit (os) config;
    inherit system-parts;
  };
  tests = lib.recurseIntoAttrs (
    lib.mapAttrs' (name: _: {
      name = lib.removeSuffix ".nix" name;
      value = test (./tests + "/${name}");
    }) (lib.filterAttrs (name: _: lib.hasSuffix ".nix" name) (builtins.readDir ./tests))
  );
}
