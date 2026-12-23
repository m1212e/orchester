# Q1, Q2: what was there before /var, where the journal is, what was created.
s5 "var: $(findmnt -no SOURCE,FSTYPE /var); esp: $(findmnt -no SOURCE /boot)"
s5 "journal: $(journalctl --header | grep 'File path' | tr -s ' ' | tr '\n' ' ')"
s5 "machine-id: $(cat /etc/machine-id) $(findmnt -no SOURCE,FSTYPE /etc/machine-id)"
mkdir -p /run/below && mount --bind / /run/below
s5 "under /var on the tmpfs: $(cd /run/below/var && find . | tr '\n' ' ')"
s5 "mounted after: $(systemctl show -p Before var.mount)"
state=$(blkid -t TYPE=crypto_LUKS -o device)
cryptsetup luksDump "$state" | grep -E '^Version|tpm2|pcrs|Cipher:|PBKDF|Keyslots|Tokens' | sed 's/^/S5 luks: /'
sfdisk --dump "$(lsblk -nrdpo PKNAME "$state")" | sed 's/^/S5 gpt: /'
[ -e /dev/tpmrm0 ] && for try in now; do
  # Later in the boot the PCR 11 phase has moved on: the key must not open.
  systemd-cryptsetup attach again "$state" - tpm2-device=auto,tpm2-signature=/run/systemd/tpm2-pcr-signature.json,headless=1 2>&1 | tail -3 | sed 's/^/S5 unlock after sysinit: /'
done
systemctl --failed --no-legend | sed 's/^/S5 failed unit: /'
if [ "$boots" = 1 ]; then systemctl reboot; else systemctl poweroff; fi
