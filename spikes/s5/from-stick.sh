# Started from a stick (sourced by state.sh): install to the empty internal
# disk, or start the disk that holds an installation already.
target= installed=
for candidate in $(lsblk -dnrpo NAME,TYPE,RM | awk '$2 == "disk" && $3 == 0 {print $1}'); do
  found=$(blkid -p -o value -s PTTYPE -s TYPE "$candidate" | tr '\n' ' ' || true)
  echo "S5 internal disk $candidate serial=$(lsblk -dno SERIAL "$candidate") holds: ${found:-nothing}"
  if lsblk -nro PARTLABEL "$candidate" | grep -qx store; then installed=$candidate; fi
  if [ -z "$found" ]; then target=${target:-$candidate}; fi
done
if [ -z "$installed" ]; then
  # The slot's partition UUIDs are the two halves of the root hash.
  roothash=$(grep -o 'usrhash=[0-9a-f]*' /proc/cmdline | cut -d= -f2)
  uuid() { sed -E 's/(.{8})(.{4})(.{4})(.{4})(.{12})/\1-\2-\3-\4-\5/' <<<"$1"; }
  cp -rL /etc/s5/install.d /run/install.d
  echo "UUID=$(uuid "${roothash:0:32}")" >> /run/install.d/20-store-a.conf
  echo "UUID=$(uuid "${roothash:32:32}")" >> /run/install.d/10-store-verity-a.conf
  time systemd-repart --dry-run=no --empty=require --seed=random --definitions=/run/install.d "$target"
  udevadm settle
  installed=$target
  echo "S5 installed to $target"
  efibootmgr --quiet --create --disk "$installed" --part 1 --label orchester-os --loader '\EFI\systemd\systemd-bootx64.efi'
fi
entry=$(efibootmgr | sed -nE 's/^Boot([0-9A-F]{4})\*? orchester-os.*/\1/p' | head -1)
# The worst case: a firmware that always tries the stick first.
stick=$(efibootmgr | sed -n 's/^BootCurrent: //p')
efibootmgr --quiet --bootorder "$stick,$entry"
efibootmgr --quiet --bootnext "$entry"
efibootmgr | sed 's/^/S5 efi: /'
echo "S5 restarting into $installed"
sync
systemctl reboot --force
sleep 60
