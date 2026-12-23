# Q4: a version whose store is missing gets no further than the initrd.
sleep 3
s5 "UKIs: $(ls /boot/EFI/Linux | tr '\n' ' ')"
if [ "$boots" = 1 ]; then
  cp /run/x/v2/uki.efi /boot/EFI/Linux/orchester-os_2.0.0+3.efi && sync -f /boot
  systemctl reboot
else
  systemctl poweroff
fi
