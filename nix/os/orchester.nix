# orchester on the node: the daemon as a user of its own and the helper as
# root (orchester.md §16, D19.2).
{
  config,
  pkgs,
  orchester,
  ...
}:
let
  user = "orchester";
  uid = 900;
  home = "/var/lib/orchester";
  # What an image was written for; the setup puts it there (D19.6).
  seed = "${home}/seed.toml";

  # Shared by the daemon and by what runs before it as the same user.
  environment = {
    HOME = home;
    ORCHESTER_DATA_DIR = "${home}/data";
    ORCHESTER_MANAGED = "true";
    RUST_LOG = "info";
  };
  unprivileged = {
    User = user;
    Group = user;
    StateDirectory = "orchester";
    StateDirectoryMode = "0700";
    CapabilityBoundingSet = "";
    LockPersonality = true;
    NoNewPrivileges = true;
    PrivateTmp = true;
    ProtectControlGroups = true;
    ProtectHome = true;
    ProtectKernelModules = true;
    ProtectKernelTunables = true;
    ProtectSystem = "strict";
    RestrictSUIDSGID = true;
  };
in
{
  users.users.${user} = {
    inherit uid home;
    isSystemUser = true;
    group = user;
  };
  users.groups.${user}.gid = uid;

  environment.etc."orchester/helper.toml".source = (pkgs.formats.toml { }).generate "helper.toml" {
    inherit user uid;
    ip = "${pkgs.iproute2}/bin/ip";
    nft = "${pkgs.nftables}/bin/nft";
    journalctl = "${config.systemd.package}/bin/journalctl";
    mkfs_ext4 = "${pkgs.e2fsprogs}/bin/mkfs.ext4";
    resize2fs = "${pkgs.e2fsprogs}/bin/resize2fs";
  };

  # Not `StateDirectory` of the daemon alone: the node is set up in there
  # before the daemon starts for the first time.
  systemd.tmpfiles.rules = [ "d ${home} 0700 ${user} ${user}" ];

  systemd.services.orchester-helper = {
    description = "Orchester privileged helper";
    wantedBy = [ "multi-user.target" ];
    wants = [ "network-online.target" ];
    requires = [ "firewall.service" ];
    after = [
      "containerd.service"
      "firewall.service"
      "network-online.target"
    ];
    environment.RUST_LOG = "info";
    serviceConfig = {
      ExecStart = "${orchester}/bin/orchester helper";
      # The processes that serve replicated volumes go on without it.
      KillMode = "process";
      Restart = "always";
      RestartSec = 2;
    };
  };

  # Waits until an admin approved this machine, and joins (D19.5).
  systemd.services.orchester-enroll = {
    description = "Orchester enrolment";
    wants = [ "network-online.target" ];
    after = [ "network-online.target" ];
    unitConfig.ConditionPathExists = seed;
    inherit environment;
    serviceConfig = unprivileged // {
      Type = "oneshot";
      ExecStart = "${orchester}/bin/orchester os enroll --seed ${seed}";
      Restart = "on-failure";
      # `direct`: the daemon keeps waiting for the next attempt instead of
      # failing with this one.
      RestartMode = "direct";
      RestartSec = 30;
      TimeoutStartSec = "infinity";
    };
  };

  systemd.services.orchester = {
    description = "Orchester daemon";
    wantedBy = [ "multi-user.target" ];
    wants = [
      "network-online.target"
      "orchester-helper.service"
    ];
    # Without a seed the enrolment is skipped, which counts as success.
    requires = [ "orchester-enroll.service" ];
    after = [
      "network-online.target"
      "orchester-enroll.service"
      "orchester-helper.service"
    ];
    # A machine that is in no cluster yet has nothing to run.
    unitConfig.ConditionPathExists = "${home}/data/data.db";
    inherit environment;
    serviceConfig = unprivileged // {
      ExecStart = "${orchester}/bin/orchester daemon";
      Restart = "on-failure";
      RestartSec = 2;
    };
  };

  # A new version may stay once the node works again; else the machine
  # restarts, and after three tries it is back on the version before (D19.7).
  # Later starts never wait for this: an unreachable cluster is no reason to
  # restart.
  systemd.services.orchester-healthy = {
    description = "Check of a new version of the system";
    requiredBy = [ "boot-complete.target" ];
    before = [ "boot-complete.target" ];
    after = [
      "containerd.service"
      "orchester.service"
      "orchester-helper.service"
    ];
    unitConfig = {
      ConditionPathExists = "/sys/firmware/efi/efivars/LoaderBootCountPath-4a67b082-0a4c-41cf-b6c7-440b29bb8c4f";
      FailureAction = "reboot";
    };
    inherit environment;
    serviceConfig = unprivileged // {
      Type = "oneshot";
      RemainAfterExit = true;
      ExecStart = "${orchester}/bin/orchester os healthy";
      # Longer than it waits itself.
      TimeoutStartSec = "12min";
    };
  };

  # The daemon has no login session, so logind asks polkit whether it may
  # suspend the machine (§19).
  security.polkit = {
    enable = true;
    extraConfig = ''
      polkit.addRule(function (action, subject) {
        const allowed = [
          "org.freedesktop.login1.suspend",
          "org.freedesktop.login1.suspend-multiple-sessions",
          "org.freedesktop.login1.hibernate",
          "org.freedesktop.login1.hibernate-multiple-sessions",
          "org.freedesktop.login1.inhibit-block-sleep",
          "org.freedesktop.login1.inhibit-delay-sleep",
        ];
        if (subject.user === "${user}" && allowed.indexOf(action.id) >= 0) {
          return polkit.Result.YES;
        }
      });
    '';
  };
}
