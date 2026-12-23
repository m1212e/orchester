# Q3, Q4: 1.0.0 -> 2.0.0, then 3.0.0, whose health check always fails.
. /run/x/write-slot.sh
sleep 3 # systemd-bless-boot renames the UKI
s5 "blessed: $(ls /boot/EFI/Linux | tr '\n' ' ') $(systemctl is-active systemd-bless-boot)"
s5 "data: $(cat /var/data 2>/dev/null)"
echo "$(cat /var/data 2>/dev/null) $version" > /var/data
case $version-$(ls /boot/EFI/Linux | grep -c 3.0.0) in
  1.0.0-*) write_slot v2 with_sfdisk; systemctl reboot ;;
  2.0.0-0) write_slot v3 with_rust; systemctl reboot ;;
  2.0.0-1) s5 "back on 2.0.0 after the failed starts of 3.0.0"; systemctl poweroff ;;
esac
