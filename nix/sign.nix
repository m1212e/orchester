# Signs a build of the image for a release (orchester.md D19.9). This is a
# program and not a derivation: what a derivation reads ends up in the Nix
# store, where everybody can read it.
#
#   nix run -f nix sign -- --keys <directory> --out <new directory>
#
# The directory with the keys is as `keys.nix` writes it. The result is the
# disk image and `parts`, as `system-parts` has them.
{
  config,
  jq,
  mtools,
  systemdUkify,
  util-linux,
  writeShellApplication,
  writeText,
  system-parts,
}:
let
  systemd = config.systemd.package;
  inherit (config.system.boot.loader) ukiFile;
  # As NixOS writes it for the unsigned one.
  cmdline = "init=${config.system.build.toplevel}/init ${toString config.boot.kernelParams}";
  # systemd-boot enrols the keys if the firmware lets it, and never waits for
  # somebody to choose that. By default it does so in virtual machines only.
  loader = writeText "loader.conf" ''
    timeout 0
    secure-boot-enroll force
    secure-boot-enroll-timeout-sec 0
  '';
in
writeShellApplication {
  name = "orchester-os-sign";
  runtimeInputs = [
    jq
    mtools
    util-linux
  ];
  text = ''
    keys="" out=""
    while [ $# -gt 1 ]; do
      case $1 in
        --keys) keys=$(realpath "$2") ;;
        --out) out=$2 ;;
        *) break ;;
      esac
      shift 2
    done
    if [ $# -ne 0 ] || [ -z "$keys" ] || [ -z "$out" ] || [ -e "$out" ]; then
      echo "Usage: orchester-os-sign --keys <directory> --out <new directory>" >&2
      exit 1
    fi
    mkdir -p "$out/parts"

    ${systemdUkify}/lib/systemd/ukify build \
      --config=${config.boot.uki.configFile} \
      --cmdline="${cmdline} usrhash=$(cat ${system-parts}/roothash)" \
      --tools=${systemd}/lib/systemd \
      --signtool=systemd-sbsign \
      --no-sign-kernel \
      --secureboot-private-key="$keys/db.key" \
      --secureboot-certificate="$keys/db.pem" \
      --pcr-private-key="$keys/pcr.key" \
      --pcr-public-key="$keys/pcr.pub" \
      --phases=enter-initrd:leave-initrd \
      --output="$out/parts/uki.efi"
    ${systemd}/lib/systemd/systemd-sbsign sign \
      --private-key="$keys/db.key" \
      --certificate="$keys/db.pem" \
      --output="$out/boot.efi" \
      ${systemd}/lib/systemd/boot/efi/systemd-bootx64.efi

    cp ${system-parts}/{store,store-verity,roothash} "$out/parts/"
    image=$out/${config.image.fileName}
    cp --sparse=always ${config.system.build.image}/${config.image.filePath} "$image"
    chmod u+w "$image" "$out"/parts/*
    start=$(sfdisk --json "$image" | jq '.partitiontable.partitions[] | select(.name == "esp") | .start * 512')
    esp=$image@@$start
    put() {
      mcopy -o -i "$esp" "$1" "::$2"
    }
    put "$out/boot.efi" /EFI/BOOT/BOOTX64.EFI
    put "$out/boot.efi" /EFI/systemd/systemd-bootx64.efi
    put "$out/parts/uki.efi" /EFI/Linux/${ukiFile}
    put ${loader} /loader/loader.conf
    mmd -i "$esp" ::/loader/keys ::/loader/keys/auto
    for name in PK KEK db; do
      put "$keys/auto/$name.auth" "/loader/keys/auto/$name.auth"
    done
    rm "$out/boot.efi"
    echo "$image"
  '';
}
