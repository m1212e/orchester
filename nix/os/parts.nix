# The files of a release (orchester.md D19, "Release manifest").
{
  config,
  jq,
  runCommand,
}:
let
  inherit (config.system.build) intermediateImage uki;
in
runCommand "orchester-os-parts-${config.system.image.version}" { nativeBuildInputs = [ jq ]; } ''
  mkdir $out
  json=${intermediateImage}/repart-output.json
  partition() {
    offset=$(jq ".[] | select(.type == \"$1\") | .offset" $json)
    size=$(jq ".[] | select(.type == \"$1\") | .raw_size" $json)
    dd if=${intermediateImage}/${config.image.baseName}.raw of=$out/$2 \
      bs=1M iflag=skip_bytes,count_bytes skip=$offset count=$size status=none
  }
  partition usr-x86-64 store
  partition usr-x86-64-verity store-verity
  jq -r '.[] | select(.type == "usr-x86-64-verity") | .roothash' $json > $out/roothash
  cp ${uki}/${config.system.boot.loader.ukiFile} $out/uki.efi
''
