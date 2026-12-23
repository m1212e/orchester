#!/usr/bin/env bash
# Builds the four versions and runs every scenario, two machines at a time.
# Takes about half an hour without KVM. NIXPKGS is a nixpkgs checkout.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
work=${1:?usage: all.sh WORKDIR}
mkdir -p "$work" && cd "$work"
nixpkgs=${NIXPKGS:?a nixpkgs checkout}
tool() { nix build -f "$nixpkgs" "$1" --no-link --print-out-paths | grep -- "$2" | head -1; }

[ -e keys ] || nix shell -f "$nixpkgs" sbsigntool openssl -c "$here/keys.sh" "$PWD/keys"
version() { # LINK ATTRIBUTE VERSION BROKEN
  nix build --impure -o "$1" --expr \
    "import $here { nixpkgs = $nixpkgs; keys = $PWD/keys; version = \"$3\"; broken = $4; }" "$2"
}
version v1 image 1.0.0 null
version v2 parts 2.0.0 null
version v3 parts 3.0.0 '"health"'
version v4 parts 4.0.0 '"state"'
CARGO_TARGET_DIR=$PWD/target cargo build --release --target x86_64-unknown-linux-musl --manifest-path "$here/setuuid/Cargo.toml"
rm -rf share && mkdir share
cp -rL v2 v3 v4 target/x86_64-unknown-linux-musl/release/setuuid "$here/write-slot.sh" share/
[ -e data.img ] || { truncate -s 200M data.img; mkfs.ext4 -qF -L precious data.img; }

QEMU=$(tool qemu_test qemu)/bin/qemu-system-x86_64
SWTPM=$(tool swtpm 'swtpm-[^/]*[0-9]$')/bin/swtpm
export QEMU SWTPM
secure=$(tool OVMFFull.fd fd)/FV # Secure Boot (in setup mode) and TPM
plain=$(tool OVMF.fd fd)/FV      # neither
image=$(echo v1/*.raw)
rm -rf w && mkdir w
run() { # NAME FIRMWARE SCENARIO ARGUMENT...
  local name=$1 firmware=$2 scenario=$3; shift 3
  OVMF=$firmware python3 "$here/run.py" "w/$name" "$here/scenarios/$scenario.sh" "$@" > "w/$name.out" 2>&1 || echo "$name failed"
}
run tpm "$secure" first --tpm --disk "int:$image:6000" &
run no-tpm "$plain" first --disk "int:$image:6000" & wait
run unmeasured "$plain" first --tpm --disk "int:$image:6000" &
run install "$secure" install --tpm --stick "$image" --disk data:data.img:200 --disk int:6000 --timeout 1200 & wait
run update "$secure" update --tpm --disk "int:$image:6000" --share "$PWD/share" --timeout 1800 &
run no-store "$secure" no-store --tpm --disk "int:$image:6000" --share "$PWD/share" --timeout 1800 & wait
run no-state "$secure" no-state --tpm --disk "int:$image:6000" --share "$PWD/share" --timeout 1800
tail -n 1 w/*.out
