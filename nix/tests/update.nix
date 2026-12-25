# A node updates to the next version and keeps its data; a version that does
# not work is left again after three starts (orchester.md D19.7).
{ modules, ... }:
let
  system = version: [
    ../testing.nix
    ({ lib, ... }: { system.image.version = lib.mkForce version; })
  ];
in
{
  name = "update";

  nodes = {
    machine =
      { pkgs, ... }:
      {
        imports = modules ++ system "1.0.0";
        environment.etc."test/root-key".source =
          pkgs.runCommand "root-key" { nativeBuildInputs = [ pkgs.openssh ]; }
            ''
              mkdir $out
              ssh-keygen -q -t ed25519 -N "" -C test -f $out/id
            '';
        virtualisation.qemu.options = [
          ''-drive if=none,id=releases,format=raw,readonly=on,file="$RELEASES"''
          "-device virtio-blk-pci,drive=releases,serial=releases"
        ];
      };

    # Never started; the releases are made of them.
    second.imports = modules ++ system "2.0.0";
    broken =
      { lib, orchester, ... }:
      {
        imports = modules ++ system "3.0.0";
        systemd.services.orchester.serviceConfig.ExecStart =
          lib.mkForce "${orchester}/bin/orchester no-such-command";
        # Ten minutes would make a slow test.
        systemd.services.orchester-healthy.serviceConfig.ExecStart =
          lib.mkForce "${orchester}/bin/orchester os healthy --within 20s";
        # The test driver gets a shell only once a version that works is back.
        systemd.services.backdoor.enable = false;
      };
  };

  testScript =
    { nodes, ... }:
    let
      inherit (nodes.machine.nixpkgs) pkgs;
      orchester = pkgs.callPackage ../orchester.nix { };
      release = config: pkgs.callPackage ../os/parts.nix { inherit config; };
      # A disk with a directory for each release.
      releases =
        pkgs.runCommand "releases.img"
          {
            nativeBuildInputs = [
              orchester
              pkgs.e2fsprogs
            ];
          }
          ''
            install -m 600 ${./keys/release} key
            add() {
              mkdir -p disk/$1
              cp $2/* disk/$1/
              # No node installs from the disk image here, so any file will do.
              HOME=$PWD orchester os sign-release --key key --version $1 \
                --parts disk/$1 --image disk/$1/uki.efi --out disk/$1/os-manifest
            }
            add 2.0.0 ${release nodes.second}
            add 3.0.0 ${release nodes.broken}
            mke2fs -q -t ext4 -d disk $out 2G
          '';
    in
    ''
      import os
      import subprocess
      import tempfile

      disk = tempfile.NamedTemporaryFile()
      subprocess.run([
        "${nodes.machine.virtualisation.qemu.package}/bin/qemu-img", "create", "-f", "qcow2",
        "-b", "${nodes.machine.system.build.image}/${nodes.machine.image.filePath}", "-F", "raw", disk.name,
        "8G",
      ], check=True)
      os.environ.update(NIX_DISK_IMAGE=disk.name, RELEASES="${releases}")

      def orchester(args):
        return (
          "setpriv --reuid orchester --regid orchester --init-groups "
          "env HOME=/var/lib/orchester ORCHESTER_DATA_DIR=/var/lib/orchester/data ORCHESTER_MANAGED=true "
          f"orchester {args}"
        )

      def update(version):
        machine.succeed("mkdir -p /run/releases")
        machine.succeed("mount -o ro /dev/disk/by-id/virtio-releases /run/releases")
        dir = f"/run/releases/{version}"
        return orchester(f"os update --local --manifest {dir}/os-manifest --dir {dir}")

      def restart_with(command):
        # In the background: the restart must not cut off output the driver waits for.
        machine.succeed(f"{command} > /dev/console 2>&1 &")
        wait_for_shell()

      def running():
        return machine.succeed(". /etc/os-release && echo $IMAGE_VERSION").strip()

      def wait_for_shell():
        machine.connected = False
        # A start without KVM takes minutes, and there may be four of them.
        for _ in range(6):
          try:
            machine.connect()
            return
          except RuntimeError as error:
            machine.log(f"still no shell: {error}")
        raise Exception("the machine did not come back")

      machine.start(allow_reboot=True)

      with subtest("version 1 is a node of a cluster"):
        machine.wait_for_unit("multi-user.target")
        assert running() == "1.0.0"
        machine.succeed(orchester("init --pubkey /etc/test/root-key/id.pub"))
        machine.succeed("systemctl start orchester.service")
        machine.wait_until_succeeds(orchester("nodes --local"), timeout=120)
        node = machine.succeed(orchester("id"))

      with subtest("it updates to version 2 and keeps its data"):
        restart_with(update("2.0.0"))
        assert running() == "2.0.0"
        machine.wait_for_unit("boot-complete.target")
        machine.wait_for_unit("systemd-bless-boot.service")
        assert machine.succeed(orchester("id")) == node
        machine.wait_until_succeeds(orchester("nodes --local"), timeout=120)
        # Without a counter in its name the loader keeps this version.
        assert "orchester-os_2.0.0.efi" in machine.succeed("ls /boot/EFI/Linux").split()

      with subtest("an older version is refused"):
        error = machine.fail(update("2.0.0") + " 2>&1")
        assert "is not newer than 2.0.0" in error, error
        machine.succeed("umount /run/releases")

      with subtest("version 3 does not work, so version 2 comes back"):
        restart_with(update("3.0.0"))
        assert running() == "2.0.0"
        machine.wait_until_succeeds(orchester("nodes --local"), timeout=120)
        assert machine.succeed(orchester("id")) == node
        ukis = machine.succeed("ls /boot/EFI/Linux").split()
        assert ukis == ["orchester-os_2.0.0.efi", "orchester-os_3.0.0+0-3.efi"], ukis
    '';
}
