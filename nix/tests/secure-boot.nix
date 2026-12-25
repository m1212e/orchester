# A signed image turns Secure Boot on by itself, and the TPM opens `/var` for
# nothing else (orchester.md D19.9).
{ modules, ... }:
{
  name = "secure-boot";

  nodes.machine = {
    imports = modules ++ [ ../testing.nix ];
    # `sign.nix` signs this image, as for a release.
    disabledModules = [ ./keys/policy.nix ];
    virtualisation = {
      diskImage = null;
      tpm.enable = true;
      qemu.options = [
        ''-drive if=none,id=disk,format=raw,file="$DISK"''
        "-device virtio-blk-pci,drive=disk,serial=disk"
      ];
    };
  };

  testScript =
    { nodes, ... }:
    let
      inherit (nodes.machine.nixpkgs) pkgs;
      inherit (nodes.machine) boot system;
      systemd = nodes.machine.systemd.package;
      sign = pkgs.callPackage ../sign.nix {
        config = nodes.machine;
        system-parts = pkgs.callPackage ../os/parts.nix { config = nodes.machine; };
      };
    in
    ''
      import json
      import os
      import subprocess
      import tempfile

      work = tempfile.mkdtemp()
      disk = f"{work}/disk.raw"
      os.environ["DISK"] = disk

      def run(*command):
        return subprocess.run(command, check=True, stdout=subprocess.PIPE, text=True).stdout

      image = run("${sign}/bin/orchester-os-sign", "--keys", "${./keys}", "--out", f"{work}/signed").strip()
      run("cp", "--sparse=always", image, disk)
      run("truncate", "--size=8G", disk)

      table = json.loads(run("${pkgs.util-linux}/bin/sfdisk", "--json", disk))["partitiontable"]
      esp = next(p["start"] * 512 for p in table["partitions"] if p.get("name") == "esp")

      def mtools(program, *args):
        run(f"${pkgs.mtools}/bin/{program}", "-i", f"{disk}@@{esp}", *args)

      loaders = ("::/EFI/BOOT/BOOTX64.EFI", "::/EFI/systemd/systemd-bootx64.efi")
      uki = "::/EFI/Linux/${system.boot.loader.ukiFile}"

      def secure_boot():
        name = "SecureBoot-8be4df61-93ca-11d2-aa0d-00e098032b8c"
        return machine.succeed(f"od -An -t u1 -j4 -N1 /sys/firmware/efi/efivars/{name}").strip() == "1"

      with subtest("firmware in setup mode enrols the keys and starts the image"):
        machine.start(allow_reboot=True)
        machine.wait_for_unit("multi-user.target")
        assert secure_boot()
        assert machine.succeed("findmnt -no SOURCE /var").strip() == "/dev/mapper/state"
        header = machine.succeed("head -c 16384 /dev/disk/by-partlabel/state | tr -d '\\0'")
        assert '"tpm2-pcrs":[7]' in header, header
        machine.succeed("touch /var/lib/marker")
        machine.shutdown()

      with subtest("a loader somebody else signed starts, and `/var` stays closed"):
        run(
          "${systemd}/lib/systemd/systemd-sbsign", "sign",
          "--private-key=${./keys/second.key}", "--certificate=${./keys/second.pem}",
          f"--output={work}/second.efi", "${systemd}/lib/systemd/boot/efi/systemd-bootx64.efi",
        )
        for loader in loaders:
          mtools("mcopy", "-o", f"{work}/second.efi", loader)
        machine.start()
        machine.wait_for_console_text("The disk's key could not be had")
        machine.crash()

      with subtest("the image's own loader opens it again"):
        run(
          "${systemd}/lib/systemd/systemd-sbsign", "sign",
          "--private-key=${./keys/db.key}", "--certificate=${./keys/db.pem}",
          f"--output={work}/own.efi", "${systemd}/lib/systemd/boot/efi/systemd-bootx64.efi",
        )
        for loader in loaders:
          mtools("mcopy", "-o", f"{work}/own.efi", loader)
        machine.start()
        machine.wait_for_unit("multi-user.target")
        machine.succeed("test -e /var/lib/marker")
        machine.shutdown()

      with subtest("a system with another command line does not start"):
        run(
          "${pkgs.systemdUkify}/lib/systemd/ukify", "build", "--config=${boot.uki.configFile}",
          "--cmdline=init=${system.build.toplevel}/init ${toString boot.kernelParams} "
          + f"usrhash={open(f'{work}/signed/parts/roothash').read().strip()} changed",
          "--pcr-private-key=${./keys/pcr.key}", "--pcr-public-key=${./keys/pcr.pub}",
          "--phases=enter-initrd:leave-initrd", "--tools=${systemd}/lib/systemd",
          f"--output={work}/changed.efi",
        )
        mtools("mcopy", "-o", f"{work}/changed.efi", uki)
        machine.start()
        machine.wait_for_console_text("(Security Violation|Access Denied|Security violation|Access denied)")
        machine.crash()

      with subtest("without Secure Boot it starts, and `/var` stays closed"):
        mtools("mcopy", "-o", f"{work}/signed/parts/uki.efi", uki)
        # Firmware as new again, now without keys to enrol.
        os.remove(machine.state_dir / "machine-efi-vars.fd")
        mtools("mdeltree", "::/loader/keys")
        machine.start()
        machine.wait_for_console_text("The disk's key could not be had")
        machine.crash()
    '';
}
