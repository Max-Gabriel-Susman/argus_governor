#!/usr/bin/env bash
# Checks Secure Boot with the project's own keys (docs/secure-boot.md) in
# QEMU, against OVMF's Secure Boot build, under TCG:
#
#     scripts/secure-boot-check.sh
#
# Test keys are made at test time (scripts/secure-boot-keys.sh), in a
# temporary directory outside the repository that is removed at the end,
# with a second set whose db key the firmware never sees. Then, on one
# variable store kept across the runs, as the box's flash keeps it:
#
#   1. enroll: the enrollment app, from a FAT drive with the three .auth
#      files, writes db, KEK and PK into the empty store, which starts in
#      setup mode, and reports that the firmware has left it.
#   2. signed: the QEMU image's loader, signed with the db key by `cargo
#      xtask sign-loader`, boots, prints that Secure Boot is on and runs the
#      kernel to success.
#   3. unsigned: the same loader unsigned is refused by the firmware (Access
#      Denied), and nothing of it runs.
#   4. altered: the signed loader with one byte changed is refused.
#   5. other key: the loader signed by a db key that isn't enrolled is
#      refused.
#   6. enroll again: the enrollment app, signed so the firmware runs it,
#      writes nothing now that the firmware isn't in setup mode.
#
# Without OVMF's Secure Boot build, sbsigntool or efitools it says SKIP and
# exits 0, unless SECURE_BOOT_CHECK_STRICT is 1, as in CI, which fails. It
# needs the images built first (`cargo xtask build`). Its logs go in
# target/secure-boot-check.

set -euo pipefail
cd "$(dirname "$0")/.."

target="${CARGO_TARGET_DIR:-target}"
dir=$(realpath -m "$target/secure-boot-check")
image=$(realpath -m "$target/boot/qemu/debug")

say() {
    printf 'secure-boot-check: %s\n' "$*"
}

fail() {
    printf 'secure-boot-check: FAIL: %s\n' "$*" >&2
    printf 'secure-boot-check: the logs are in %s\n' "$dir" >&2
    exit 1
}

missing=
for tool in sbsign sbverify cert-to-efi-sig-list sign-efi-sig-list openssl qemu-system-x86_64; do
    command -v "$tool" >/dev/null || missing+=" $tool"
done
[[ -f /usr/share/OVMF/OVMF_CODE_4M.secboot.fd ]] || missing+=" OVMF_CODE_4M.secboot.fd"
if [[ -n "$missing" ]]; then
    hint="sudo apt install ovmf sbsigntool efitools openssl qemu-system-x86"
    if [[ "${SECURE_BOOT_CHECK_STRICT:-0}" == 1 ]]; then
        fail "missing here:$missing ($hint)"
    fi
    say "SKIP: missing here:$missing ($hint)"
    exit 0
fi
for file in "$image/esp/EFI/BOOT/BOOTX64.EFI" "$image/enroll/EFI/BOOT/BOOTX64.EFI"; do
    [[ -f "$file" ]] || fail "$file isn't built: run cargo xtask build first"
done

secrets=
cleanup() {
    if [[ -n "$secrets" ]]; then
        rm -rf "$secrets"
    fi
}
trap cleanup EXIT
trap 'exit 130' INT TERM
secrets=$(mktemp -d)

rm -rf "$dir"
mkdir -p "$dir"
vars="$dir/OVMF_VARS.fd"

say "making test keys, and another set the firmware never sees"
scripts/secure-boot-keys.sh "$secrets/keys" >"$dir/keys.log"
SECURE_BOOT_NAME=other scripts/secure-boot-keys.sh "$secrets/other" >>"$dir/keys.log"

# An ESP directory under $dir holding $2 as its loader.
esp() {
    local name=$1 loader=$2
    mkdir -p "$dir/$name/EFI/BOOT"
    cp "$loader" "$dir/$name/EFI/BOOT/BOOTX64.EFI"
}

sign() {
    local keys=$1 in=$2 out=$3
    cargo xtask sign-loader --key "$keys/db.key" --cert "$keys/db.crt" --in "$in" --out "$out" \
        >>"$dir/sign.log" 2>&1 || fail "sign-loader failed for $(basename "$out")"
}

# Boots ESP $1 against the kept store, under OVMF's Secure Boot build,
# logging to $1.log, for at most $2 seconds. Sets $status to qemu-run's.
status=0
boot() {
    local name=$1 seconds=$2
    status=0
    QEMU_SECURE_BOOT=1 QEMU_VARS="$vars" QEMU_TIMEOUT="$seconds" \
        scripts/qemu-run.sh --tcg "$dir/$name" </dev/null >"$dir/$name.log" 2>&1 || status=$?
    tr -d '\r' <"$dir/$name.log" | sed 's/\x1b\[[0-9;]*[A-Za-z]//g' >"$dir/$name.txt"
}

has() {
    grep -Eq "$2" "$dir/$1.txt"
}

refused() {
    local name=$1 what=$2
    # The firmware reaches its boot manager in seconds even under TCG, and
    # after the refusal it waits in its menu, so the run ends at the
    # timeout.
    boot "$name" 30
    has "$name" "Access Denied" || fail "$what wasn't refused with Access Denied (qemu-run status $status)"
    ! has "$name" "Hello, Atom|Secure Boot is |Hello from bare metal" ||
        fail "$what ran, though the firmware should have refused it"
    [[ "$status" -ne 0 ]] || fail "$what reported success"
}

# --- 1. Enroll ---

say "case 1: the enrollment app writes db, KEK and PK in setup mode"
esp enroll "$image/enroll/EFI/BOOT/BOOTX64.EFI"
mkdir -p "$dir/enroll/governor/secure-boot"
cp "$secrets/keys/"{db,KEK,PK}.auth "$dir/enroll/governor/secure-boot/"
rm -f "$vars"
boot enroll 300
has enroll "Secure Boot is off: the firmware is in setup mode" ||
    fail "the empty store didn't start in setup mode"
for v in db KEK PK; do
    has enroll "Wrote $v: 1 certificate$" || fail "the enrollment app didn't write $v"
done
has enroll "Enrolled db, KEK and PK, and the firmware has left setup mode" ||
    fail "the firmware is still in setup mode after the enrollment"
[[ "$status" -eq 0 ]] || fail "the enrollment run ended with status $status"
say "case 1: PASS"

# --- 2. Signed ---

say "case 2: the loader signed with the db key boots"
mkdir -p "$dir/signed/EFI/BOOT"
sign "$secrets/keys" "$image/esp/EFI/BOOT/BOOTX64.EFI" "$dir/signed/EFI/BOOT/BOOTX64.EFI"
boot signed 300
has signed "^Secure Boot is on: the firmware checked this image's signature against db$" ||
    fail "the signed loader didn't report Secure Boot on (qemu-run status $status)"
[[ "$status" -eq 0 ]] || fail "the signed loader's run ended with status $status, not success"
say "case 2: PASS: Secure Boot is on, and the kernel ran to success"

# --- 3. Unsigned ---

say "case 3: the unsigned loader is refused"
esp unsigned "$image/esp/EFI/BOOT/BOOTX64.EFI"
refused unsigned "the unsigned loader"
say "case 3: PASS"

# --- 4. Altered ---

say "case 4: the signed loader with one byte changed is refused"
esp altered "$dir/signed/EFI/BOOT/BOOTX64.EFI"
python3 -I - "$dir/altered/EFI/BOOT/BOOTX64.EFI" <<'EOF'
import sys
path = sys.argv[1]
data = bytearray(open(path, "rb").read())
# Halfway in: inside the embedded kernel, which the signature covers.
data[len(data) // 2] ^= 0x01
open(path, "wb").write(data)
EOF
refused altered "the altered loader"
say "case 4: PASS"

# --- 5. Another key ---

say "case 5: the loader signed by a db key that isn't enrolled is refused"
mkdir -p "$dir/other/EFI/BOOT"
sign "$secrets/other" "$image/esp/EFI/BOOT/BOOTX64.EFI" "$dir/other/EFI/BOOT/BOOTX64.EFI"
refused other "the loader signed by another key"
say "case 5: PASS"

# --- 6. Enroll again ---

say "case 6: the enrollment app, signed, writes nothing outside setup mode"
mkdir -p "$dir/again/EFI/BOOT" "$dir/again/governor/secure-boot"
sign "$secrets/keys" "$image/enroll/EFI/BOOT/BOOTX64.EFI" "$dir/again/EFI/BOOT/BOOTX64.EFI"
# The other set's files: had they been written, the next boot would refuse
# the loader signed in case 2.
cp "$secrets/other/"{db,KEK,PK}.auth "$dir/again/governor/secure-boot/"
boot again 300
has again "Not enrolled: the firmware isn't in setup mode \(Secure Boot is on" ||
    fail "the enrollment app didn't refuse outside setup mode (qemu-run status $status)"
! has again "^Wrote " || fail "the enrollment app wrote a variable outside setup mode"
[[ "$status" -eq 1 ]] || fail "the refused enrollment ended with status $status, not 1"
boot signed 300
[[ "$status" -eq 0 ]] && has signed "^Secure Boot is on" ||
    fail "after the refused enrollment, the loader signed with the enrolled db key no longer boots"
say "case 6: PASS: nothing written, and the enrolled keys still hold"

say "PASS: our keys enrolled, a signed loader boots, and unsigned, altered and other-key loaders are refused"
