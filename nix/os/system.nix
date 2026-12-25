# The system: what a node needs and nothing else (orchester.md §27).
{
  config,
  lib,
  pkgs,
  modulesPath,
  orchester,
  ...
}:
let
  # Emergency mode would wait for an administrator, and nobody can log in.
  # Restarting lets boot counting go back to the version before (S5).
  restart = {
    overrideStrategy = "asDropin";
    serviceConfig = {
      ExecStartPre = [ "" ];
      ExecStart = [
        ""
        "systemctl --no-block reboot"
      ];
    };
  };

  # orchester talks to containerd itself, so the interface for Kubernetes
  # stays off.
  containerdConfig = pkgs.writeText "containerd.toml" ''
    version = 3
    disabled_plugins = [
      "io.containerd.cri.v1.images",
      "io.containerd.cri.v1.runtime",
      "io.containerd.grpc.v1.cri",
    ]
  '';

  # The firmware of server network cards only; all of it is several 100 MB.
  # `mellanox` is left out: it is for switches, the cards carry their own.
  nicFirmware = pkgs.runCommand "nic-firmware" { } ''
    cd ${pkgs.linux-firmware}/lib/firmware
    mkdir -p $out/lib/firmware
    for path in rtl_nic bnx2 bnx2x* bnxt* cxgb3 cxgb4 e100 intel/ice qed tigon; do
      [ -e "$path" ] && cp -r --parents "$path" $out/lib/firmware/
    done
  '';
in
{
  imports = [
    "${modulesPath}/profiles/image-based-appliance.nix"
    "${modulesPath}/profiles/bashless.nix"
  ];

  system.stateVersion = "26.11";
  system.image = {
    id = "orchester-os";
    version = lib.fileContents ./version;
  };
  environment.systemPackages = [ orchester ];

  # Nobody logs in.
  users.allowNoPasswordLogin = true;
  # The users are part of the image: udev wants to know them before the setup
  # has opened `/var`, where NixOS would keep them otherwise. So every one
  # needs an id that no update changes.
  services.userborn.static = true;
  users.users.nscd.uid = 901;
  users.groups.nscd.gid = 901;
  users.users.systemd-oom.uid = 902;
  users.groups.systemd-oom.gid = 902;
  users.groups.polkituser.gid = config.users.users.polkituser.uid;
  users.groups.systemd-coredump.gid = config.users.users.systemd-coredump.uid;
  assertions =
    let
      enabled = lib.filterAttrs (_: user: user.enable) config.users.users;
      lacking =
        lib.attrNames (lib.filterAttrs (_: user: user.uid == null) enabled)
        ++ lib.attrNames (lib.filterAttrs (_: group: group.gid == null) config.users.groups);
    in
    [
      {
        assertion = lacking == [ ];
        message = "These users and groups need a fixed id: ${toString lacking}";
      }
    ];
  security.sudo.enable = false;
  systemd.services."getty@".enable = false;
  systemd.services."serial-getty@".enable = false;
  systemd.services.emergency = restart;
  boot.initrd.systemd.services.emergency = restart;

  # Creating /usr/bin on the read-only /usr would stop the boot.
  environment.usrbinenv = null;
  fileSystems."/" = {
    fsType = "tmpfs";
    options = [ "mode=0755" ];
  };

  boot.loader.grub.enable = false;
  boot.kernelParams = [
    "console=tty0"
    "console=ttyS0"
    "panic=10"
    # With `/` on a tmpfs the machine id, and with it the journal's directory,
    # would be new on every boot.
    "systemd.machine_id=firmware"
  ];
  boot.initrd.availableKernelModules = [
    # Disks and controllers of servers, and the bus of a stick.
    "ahci"
    "ata_piix"
    "hpsa"
    "hv_storvsc"
    "megaraid_sas"
    "mpi3mr"
    "mpt3sas"
    "nvme"
    "sd_mod"
    "smartpqi"
    "uas"
    "usb_storage"
    "usbhid"
    "virtio_blk"
    "virtio_pci"
    "virtio_scsi"
    "vmw_pvscsi"
    "xen_blkfront"
    "xhci_pci"
  ];
  # Everything the helper needs, too: what is missing here cannot be loaded
  # later.
  boot.kernelModules = [
    "br_netfilter"
    # Replicated volumes: ext4 on a loop device on a file of FUSE.
    "ext4"
    "fuse"
    "loop"
    "nf_conntrack"
    "nf_tables"
    "nft_chain_nat"
    "nft_ct"
    "nft_fib_inet"
    "nft_masq"
    "nft_nat"
    "nft_numgen"
    "nft_reject_inet"
    # To read and write the ESP.
    "nls_cp437"
    "nls_iso8859-1"
    "overlay"
    "tun"
    "veth"
    "vfat"
    "wireguard"
  ];
  hardware.firmware = [ nicFirmware ];

  # From here on no kernel module can be loaded, not even by root.
  systemd.services.lock-kernel-modules = {
    wantedBy = [ "multi-user.target" ];
    wants = [ "systemd-udev-settle.service" ];
    after = [
      "systemd-modules-load.service"
      "systemd-udev-settle.service"
      "firewall.service"
      "containerd.service"
    ];
    unitConfig.ConditionPathIsReadWrite = "/proc/sys/kernel";
    serviceConfig = {
      Type = "oneshot";
      RemainAfterExit = true;
      ExecStart = "${pkgs.systemd}/lib/systemd/systemd-sysctl ${pkgs.writeText "lock-kernel-modules.conf" "kernel.modules_disabled = 1\n"}";
    };
  };

  networking = {
    hostName = "";
    useNetworkd = true;
    useDHCP = false;
    firewall.enable = false;
  };
  # Not `networking.nftables`: that module's unit runs bash scripts.
  systemd.services.firewall = {
    wantedBy = [ "sysinit.target" ];
    before = [
      "network-pre.target"
      "sysinit.target"
      "shutdown.target"
    ];
    wants = [ "network-pre.target" ];
    after = [ "systemd-modules-load.service" ];
    conflicts = [ "shutdown.target" ];
    unitConfig = {
      DefaultDependencies = false;
      # Rather no server than an open one.
      FailureAction = "reboot";
    };
    serviceConfig = {
      Type = "oneshot";
      RemainAfterExit = true;
      ExecStart = "${pkgs.nftables}/bin/nft -f ${./firewall.nft}";
    };
  };
  systemd.network = {
    networks."10-wired" = {
      matchConfig = {
        Type = "ether";
        Kind = "!*";
      };
      networkConfig = {
        DHCP = "yes";
        IPv6AcceptRA = true;
      };
      # The name comes from the seed (D19.6).
      dhcpV4Config.UseHostname = false;
      dhcpV6Config.UseHostname = false;
    };
    # A server without a cable still starts.
    wait-online.anyInterface = true;
    wait-online.timeout = 60;
  };
  services.resolved = {
    enable = true;
    # No listener: programs ask through nss-resolve.
    settings.Resolve = {
      DNSStubListener = "no";
      LLMNR = "no";
      MulticastDNS = "no";
    };
  };

  # Not `virtualisation.containerd`: that module needs iptables.
  systemd.services.containerd = {
    wantedBy = [ "multi-user.target" ];
    after = [ "local-fs.target" ];
    path = [ pkgs.runc ];
    serviceConfig = {
      Type = "notify";
      ExecStart = "${pkgs.containerd}/bin/containerd --config ${containerdConfig}";
      Delegate = true;
      KillMode = "process";
      OOMScoreAdjust = -999;
      Restart = "always";
      LimitNOFILE = "infinity";
      StateDirectory = "containerd";
      RuntimeDirectory = "containerd";
      RuntimeDirectoryPreserve = true;
    };
  };
}
