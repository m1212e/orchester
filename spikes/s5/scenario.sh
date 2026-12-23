# Mounts the exchange directory and runs the scenario from the host.
s5() { echo "S5 $*"; }
mkdir -p /run/x
mount -t 9p -o trans=virtio,version=9p2000.L,msize=1048576,ro x /run/x || s5 "no exchange directory"
efivar() { tail -c +5 "/sys/firmware/efi/efivars/$1-4a67b082-0a4c-41cf-b6c7-440b29bb8c4f" 2>/dev/null | tr -d '\0'; }
version=$(. /etc/os-release; echo "$IMAGE_VERSION")
boots=$(($(cat /var/boots 2>/dev/null || echo 0) + 1)); echo $boots > /var/boots
s5 "=== boot $boots version=$version counting=$(efivar LoaderBootCountPath) entry=$(efivar LoaderEntrySelected) uki=$(ls /boot/EFI/Linux | tr '\n' ' ')"
. "$CREDENTIALS_DIRECTORY/s5.scenario"
sync
s5 "=== end of boot $boots"
