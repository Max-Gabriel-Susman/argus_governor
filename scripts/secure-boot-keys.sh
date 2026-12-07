#!/usr/bin/env bash
# Makes the project's own Secure Boot keys (docs/secure-boot.md), on the
# offline machine that keeps them:
#
#     scripts/secure-boot-keys.sh DIR
#
# DIR must not exist yet; it's made with mode 700, outside this repository.
# In it:
#
#   PK.key KEK.key db.key   the private keys, mode 600: keep them offline
#   PK.crt KEK.crt db.crt   their self-signed certificates (PEM)
#   PK.esl KEK.esl db.esl   each certificate as an EFI signature list
#   PK.auth KEK.auth db.auth
#                           each list signed for its variable, as the
#                           enrollment app writes it: PK by PK itself, KEK
#                           by PK, db by KEK
#   owner.guid              the signature owner GUID in every list
#
# The keys are RSA-2048: what the UEFI specification asks of a KEK and what
# every firmware's Authenticode check takes. They're made here by openssl,
# never in the box's TPM, so the TPM's RSA flaw (ROCA) has nothing to do
# with them; anything the TPM holds is ECC P-256.
#
# The certificates and .auth files are public: the .auth files go on the
# enrollment stick (governor/secure-boot/). Signing a loader needs db.key,
# so `cargo xtask sign-loader` runs on this same offline machine, given the
# unsigned loader. SECURE_BOOT_NAME (default argus_governor) starts each
# certificate's common name.
#
# Needs openssl and efitools (cert-to-efi-sig-list, sign-efi-sig-list).

set -euo pipefail

dir="${1:?usage: secure-boot-keys.sh DIR (a new directory outside the repository)}"
name="${SECURE_BOOT_NAME:-argus_governor}"

fail() {
    printf 'secure-boot-keys: %s\n' "$*" >&2
    exit 1
}

for tool in openssl cert-to-efi-sig-list sign-efi-sig-list; do
    command -v "$tool" >/dev/null || fail "$tool isn't installed (openssl, or Ubuntu's efitools package)"
done
[[ "$name" =~ ^[A-Za-z0-9_.\ -]+$ ]] || fail "SECURE_BOOT_NAME takes letters, digits, spaces and . _ - only"

repo=$(cd "$(dirname "$0")/.." && pwd)
[[ ! -e "$dir" ]] || fail "$dir already exists; the keys go in a new directory, so none is overwritten"
target=$(realpath -m "$dir")
case "$target/" in
    "$repo"/*) fail "$dir is inside the repository; private keys never go there" ;;
esac

umask 077
mkdir -p "$target"
cd "$target"

python3 -I -c 'import uuid; print(uuid.uuid4())' >owner.guid
guid=$(cat owner.guid)

for key in PK KEK db; do
    openssl req -new -x509 -newkey rsa:2048 -sha256 -nodes -days 3650 \
        -subj "/CN=$name $key" -keyout "$key.key" -out "$key.crt" 2>/dev/null
    cert-to-efi-sig-list -g "$guid" "$key.crt" "$key.esl"
done
# Each variable signed by the key above it, PK by itself.
sign-efi-sig-list -g "$guid" -k PK.key -c PK.crt PK PK.esl PK.auth >/dev/null
sign-efi-sig-list -g "$guid" -k PK.key -c PK.crt KEK KEK.esl KEK.auth >/dev/null
sign-efi-sig-list -g "$guid" -k KEK.key -c KEK.crt db db.esl db.auth >/dev/null
chmod 644 ./*.crt ./*.esl ./*.auth owner.guid

printf 'secure-boot-keys: made in %s:\n' "$target"
for key in PK KEK db; do
    printf '  %-4s %s\n' "$key" "$(openssl x509 -in "$key.crt" -noout -fingerprint -sha256)"
done
printf 'secure-boot-keys: keep the .key files offline; the .auth files go on the enrollment stick\n'
