# Looking after a node nobody can log in to: its journal, and giving it up
# (orchester.md D19.10).
{ modules, ... }:
let
  node = {
    imports = modules ++ [ ../testing.nix ];
  };
in
{
  name = "reset";

  nodes = {
    a = node;
    b = {
      imports = [ node ];
      virtualisation.tpm.enable = true;
    };
    router =
      { pkgs, ... }:
      {
        environment.systemPackages = [ pkgs.openssh ];
        networking.firewall.enable = false;
        # The nodes ask for an address, as they do in a real network.
        services.dnsmasq = {
          enable = true;
          settings = {
            port = 0;
            interface = "eth1";
            dhcp-range = "192.168.1.100,192.168.1.150,12h";
            # No way out here, that is on the other interface.
            dhcp-option = "3";
          };
        };
      };
  };

  testScript =
    { nodes, ... }:
    ''
      import os
      import re
      import subprocess
      import tempfile

      servers = [a, b]
      home = "/var/lib/orchester"
      qemu_img = "${nodes.a.virtualisation.qemu.package}/bin/qemu-img"

      def orchester(args):
        return (
          "setpriv --reuid orchester --regid orchester --init-groups "
          f"env HOME={home} ORCHESTER_DATA_DIR={home}/data ORCHESTER_MANAGED=true "
          f"orchester --cluster-file {home}/cluster.toml --identity {home}/root-key {args}"
        )

      def put(server, path, content):
        server.succeed(f"cat > {path} <<'END'\n{content}\nEND", f"chown orchester: {path}")

      router.start()
      disks = []
      for server in servers:
        disk = tempfile.NamedTemporaryFile()
        disks.append(disk)
        subprocess.run([
          qemu_img, "create", "-f", "qcow2",
          "-b", "${nodes.a.system.build.image}/${nodes.a.image.filePath}", "-F", "raw", disk.name,
          "8G",
        ], check=True)
        os.environ["NIX_DISK_IMAGE"] = disk.name
        server.start()
      del os.environ["NIX_DISK_IMAGE"]

      with subtest("two nodes"):
        router.succeed("ssh-keygen -q -t ed25519 -N ''' -C test -f /root/key")
        addresses = []
        for server in servers:
          server.wait_for_unit("multi-user.target")
          show = "ip -4 -o addr show | grep -o '192\\.168\\.1\\.[0-9]*/' | head -1 | tr -d /"
          server.wait_until_succeeds(f"test -n \"$({show})\"")
          addresses.append(server.succeed(show).strip())
        put(a, f"{home}/root-key", router.succeed("cat /root/key").strip())
        put(a, f"{home}/root-key.pub", router.succeed("cat /root/key.pub").strip())
        a.succeed(f"chmod 600 {home}/root-key")
        info = a.succeed(orchester(f"init --pubkey {home}/root-key.pub"))
        cluster_id, first = (
          re.findall(rf'^{key}=(.+)$', info, re.M)[0] for key in ("cluster_id", "node_id")
        )
        put(a, f"{home}/cluster.toml", f"""
          cluster_id = "{cluster_id}"
          [[nodes]]
          node_id = "{first}"
          host = "127.0.0.1"
          iroh_port = 11204
        """)
        a.succeed("systemctl start orchester.service")
        a.wait_until_succeeds(orchester("nodes --local"), timeout=120)
        second = re.findall(r"^node_id=(.+)$", b.succeed(orchester("id")), re.M)[0]
        token = a.succeed(orchester(f"token generate --node {second}")).strip().splitlines()[0]
        put(b, f"{home}/token", token)
        b.succeed(orchester(f"join --token-file {home}/token --peer {first}@{addresses[0]}:11204"))
        b.succeed("systemctl start orchester.service")
        a.wait_until_succeeds(f"test $({orchester('nodes --local')} | grep -c alive) = 2", timeout=300)

      with subtest("`node journal` shows the daemon's log"):
        journal = a.wait_until_succeeds(orchester(f"node journal {second} --unit orchester"), timeout=60)
        assert second in journal, journal
        assert len(journal.splitlines()) <= 200
        kernel = a.succeed(orchester(f"node journal {second} --unit kernel --lines 5"))
        assert len(kernel.splitlines()) == 5, kernel
        a.fail(orchester(f"node journal {second} --unit dbus"))

      with subtest("`node reset` removes the node and destroys its data"):
        state = b.succeed("lsblk -nbro NAME,PARTLABEL | grep ' state$'").split()[0]
        start, size = (
          int(b.succeed(f"cat /sys/class/block/{state}/{what}")) * 512 for what in ("start", "size")
        )
        found = b.succeed(f"blkid -p -o value -s TYPE /dev/{state}").strip()
        assert found == "crypto_LUKS", found
        a.wait_until_succeeds(orchester(f"node reset {second} --local --yes"), timeout=300)
        b.wait_for_shutdown()
        table = a.succeed(orchester("nodes --local"))
        assert second not in table, table
        with tempfile.NamedTemporaryFile() as raw:
          subprocess.run([qemu_img, "convert", "-O", "raw", disks[1].name, raw.name], check=True)
          probed = subprocess.run([
            "${nodes.router.nixpkgs.pkgs.util-linux}/bin/blkid", "-p",
            "-O", str(start), "-S", str(size), raw.name,
          ], capture_output=True, text=True)
        assert probed.returncode == 2, probed
    '';
}
