# A stick with a seed installs a server, which joins once it was approved
# (orchester.md D19.6).
{ modules, ... }:
{
  name = "install";

  # The cluster: one node, which is also the admin's machine.
  nodes.member =
    { orchester, ... }:
    {
      imports = builtins.filter (module: module != ../os/system.nix && module != ../os/state.nix) modules;
      # Runs no containers.
      systemd.services.orchester-helper.enable = false;
      networking.firewall.enable = false;
      environment.systemPackages = [ orchester ];
    };

  # A server with a TPM, two disks and the stick.
  nodes.machine = { nodes, ... }: {
    imports = modules ++ [ ../testing.nix ];
    # The image asks for an address with DHCP, and the test's network has
    # nobody who answers.
    systemd.network.networks."05-test" = {
      matchConfig.Name = "eth1";
      address = [ "${nodes.machine.networking.primaryIPAddress}/24" ];
    };
    virtualisation = {
      diskImage = null;
      tpm.enable = true;
      qemu.options = [
        "-device qemu-xhci,id=xhci"
        ''-drive if=none,id=stick,format=raw,file="$STICK"''
        "-device usb-storage,bus=xhci.0,drive=stick,removable=on"
        ''-drive if=none,id=data,format=raw,file="$DATA"''
        "-device virtio-blk-pci,drive=data,serial=data"
        ''-drive if=none,id=internal,format=raw,file="$INTERNAL"''
        "-device virtio-blk-pci,drive=internal,serial=internal"
      ];
    };
  };

  testScript =
    { nodes, ... }:
    let
      inherit (nodes.member.nixpkgs) pkgs;
    in
    ''
      import hashlib
      import json
      import os
      import re
      import subprocess
      import tempfile

      work = tempfile.mkdtemp()
      stick, data, internal = (f"{work}/{name}.raw" for name in ("stick", "data", "internal"))

      def run(*command):
        return subprocess.run(command, check=True, capture_output=True, text=True).stdout

      def digest(path):
        with open(path, "rb") as file:
          return hashlib.file_digest(file, "sha256").hexdigest()

      # One disk is empty, the other one holds somebody's file system.
      for path in (data, internal):
        run("truncate", "--size=8G", path)
      run("${pkgs.e2fsprogs}/bin/mkfs.ext4", "-q", "-L", "precious", data)
      precious = digest(data)

      member.start()
      member.wait_for_unit("multi-user.target")

      def orchester(args):
        return (
          "setpriv --reuid orchester --regid orchester --init-groups "
          "env HOME=/var/lib/orchester ORCHESTER_DATA_DIR=/var/lib/orchester/data ORCHESTER_MANAGED=true "
          f"orchester --cluster-file /var/lib/orchester/cluster.toml --identity /var/lib/orchester/root-key {args}"
        )

      with subtest("a cluster of one node"):
        member.succeed(
          "${pkgs.openssh}/bin/ssh-keygen -q -t ed25519 -N ''' -C test -f /var/lib/orchester/root-key",
          "chown orchester: /var/lib/orchester/root-key*",
        )
        info = member.succeed(orchester("init --pubkey /var/lib/orchester/root-key.pub"))
        cluster_id, node_id = (
          re.findall(rf'^{key}=(.+)$', info, re.M)[0] for key in ("cluster_id", "node_id")
        )
        member.succeed(
          f"echo 'cluster_id = \"{cluster_id}\"' > /var/lib/orchester/cluster.toml",
          "chown orchester: /var/lib/orchester/cluster.toml",
          "systemctl start orchester.service",
        )
        member.wait_until_succeeds(orchester("nodes --local"), timeout=120)

      with subtest("a stick for web1"):
        member.succeed(orchester(
          "image write --name web1 --seed-only --out /var/lib/orchester/seed.toml "
          f"--peer {node_id}@${nodes.member.networking.primaryIPAddress}:11204 --require-tpm"
        ))
        with open(f"{work}/seed.toml", "w") as file:
          file.write(member.succeed("cat /var/lib/orchester/seed.toml"))
        run("cp", "--sparse=always", "${nodes.machine.system.build.image}/${nodes.machine.image.filePath}", stick)
        os.chmod(stick, 0o600)
        table = json.loads(run("${pkgs.util-linux}/bin/sfdisk", "--json", stick))["partitiontable"]
        part = next(p for p in table["partitions"] if p.get("name") == "seed")
        seed_start, seed_size = part["start"] * 512, part["size"] * 512
        # As `image write` does without --seed-only: a new file system.
        run("${pkgs.dosfstools}/bin/mkfs.fat", "-C", f"{work}/seed.img", str(seed_size // 1024))
        run("${pkgs.mtools}/bin/mcopy", "-i", f"{work}/seed.img", f"{work}/seed.toml", "::seed.toml")
        run("dd", f"if={work}/seed.img", f"of={stick}", "bs=1M", "conv=notrunc", "oflag=seek_bytes", f"seek={seed_start}")

        def seed_partition():
          with open(stick, "rb") as file:
            file.seek(seed_start)
            return file.read(seed_size)

        assert any(seed_partition())

      os.environ.update(STICK=stick, DATA=data, INTERNAL=internal)
      machine.start(allow_reboot=True)

      with subtest("the server installs itself and starts from its disk"):
        machine.wait_for_console_text("Installing orchester-os to")
        machine.wait_for_console_text("Restarting from")
        # Not multi-user.target: that waits until the node may join.
        machine.wait_for_unit("containerd.service")
        disk = machine.succeed("basename $(readlink /dev/disk/by-id/virtio-internal)").strip()
        slaves = machine.succeed("lsblk --inverse --noheadings --raw --output NAME /dev/mapper/usr").split()
        assert disk in slaves and not any(name.startswith("sd") for name in slaves), slaves
        assert machine.succeed("cat /proc/sys/kernel/hostname").strip() == "web1"

      with subtest("nothing is left on the stick"):
        assert not any(seed_partition()), "the seed is still on the stick"

      with subtest("`/var` is encrypted with the TPM"):
        assert machine.succeed("findmnt -no SOURCE /var").strip() == "/dev/mapper/state"
        header = machine.succeed("head -c 16384 /dev/disk/by-partlabel/state | tr -d '\\0'")
        assert "systemd-tpm2" in header, header
        machine.fail("test -e /run/orchester-os/empty-key")

      with subtest("it joins once it was approved"):
        member.wait_until_succeeds(orchester("node pending --local") + " | grep web1", timeout=180)
        machine.fail("systemctl is-active orchester.service")
        member.succeed(orchester("node approve --local web1"))
        machine.wait_for_unit("orchester.service")
        member.wait_until_succeeds(orchester("nodes --local") + " | grep web1", timeout=180)
        machine.fail("test -e /var/lib/orchester/seed.toml")

      with subtest("the stick stays in, and the server still starts from its disk"):
        machine.succeed("touch /var/lib/marker && sync")
        # In the background: the restart must not cut off output the driver waits for.
        machine.succeed("systemctl reboot > /dev/console 2>&1 &")
        machine.connected = False
        machine.wait_for_unit("orchester.service")
        machine.succeed("test -e /var/lib/marker")
        assert machine.succeed("cat /proc/sys/kernel/hostname").strip() == "web1"

      with subtest("the other disk is untouched"):
        machine.shutdown()
        assert digest(data) == precious
    '';
}
