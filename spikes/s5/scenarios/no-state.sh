# Q4: a version that cannot open its state partition ends in emergency mode.
. /run/x/write-slot.sh
sleep 3
s5 "UKIs: $(ls /boot/EFI/Linux | tr '\n' ' ')"
if [ "$boots" = 1 ]; then write_slot v4 with_rust; systemctl reboot; else systemctl poweroff; fi
