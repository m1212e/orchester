# Sourced by the scenarios that install a version from the exchange directory.
write_slot() {
  dir=$1
  active=$(lsblk -nrso NAME,TYPE /dev/mapper/usr | awk '$2 == "part" {print "/dev/" $1}')
  disk=/dev/$(lsblk -nro PKNAME /dev/disk/by-partlabel/state | head -1)
  # lsblk lists partitions in table order: verity A, store A, verity B, store B.
  slots=($(lsblk -nrpo NAME,PARTTYPENAME "$disk" | grep -F 'Linux\x20/usr' | awk '{print $1}' ))
  if grep -qx "${slots[1]}" <<<"$active"; then verity=${slots[2]} store=${slots[3]}; else verity=${slots[0]} store=${slots[1]}; fi
  s5 "active: $(echo $active), writing $dir to $verity $store"
  dd if=/run/x/$dir/store of="$store" bs=4M conv=fsync status=none
  dd if=/run/x/$dir/store-verity of="$verity" bs=4M conv=fsync status=none
  roothash=$(cat /run/x/$dir/roothash)
  uuid() { sed -E 's/(.{8})(.{4})(.{4})(.{4})(.{12})/\1-\2-\3-\4-\5/' <<<"$1"; }
  $2 "$disk" "${store##*[a-z]}" "$(uuid "${roothash:0:32}")" "${verity##*[a-z]}" "$(uuid "${roothash:32:32}")"
  s5 "kernel sees: $(blkid -p -s PART_ENTRY_UUID -o value "$store") lsblk: $(lsblk -nro PARTUUID "$store")"
  # Only the running version and the new one stay on the ESP.
  for uki in /boot/EFI/Linux/*; do [ "$uki" = "/boot/EFI/Linux/orchester-os_$version.efi" ] || rm "$uki"; done
  new=/boot/EFI/Linux/orchester-os_$(cat /run/x/$dir/version)+3.efi
  cp /run/x/$dir/uki.efi /boot/new && sync -f /boot && mv /boot/new "$new" && sync -f /boot
  s5 "wrote $new"
}
with_sfdisk() { sfdisk --no-reread --part-uuid $1 $2 $3 && sfdisk --no-reread --part-uuid $1 $4 $5; }
with_rust() { /run/x/setuuid "$@"; }
