# The first start and the encrypted `/var` (orchester.md §27, D19.6). What
# happens to the disk is decided in `crates/orchester/src/os/setup.rs`.
{
  config,
  pkgs,
  orchester,
  ...
}:
{
  # The signed policy names the phase of the start until which the TPM gives
  # out the key. NixOS measures the phases only when asked to.
  boot.initrd.systemd.tpm2.pcrphases.enable = true;
  systemd.tpm2.pcrphases.enable = true;
  # systemd's 20-systemd-stub.conf, which NixOS leaves out of the initrd:
  # brings the policy from the UKI to where the setup finds it.
  boot.initrd.systemd.tmpfiles.settings."20-systemd-stub" =
    let
      copy = name: {
        "/run/systemd/${name}".C = {
          mode = "0444";
          argument = "/.extra/${name}";
        };
      };
    in
    copy "tpm2-pcr-signature.json" // copy "tpm2-pcr-public-key.pem";
  # A throwaway key until D19.9.
  boot.uki.settings."PCRSignature:setup" = {
    PCRPrivateKey = "${../tests/keys/pcr.key}";
    PCRPublicKey = "${../tests/keys/pcr.pub}";
    Phases = "enter-initrd:leave-initrd";
  };
  boot.initrd.availableKernelModules = [
    "tpm_crb"
    "tpm_tis"
  ];
  boot.kernelModules = [
    "dm_crypt"
    "ext4"
  ];

  # A stick and the disk it installed hold the same system, so their store
  # partitions have the same UUIDs. Only the disk whose ESP was started may
  # offer them; else a server might run from the stick (S5).
  boot.initrd.services.udev.rules = ''
    SUBSYSTEM=="block", ENV{DEVTYPE}=="partition", IMPORT{parent}="ID_PART_GPT_AUTO_ROOT_DISK"
    SUBSYSTEM=="block", ENV{DEVTYPE}=="partition", ENV{ID_PART_GPT_AUTO_ROOT_DISK}!="1", ENV{ID_PART_ENTRY_TYPE}=="8484680c-9521-48c6-9c11-b0720656f69e|77ff5f63-e7b6-4633-acf4-1565b864c0e6", SYMLINK-="disk/by-partuuid/$env{ID_PART_ENTRY_UUID}"
  '';

  systemd.services.orchester-setup = {
    description = "Orchester disk setup";
    wants = [
      "network-pre.target"
      "systemd-udevd.service"
    ];
    after = [
      "systemd-modules-load.service"
      "systemd-tpm2-setup-early.service"
      "systemd-udevd.service"
    ];
    before = [
      # It may write the address of the machine.
      "network-pre.target"
      "shutdown.target"
      # After it the TPM keeps the key to itself.
      "sysinit.target"
      "systemd-networkd.service"
      "var.mount"
    ];
    conflicts = [ "shutdown.target" ];
    unitConfig.DefaultDependencies = false;
    path = [
      config.systemd.package
      pkgs.e2fsprogs
      pkgs.efibootmgr
      pkgs.util-linux
    ];
    environment = {
      # The program wants a home, although it keeps nothing there.
      HOME = "/run";
      RUST_LOG = "info";
    };
    serviceConfig = {
      Type = "oneshot";
      RemainAfterExit = true;
      ExecStart = "${orchester}/bin/orchester os setup";
    };
  };
  # Installing takes longer than the 90 s systemd waits for a device.
  systemd.units."dev-mapper-state.device" = {
    overrideStrategy = "asDropin";
    text = "[Unit]\nJobRunningTimeoutSec=infinity\n";
  };
  # Not `fileSystems."/var"`: NixOS mounts that one in the initrd.
  systemd.mounts = [
    {
      what = "/dev/mapper/state";
      where = "/var";
      type = "ext4";
      options = "nodev,nosuid";
      requires = [ "orchester-setup.service" ];
      after = [ "orchester-setup.service" ];
      before = [ "local-fs.target" ];
      requiredBy = [ "local-fs.target" ];
      unitConfig.DefaultDependencies = false;
    }
  ];
}
