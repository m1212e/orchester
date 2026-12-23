# Q5: the stick stays plugged in and stays first in the firmware's order.
s5 "secure boot: $(bootctl status 2>/dev/null | grep -E 'Secure Boot|Measured UKI|TPM2' | tr -s ' ' | tr '\n' ';')"
s5 "data disk: $(blkid /dev/disk/by-id/virtio-data)"
s5 "stick: $(lsblk -nro NAME,PARTLABEL,PARTUUID | grep ^sd | tr '\n' ';')"
if [ "$boots" -lt 2 ]; then systemctl reboot; else systemctl poweroff; fi
