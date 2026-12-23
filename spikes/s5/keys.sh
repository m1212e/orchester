#!/usr/bin/env bash
# Throwaway keys: PK, KEK and db for Secure Boot, and the key of the PCR policy.
# Needs openssl, and sbsiglist and sign-efi-sig-list from efitools/sbsigntool.
set -euo pipefail
out=$1
mkdir -p "$out/auto"
cd "$out"
guid=$(cat /proc/sys/kernel/random/uuid)
for key in PK KEK db; do
  openssl req -new -x509 -newkey rsa:2048 -nodes -days 3650 -subj "/CN=s5 $key/" -keyout $key.key -out $key.pem 2>/dev/null
  openssl x509 -outform DER -in $key.pem -out $key.der
  sbsiglist --owner "$guid" --type x509 --output $key.esl $key.der
done
attributes=NON_VOLATILE,RUNTIME_ACCESS,BOOTSERVICE_ACCESS,TIME_BASED_AUTHENTICATED_WRITE_ACCESS
sbvarsign --attr $attributes --key PK.key --cert PK.pem --output auto/PK.auth PK PK.esl
sbvarsign --attr $attributes --key PK.key --cert PK.pem --output auto/KEK.auth KEK KEK.esl
sbvarsign --attr $attributes --key KEK.key --cert KEK.pem --output auto/db.auth db db.esl
openssl genpkey -algorithm RSA -pkeyopt rsa_keygen_bits:2048 -out pcr.key 2>/dev/null
openssl pkey -in pcr.key -pubout -out pcr.pub
