# `nix run -f nix keys -- <directory>` creates the keys that sign releases of
# orchester-os, except the release key itself (orchester.md D19.9):
#
#   PK, KEK, db    Secure Boot; each as .key and .pem
#   auto/*.auth    what systemd-boot enrols from the ESP
#   pcr.key, .pub  the policy by which the TPM opens `/var`
{
  sbctl,
  sbsigntool,
  openssl,
  util-linux,
  writeShellApplication,
}:
writeShellApplication {
  name = "orchester-os-keys";
  runtimeInputs = [
    openssl
    sbsigntool
    util-linux
  ];
  text = ''
    if [ $# -lt 1 ] || [ -e "$1" ]; then
      echo "Usage: orchester-os-keys <new directory> [<certificate that db trusts too>...]" >&2
      exit 1
    fi
    umask 077
    out=$1
    shift
    mkdir -p "$out/auto"
    for certificate in "$@"; do
      openssl x509 -in "$certificate" -outform DER -out "$out/also-$(basename "$certificate").der"
    done
    cd "$out"
    owner=$(uuidgen)
    for name in PK KEK db; do
      openssl req -new -x509 -newkey rsa:2048 -nodes -days 7300 \
        -subj "/CN=orchester-os $name/" -keyout $name.key -out $name.pem 2> /dev/null
      openssl x509 -outform DER -in $name.pem -out $name.der
      sbsiglist --owner "$owner" --type x509 --output $name.esl $name.der
    done

    # The firmware of network and storage cards is signed with these; without
    # them a server may not start any more. Not the ones for Windows.
    microsoft=${sbctl.src}/certs/microsoft/db
    for certificate in \
      "$microsoft/MicCorUEFCA2011_2011-06-27.der" \
      "$microsoft/microsoft uefi ca 2023.der" \
      "$microsoft/microsoft option rom uefi ca 2023.der" \
      also-*.der
    do
      [ -e "$certificate" ] || continue
      sbsiglist --owner 77fa9abd-0359-4d32-bd60-28f4e78f784b --type x509 --output more.esl "$certificate"
      cat more.esl >> db.esl
    done

    enrol() {
      sbvarsign --key "$2.key" --cert "$2.pem" --output "auto/$1.auth" \
        --attr NON_VOLATILE,RUNTIME_ACCESS,BOOTSERVICE_ACCESS,TIME_BASED_AUTHENTICATED_WRITE_ACCESS \
        "$1" "$1.esl"
    }
    enrol PK PK
    enrol KEK PK
    enrol db KEK
    openssl genpkey -algorithm RSA -pkeyopt rsa_keygen_bits:2048 -out pcr.key 2> /dev/null
    openssl pkey -in pcr.key -pubout -out pcr.pub
    rm -f -- *.der *.esl
  '';
}
