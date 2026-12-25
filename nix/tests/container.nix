# A node of the image runs a container from a registry (orchester.md D19.2).
{ modules, ... }:
{
  name = "container";

  nodes.registry =
    { pkgs, ... }:
    let
      testImage = pkgs.dockerTools.buildImage {
        name = "orchester-test";
        tag = "1";
        copyToRoot = pkgs.pkgsStatic.busybox;
        config.Cmd = [
          "/bin/busybox"
          "httpd"
          "-f"
          "-p"
          "8080"
        ];
      };
    in
    {
      services.dockerRegistry = {
        enable = true;
        listenAddress = "0.0.0.0";
        openFirewall = true;
      };
      systemd.services.push-test-image = {
        wantedBy = [ "multi-user.target" ];
        after = [ "docker-registry.service" ];
        serviceConfig = {
          Type = "oneshot";
          RemainAfterExit = true;
          Restart = "on-failure";
          RestartSec = 2;
        };
        script = ''
          ${pkgs.skopeo}/bin/skopeo copy --insecure-policy --dest-tls-verify=false \
            docker-archive:${testImage} docker://localhost:5000/orchester-test:1
        '';
      };
    };

  nodes.machine =
    { nodes, pkgs, ... }:
    {
      imports = modules ++ [ ../testing.nix ];
      # The image asks for an address with DHCP, and the test's network has
      # none to give.
      systemd.network.networks."05-test" = {
        matchConfig.Name = "eth1";
        address = [ "${nodes.machine.networking.primaryIPAddress}/24" ];
      };
      environment.etc = {
        "containerd/certs.d/registry:5000/hosts.toml".text = ''
          server = "http://registry:5000"

          [host."http://registry:5000"]
            capabilities = ["pull", "resolve"]
        '';
        "test/root-key".source = pkgs.runCommand "root-key" { nativeBuildInputs = [ pkgs.openssh ]; } ''
          mkdir $out
          ssh-keygen -q -t ed25519 -N "" -C test -f $out/id
        '';
        "test/app/compose.rhai".text = ''
          let web = container(#{
            image: "registry:5000/orchester-test:1",
            ports: [port(#{ container: 8080, host: 80, expose: true })],
          });
        '';
      };
    };

  testScript =
    { nodes, ... }:
    ''
      import os
      import subprocess
      import tempfile

      disk = tempfile.NamedTemporaryFile()
      subprocess.run([
        "${nodes.machine.virtualisation.qemu.package}/bin/qemu-img", "create", "-f", "qcow2",
        "-b", "${nodes.machine.system.build.image}/${nodes.machine.image.filePath}", "-F", "raw", disk.name,
        # Room for the second slot and `state`.
        "8G",
      ], check=True)

      registry.start()
      # Only this machine starts from the disk of the image.
      os.environ["NIX_DISK_IMAGE"] = disk.name
      machine.start()
      del os.environ["NIX_DISK_IMAGE"]

      def orchester(args):
        return (
          "setpriv --reuid orchester --regid orchester --init-groups "
          "env HOME=/var/lib/orchester ORCHESTER_DATA_DIR=/var/lib/orchester/data ORCHESTER_MANAGED=true "
          f"orchester {args}"
        )

      machine.wait_for_unit("multi-user.target")

      with subtest("a machine in no cluster runs no daemon"):
        machine.wait_for_unit("orchester-helper.service")
        machine.fail("systemctl is-active orchester.service")

      with subtest("a node set up with `orchester init` starts"):
        machine.succeed(orchester("init --pubkey /etc/test/root-key/id.pub"))
        machine.succeed("systemctl start orchester.service")
        machine.wait_for_unit("orchester.service")
        machine.wait_until_succeeds(orchester("nodes --local"), timeout=120)

      with subtest("it runs a container"):
        registry.wait_for_unit("push-test-image.service")
        machine.succeed("install -m 600 -o orchester /etc/test/root-key/id /run/root-key")
        # Files in /etc are symlinks, which `deploy` leaves out.
        machine.succeed("cp -rL /etc/test/app /run/app")
        machine.succeed(orchester("--identity /run/root-key deploy --local /run/app"))
        machine.wait_until_succeeds(orchester("ps --local") + " | grep Running", timeout=300)

      with subtest("the container has an address of the overlay"):
        machine.succeed("ip -n $(ip netns list | grep -o 'orchester-[0-9a-f]*') -4 addr show eth0 | grep 'inet 10\\.'")

      with subtest("its port of the node reaches it from outside"):
        address = "${nodes.machine.networking.primaryIPAddress}"
        registry.wait_until_succeeds(f"curl -sf --max-time 5 -o /dev/null http://{address}/bin/busybox", timeout=60)

      with subtest("the daemon misses nothing"):
        journal = machine.succeed("journalctl -u orchester.service -u orchester-helper.service --no-pager")
        assert "is not installed" not in journal, journal
        assert "logind is not reachable" not in journal, journal
        assert "Access denied" not in journal and "authentication required" not in journal, journal
        machine.succeed("systemctl is-active polkit.service")
    '';
}
