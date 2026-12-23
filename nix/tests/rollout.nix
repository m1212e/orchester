# Three nodes find a release and update one after another, while a container
# with two replicas answers throughout (orchester.md D19.8).
{ modules, ... }:
let
  # The first system and the one it updates to differ in the version only, so
  # nothing here may be about one certain node.
  system =
    version:
    { lib, pkgs, ... }:
    {
      imports = modules ++ [ ../testing.nix ];
      system.image.version = lib.mkForce version;
      systemd.services.orchester.environment.ORCHESTER_OS_TRIAL_SECS = "30";
      environment.etc."containerd/certs.d/web:5000/hosts.toml".text = ''
        server = "http://web:5000"

        [host."http://web:5000"]
          capabilities = ["pull", "resolve"]
      '';
      # The web server's log says when each node started which version.
      systemd.services.tell-version = {
        wantedBy = [ "multi-user.target" ];
        serviceConfig.ExecStart = "${pkgs.curl}/bin/curl -sS --retry 100 --retry-delay 2 --retry-all-errors http://web/started/${version}";
      };
    };
  node = system "1.0.0";
in
{
  name = "rollout";

  nodes = {
    a = node;
    b = node;
    c = node;
    # Never started; the release is made of it.
    next = system "2.0.0";

    web =
      { nodes, pkgs, ... }:
      let
        orchester = nodes.a.nixpkgs.pkgs.callPackage ../orchester.nix { };
        parts = nodes.next.nixpkgs.pkgs.callPackage ../os/parts.nix { config = nodes.next; };
        release = pkgs.runCommand "release" { nativeBuildInputs = [ orchester ]; } ''
          mkdir $out
          cp ${parts}/* $out/
          install -m 600 ${./keys/release} key
          HOME=$PWD orchester os sign-release --key key --version 2.0.0 --security \
            --parts $out --image $out/uki.efi --out $out/os-manifest
        '';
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
            "-h"
            "/bin"
          ];
        };
      in
      {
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
        services.nginx = {
          enable = true;
          virtualHosts.default = {
            locations."/release/".alias = "${release}/";
            locations."/started/".return = "200";
          };
        };
        services.dockerRegistry = {
          enable = true;
          listenAddress = "0.0.0.0";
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
        # Notes every moment in which no node answers.
        systemd.services.ask = {
          path = [ pkgs.curl ];
          script = ''
            while true; do
              answered=
              for node in $(cat /run/nodes); do
                if curl -sf --max-time 5 -o /dev/null http://$node:8080/busybox; then
                  answered=1
                  break
                fi
              done
              echo "$(date +%s) ''${answered:-none}" >> /run/answers
              sleep 1
            done
          '';
        };
        environment.systemPackages = [ pkgs.openssh ];
      };
  };

  testScript =
    { nodes, ... }:
    ''
      import os
      import re
      import subprocess
      import tempfile

      servers = [a, b, c]
      home = "/var/lib/orchester"

      def orchester(args):
        return (
          "setpriv --reuid orchester --regid orchester --init-groups "
          f"env HOME={home} ORCHESTER_DATA_DIR={home}/data ORCHESTER_MANAGED=true "
          f"orchester --cluster-file {home}/cluster.toml --identity {home}/root-key {args}"
        )

      def running(server):
        return server.succeed(". /etc/os-release && echo $IMAGE_VERSION").strip()

      def put(server, path, content):
        server.succeed(f"cat > {path} <<'END'\n{content}\nEND", f"chown orchester: {path}")

      def wait_for_shell(server):
        # Four machines without KVM take longer than the driver waits.
        server.connected = False
        for _ in range(6):
          try:
            server.connect()
            return
          except RuntimeError as error:
            server.log(f"still no shell: {error}")
        raise Exception(f"{server.name} did not come up")

      web.start()
      disks = []
      for server in servers:
        disk = tempfile.NamedTemporaryFile()
        disks.append(disk)
        subprocess.run([
          "${nodes.a.virtualisation.qemu.package}/bin/qemu-img", "create", "-f", "qcow2",
          "-b", "${nodes.a.system.build.image}/${nodes.a.image.filePath}", "-F", "raw", disk.name,
          "8G",
        ], check=True)
        os.environ["NIX_DISK_IMAGE"] = disk.name
        server.start(allow_reboot=True)
      del os.environ["NIX_DISK_IMAGE"]

      with subtest("three nodes with version 1"):
        wait_for_shell(web)
        web.wait_for_unit("multi-user.target")
        web.succeed("ssh-keygen -q -t ed25519 -N ''' -C test -f /root/key")
        key = web.succeed("cat /root/key").strip()
        addresses = []
        for server in servers:
          wait_for_shell(server)
          server.wait_for_unit("multi-user.target")
          put(server, f"{home}/root-key", key)
          server.succeed(f"chmod 600 {home}/root-key")
          show = "ip -4 -o addr show | grep -o '192\\.168\\.1\\.[0-9]*/' | head -1 | tr -d /"
          server.wait_until_succeeds(f"test -n \"$({show})\"")
          addresses.append(server.succeed(show).strip())
        put(a, f"{home}/root-key.pub", web.succeed("cat /root/key.pub").strip())
        info = a.succeed(orchester(f"init --pubkey {home}/root-key.pub"))
        cluster_id, node_id = (
          re.findall(rf'^{key}=(.+)$', info, re.M)[0] for key in ("cluster_id", "node_id")
        )
        put(a, f"{home}/cluster.toml", f'cluster_id = "{cluster_id}"')
        a.succeed("systemctl start orchester.service")
        a.wait_until_succeeds(orchester("nodes --local"), timeout=120)
        for server in servers[1:]:
          joining = re.findall(r"^node_id=(.+)$", server.succeed(orchester("id")), re.M)[0]
          token = a.succeed(orchester(f"token generate --node {joining}")).strip().splitlines()[0]
          put(server, f"{home}/token", token)
          server.succeed(orchester(f"join --token-file {home}/token --peer {node_id}@{addresses[0]}:11204"))
          server.succeed("systemctl start orchester.service")
        a.wait_until_succeeds(f"test $({orchester('nodes --local')} | grep -c alive) = 3", timeout=300)

      with subtest("a container with two replicas"):
        web.wait_for_unit("push-test-image.service")
        a.succeed("mkdir -p /run/app")
        put(a, "/run/app/compose.rhai", """
          let web = container(#{
            image: "web:5000/orchester-test:1",
            replicas: 2,
            ports: [port(#{ container: 8080, host: 8080, expose: true })],
          });
        """)
        a.succeed(orchester("deploy --local /run/app"))
        a.wait_until_succeeds(f"test $({orchester('ps --local')} | grep -c Running) = 2", timeout=600)
        web.succeed(f"echo {' '.join(addresses)} > /run/nodes", "systemctl start ask.service")
        web.wait_until_succeeds("tail -1 /run/answers | grep -v none")
        web.succeed("rm /run/answers")

      with subtest("they find the release and take turns"):
        a.succeed(orchester("cluster os-updates --local --soak 0s --source http://web/release"))
        web.wait_until_succeeds(
          "test $(grep -c 'GET /started/2.0.0' /var/log/nginx/access.log) = 3", timeout=3600
        )
        for server in servers:
          wait_for_shell(server)
          server.wait_for_unit("orchester.service")
          assert running(server) == "2.0.0"
          server.wait_until_succeeds("test ! -e /var/lib/orchester/data/os-update/attempt.toml", timeout=600)
        started = re.findall(r"^(\S+) .*GET /started/2.0.0", web.succeed("cat /var/log/nginx/access.log"), re.M)
        assert sorted(started) == sorted(addresses), started

      with subtest("only one node was away at a time"):
        spans = []
        for server in servers:
          journal = server.succeed("journalctl -u orchester.service -o short-unix --no-pager | cat")
          journal = re.sub(r"\x1b\[[0-9;]*m", "", journal)
          times = {
            state: [float(line.split()[0]) for line in journal.splitlines() if re.search(rf'state="?{state}', line)]
            for state in ("downloading", "running")
          }
          spans.append((times["downloading"][0], times["running"][-1]))
        spans.sort()
        for (_, done), (begin, _) in zip(spans, spans[1:]):
          assert done <= begin, spans

      with subtest("the container answered throughout"):
        answers = web.succeed("cat /run/answers").splitlines()
        silent = [line for line in answers if line.endswith("none")]
        assert len(answers) > 100 and not silent, silent

      with subtest("`nodes` shows the versions"):
        table = a.succeed(orchester("nodes --local"))
        assert table.count("2.0.0, no tpm, no secure boot") == 3, table
    '';
}
