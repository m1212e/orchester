# The image boots without a failed unit, its system is read-only, and nothing
# listens that should not (orchester.md D19.1).
{ modules, os }:
{
  name = "boot";

  nodes.machine.imports = modules ++ [ ../testing.nix ];

  testScript =
    { nodes, ... }:
    ''
      import os
      import subprocess
      import tempfile

      closure = open("${
        nodes.machine.nixpkgs.pkgs.closureInfo { rootPaths = [ os.config.system.build.toplevel ]; }
      }/store-paths").read().splitlines()
      forbidden = [p for p in closure if any(n in p for n in ("bash", "perl", "python", "openssh"))]
      assert not forbidden, f"the system brings {forbidden}"

      disk = tempfile.NamedTemporaryFile()
      subprocess.run([
        "${nodes.machine.virtualisation.qemu.package}/bin/qemu-img", "create", "-f", "qcow2",
        "-b", "${nodes.machine.system.build.image}/${nodes.machine.image.filePath}", "-F", "raw", disk.name,
        # Room for the second slot and `state`.
        "8G",
      ], check=True)
      os.environ["NIX_DISK_IMAGE"] = disk.name

      machine.wait_for_unit("multi-user.target")

      with subtest("no unit failed"):
        failed = machine.succeed("systemctl --failed --no-legend --plain").strip()
        assert failed == "", failed

      with subtest("the system is a verity device and read-only"):
        assert "verity" in machine.succeed("dmsetup table usr")
        assert machine.succeed("findmnt -no SOURCE /usr").strip() == "/dev/mapper/usr"
        machine.fail("touch /nix/store/x")
        machine.fail("touch /usr/x")
        machine.succeed(". /etc/os-release && test \"$IMAGE_VERSION\" = ${os.config.system.image.version}")

      with subtest("`/var` is the disk's state partition"):
        assert machine.succeed("findmnt -no SOURCE,FSTYPE /var").split() == ["/dev/mapper/state", "ext4"]

      with subtest("containerd answers"):
        machine.succeed("test -S /run/containerd/containerd.sock")
        machine.succeed("ctr version")

      with subtest("no TCP port is open"):
        listening = machine.succeed("cat /proc/net/tcp /proc/net/tcp6")
        # State 0A is LISTEN.
        ports = [l for l in listening.splitlines() if len(l.split()) > 3 and l.split()[3] == "0A"]
        assert not ports, ports

      with subtest("the firewall drops what it does not know"):
        rules = machine.succeed("nft list table inet orchester-os")
        assert "policy drop" in rules, rules

      with subtest("no kernel module can be loaded any more"):
        assert machine.succeed("cat /proc/sys/kernel/modules_disabled").strip() == "1"
        machine.succeed("test -d /sys/module/wireguard")
    '';
}
