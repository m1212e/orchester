# The disk image: ESP, seed and the first slot (orchester.md §27, Layout).
# The second slot and `state` are created on the server.
{
  config,
  lib,
  pkgs,
  modulesPath,
  ...
}:
let
  # The image is built with `unshare --map-root-user fakeroot systemd-repart`.
  # Hosts such as Ubuntu, and with it GitHub's runners, forbid user
  # namespaces to unprivileged programs. fakeroot alone is enough for what
  # this image contains.
  withoutNamespaces = pkgs.symlinkJoin {
    name = "systemd-repart-without-namespaces";
    paths = [
      (pkgs.writeShellScriptBin "unshare" ''
        [ "$1" = --map-root-user ] && shift
        exec "$@"
      '')
      config.systemd.package
    ];
  };
  efi = "${config.systemd.package}/lib/systemd/boot/efi/systemd-bootx64.efi";
in
{
  imports = [ "${modulesPath}/image/repart.nix" ];

  image.repart = {
    enable = true;
    name = "orchester-os";
    package = withoutNamespaces;
    verityStore.enable = true;
    # Larger clusters than the default 4 KiB compress better.
    mkfsOptions.erofs = [
      "-zzstd"
      "-C65536"
    ];
    partitions = {
      "00-esp" = {
        contents = {
          "/EFI/BOOT/BOOTX64.EFI".source = efi;
          "/EFI/systemd/systemd-bootx64.efi".source = efi;
          "/loader/loader.conf".source = pkgs.writeText "loader.conf" "timeout 0\n";
        };
        repartConfig = {
          Type = "esp";
          Format = "vfat";
          Label = "esp";
          SizeMinBytes = "512M";
          SizeMaxBytes = "512M";
        };
      };
      "05-seed".repartConfig = {
        Type = "linux-generic";
        Format = "vfat";
        Label = "seed";
        SizeMinBytes = "16M";
        SizeMaxBytes = "16M";
      };
      # The free space behind both lets them grow to the size of a slot on the
      # server; without it a later, larger version would not fit (S5).
      "10-store-verity".repartConfig.PaddingMinBytes = "32M";
      "20-store".repartConfig.PaddingMinBytes = "1G";
    };
  };
}
