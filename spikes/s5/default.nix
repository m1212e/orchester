# Spike S5: an image with A/B slots, boot counting and an encrypted `/var`.
#
# `keys` is a directory made by ./keys.sh. The keys end up in the Nix store,
# which is fine for this spike and only for it.
{
  nixpkgs,
  keys,
  version ? "1.0.0",
  # What fails in this version: "health" its health check, "state" the setup.
  broken ? null,
}:
let
  system = import (nixpkgs + "/nixos/lib/eval-config.nix") {
    system = "x86_64-linux";
    modules = [ module ];
  };
  slots = import ./slots.nix;

  module =
    { lib, pkgs, config, modulesPath, ... }:
    let
      ini = pkgs.formats.ini { };
      definitions =
        name: partitions:
        pkgs.linkFarm name (
          lib.mapAttrsToList (file: Partition: {
            name = "${file}.conf";
            path = ini.generate "${file}.conf" { inherit Partition; };
          }) partitions
        );
      tools = with pkgs; [
        bash coreutils util-linux gnugrep gnused gawk jq
        cryptsetup e2fsprogs dosfstools mtools efibootmgr tpm2-tools
        config.systemd.package
      ];
      restart = {
        overrideStrategy = "asDropin";
        serviceConfig = {
          ExecStartPre = [ "" ];
          ExecStart = [ "" "systemctl --no-block reboot" ];
          StandardOutput = "journal+console";
        };
      };
    in
    {
      imports = [
        "${modulesPath}/profiles/image-based-appliance.nix"
        "${modulesPath}/image/repart.nix"
      ];
      system.stateVersion = "26.11";
      system.image = { id = "orchester-os"; inherit version; };
      networking.hostName = "";
      networking.firewall.enable = false;
      users.allowNoPasswordLogin = true;
      environment.usrbinenv = null;
      boot.loader.grub.enable = false;
      boot.kernelParams = [
        "console=ttyS0"
        "systemd.journald.forward_to_console=1"
        "systemd.show_status=0"
        "panic=5"
        # A tmpfs root would get a new machine id, and a new journal, on each boot.
        "systemd.machine_id=firmware"
      ];
      boot.initrd.availableKernelModules = [
        "virtio_pci" "virtio_blk" "virtio_scsi" "nvme" "ahci" "sd_mod"
        "usb_storage" "uas" "xhci_pci" "tpm_tis" "tpm_crb"
      ];
      # Off by default in NixOS; the signed policy names the phase.
      boot.initrd.systemd.tpm2.pcrphases.enable = true;
      systemd.tpm2.pcrphases.enable = true;
      # systemd ships this as tmpfiles.d/20-systemd-stub.conf, NixOS leaves it
      # out of the initrd: without it the signed policy never reaches /run.
      boot.initrd.systemd.tmpfiles.settings."20-systemd-stub" =
        {
          "/run/systemd/tpm2-pcr-signature.json".C = { mode = "0444"; argument = "/.extra/tpm2-pcr-signature.json"; };
          "/run/systemd/tpm2-pcr-public-key.pem".C = { mode = "0444"; argument = "/.extra/tpm2-pcr-public-key.pem"; };
        };
      boot.kernelModules = [ "9p" "9pnet_virtio" "dm_crypt" "vfat" "ext4" "loop" ];
      services.getty.autologinUser = null;
      systemd.services."getty@".enable = false;
      systemd.services."serial-getty@".enable = false;
      fileSystems."/" = { fsType = "tmpfs"; options = [ "mode=0755" ]; };

      # A stick and the disk it installed have the same store, so also the same
      # partition UUIDs. Only the disk whose ESP was started may offer them.
      boot.initrd.services.udev.rules = ''
        SUBSYSTEM=="block", ENV{DEVTYPE}=="partition", IMPORT{parent}="ID_PART_GPT_AUTO_ROOT_DISK"
        SUBSYSTEM=="block", ENV{DEVTYPE}=="partition", ENV{ID_PART_GPT_AUTO_ROOT_DISK}!="1", ENV{ID_PART_ENTRY_TYPE}=="8484680c-9521-48c6-9c11-b0720656f69e|77ff5f63-e7b6-4633-acf4-1565b864c0e6", SYMLINK-="disk/by-partuuid/$env{ID_PART_ENTRY_UUID}"
      '';

      # The UKI: a signed PCR 11 policy, Secure Boot signature. Its name has no
      # tries: only an update adds them, there is nothing to go back to before.
      boot.uki.settings = {
        UKI = {
          SecureBootSigningTool = "systemd-sbsign";
          SignKernel = false; # systemd-sbsign cannot check whether it is signed already
          SecureBootPrivateKey = "${keys}/db.key";
          SecureBootCertificate = "${keys}/db.pem";
        };
        # The policy holds only until sysinit.target: later nobody can unseal.
        "PCRSignature:setup" = {
          PCRPrivateKey = "${keys}/pcr.key";
          PCRPublicKey = "${keys}/pcr.pub";
          Phases = "enter-initrd:leave-initrd";
        };
      };

      image.repart = {
        enable = true;
        name = "orchester-os";
        verityStore.enable = true;
        mkfsOptions.erofs = [ "-zzstd,level=3" ];
        partitions."00-esp" = {
          contents = {
            "/EFI/BOOT/BOOTX64.EFI".source = "${signedBoot}/systemd-bootx64.efi";
            "/EFI/systemd/systemd-bootx64.efi".source = "${signedBoot}/systemd-bootx64.efi";
            "/loader/loader.conf".source = pkgs.writeText "loader.conf" ''
              timeout 0
              secure-boot-enroll force
              secure-boot-enroll-timeout-sec 0
            '';
            "/loader/keys/auto".source = "${keys}/auto";
          };
          repartConfig = { Type = "esp"; Format = "vfat"; Label = "esp"; SizeMinBytes = "256M"; };
        };
        # Room for the slot to grow to its full size on the server.
        partitions."10-store-verity".repartConfig.PaddingMinBytes = slots.verity;
        partitions."20-store".repartConfig.PaddingMinBytes = slots.store;
      };

      environment.etc."s5/tpm.d".source = definitions "s5-tpm" (slots.onServer // {
        "70-state" = slots.state // { Encrypt = "tpm2"; };
      });
      environment.etc."s5/plain.d".source = definitions "s5-plain" (slots.onServer // {
        "70-state" = slots.state // { Encrypt = "key-file"; };
      });
      environment.etc."s5/install.d".source = definitions "s5-install" slots.install;
      environment.etc."s5/from-stick.sh".source = ./from-stick.sh;

      # Stage 2: create or open `state`, before anything may use `/var`.
      systemd.services.s5-state = {
        unitConfig = {
          DefaultDependencies = false;
          ConditionKernelCommandLine = "!s5.nostate";
        };
        after = [ "systemd-udevd.service" "systemd-modules-load.service" "systemd-tpm2-setup-early.service" ];
        wants = [ "systemd-udevd.service" ];
        before = [ "var.mount" "sysinit.target" "shutdown.target" ];
        conflicts = [ "shutdown.target" ];
        path = tools;
        serviceConfig = {
          Type = "oneshot";
          RemainAfterExit = true;
          ExecStart = if broken == "state" then "${pkgs.coreutils}/bin/false" else "${pkgs.bash}/bin/bash ${./state.sh}";
          StandardOutput = "journal+console";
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
          requires = [ "s5-state.service" ];
          after = [ "s5-state.service" ];
          before = [ "local-fs.target" ];
          requiredBy = [ "local-fs.target" ];
          unitConfig.DefaultDependencies = false;
        }
      ];

      # The health check of a boot that is still being counted.
      systemd.services.s5-healthy = {
        requiredBy = [ "boot-complete.target" ];
        before = [ "boot-complete.target" ];
        unitConfig = {
          ConditionPathExists = "/sys/firmware/efi/efivars/LoaderBootCountPath-4a67b082-0a4c-41cf-b6c7-440b29bb8c4f";
          FailureAction = "reboot";
        };
        serviceConfig = {
          Type = "oneshot";
          RemainAfterExit = true;
          ExecStart = if broken == "health" then "${pkgs.coreutils}/bin/false" else "${pkgs.coreutils}/bin/true";
        };
      };

      # Emergency mode waits for an administrator who cannot log in; restarting
      # instead lets boot counting go back to the old version.
      systemd.services.emergency = restart;
      boot.initrd.systemd.services.emergency = restart;

      # Runs the scenario that the host passes in as a credential.
      systemd.services.s5-scenario = {
        wantedBy = [ "multi-user.target" ];
        after = [ "local-fs.target" "s5-state.service" "boot-complete.target" "systemd-bless-boot.service" "systemd-journal-flush.service" ];
        path = tools;
        serviceConfig = {
          Type = "oneshot";
          ImportCredential = "s5.scenario";
          StandardOutput = "journal+console";
          StandardError = "journal+console";
          ExecStart = "${pkgs.bash}/bin/bash ${./scenario.sh}";
        };
      };
    };

  pkgs = system.pkgs;
  signedBoot = pkgs.runCommand "systemd-boot-signed" { } ''
    mkdir $out
    ${pkgs.systemd}/lib/systemd/systemd-sbsign sign \
      --private-key=${keys}/db.key --certificate=${keys}/db.pem \
      --output=$out/systemd-bootx64.efi \
      ${pkgs.systemd}/lib/systemd/boot/efi/systemd-bootx64.efi
    cp $out/systemd-bootx64.efi $out/systemd-bootx64.efi.signed
  '';
  build = system.config.system.build;
in
{
  inherit (system) config;
  inherit (build) image uki;
  # What a release holds: the two partitions as files and their hashes.
  parts = pkgs.runCommand "orchester-os-parts-${version}" { nativeBuildInputs = [ pkgs.jq ]; } ''
    mkdir $out
    raw=$(echo ${build.intermediateImage}/*.raw)
    json=${build.intermediateImage}/repart-output.json
    cut() {
      offset=$(jq -r ".[] | select(.type==\"$1\") | .offset" $json)
      size=$(jq -r ".[] | select(.type==\"$1\") | .raw_size" $json)
      dd if=$raw of=$out/$2 bs=1M iflag=skip_bytes,count_bytes skip=$offset count=$size status=none
    }
    cut usr-x86-64 store
    cut usr-x86-64-verity store-verity
    jq -r '.[] | select(.type=="usr-x86-64-verity") | .roothash' $json > $out/roothash
    cp ${build.uki}/*.efi $out/uki.efi
    echo ${version} > $out/version
  '';
}
