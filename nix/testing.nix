# What a test adds to the image, so that the test driver can look inside: it
# works through a root shell, which the real system does not have.
{ lib, pkgs, ... }:
{
  imports = [ ./os/image.nix ];

  system.forbiddenDependenciesRegexes = lib.mkForce [ ];
  systemd.services.backdoor.path = with pkgs; [
    bashNonInteractive
    containerd
    coreutils
    gnugrep
    lvm2
    nftables
    systemd
    util-linux
  ];
  # Start the image's own disk, its loader and its kernel.
  virtualisation = {
    directBoot.enable = false;
    mountHostNixStore = false;
    useEFIBoot = true;
    fileSystems = lib.mkForce { };
    memorySize = 2048;
  };
}
