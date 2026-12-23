# Creates or opens the state partition of the disk this system runs from.
set -euo pipefail
udevadm settle

guid=4a67b082-0a4c-41cf-b6c7-440b29bb8c4f
partuuid=$(tail -c +5 /sys/firmware/efi/efivars/LoaderDevicePartUUID-$guid | tr -d '\0' | tr A-F a-f)
echo "S5 booted ESP partuuid=$partuuid"
for candidate in $(lsblk -rno PATH,PARTUUID | awk -v u="$partuuid" '$2 == u {print $1}'); do
  echo "S5 ESP candidate $candidate"
  esp=${esp:-$candidate}
done
mkdir -p /boot
mount -t vfat -o umask=0077 "$esp" /boot
disk=/dev/$(lsblk -ndo PKNAME "$esp")
echo "S5 disk=$disk usr=$(findmnt -no SOURCE /usr) on $(lsblk -rnso NAME /dev/mapper/usr | tr '\n' ' ')"
echo "S5 UKIs: $(ls /boot/EFI/Linux | tr '\n' ' ')"
grep -s . /sys/class/tpm/tpm0/pcr-sha256/{7,11} || echo "S5 no TPM"

if [ "$(lsblk -ndo RM "$disk")" = 1 ]; then
  . /etc/s5/from-stick.sh
fi

# A TPM is of use only if the firmware offered it to the stub, which then
# measured the kernel; the variable says that it did.
if [ -e /dev/tpmrm0 ] && [ -e /sys/firmware/efi/efivars/StubPcrKernelImage-$guid ]; then
  definitions=/etc/s5/tpm.d
  pcrs=
  # Secure Boot on: bind to its state and keys too.
  secure=$(od -An -t u1 -j4 -N1 /sys/firmware/efi/efivars/SecureBoot-8be4df61-93ca-11d2-aa0d-00e098032b8c 2>/dev/null | tr -d ' ' || true)
  [ "$secure" = 1 ] && pcrs=7
  args=(--tpm2-device=auto "--tpm2-pcrs=$pcrs" --tpm2-public-key=/run/systemd/tpm2-pcr-public-key.pem --tpm2-public-key-pcrs=11)
  options=tpm2-device=auto,tpm2-signature=/run/systemd/tpm2-pcr-signature.json,headless=1
else
  definitions=/etc/s5/plain.d
  (umask 077; : > /run/s5-empty-key)
  args=(--key-file=/run/s5-empty-key)
  options=try-empty-password=1,headless=1
fi
echo "S5 definitions=$definitions ${args[*]}"
time systemd-repart --dry-run=no --definitions=$definitions "${args[@]}" "$disk"
udevadm settle
state=$(lsblk -rno PATH,PARTLABEL "$disk" | awk '$2 == "state" {print $1}')
systemd-cryptsetup attach state "$state" - "$options"
echo "S5 opened $state"
