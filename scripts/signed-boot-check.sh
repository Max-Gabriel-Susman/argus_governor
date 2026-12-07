#!/usr/bin/env bash
# Checks in QEMU, under TCG, which kernel the loader boots from a medium's
# two slots (docs/signed-boot.md), and that the security floor holds.
#
#     scripts/signed-boot-check.sh
#
# Every slot holds the QEMU image's own kernel, signed by `cargo xtask
# sign-kernel` with this checkout's key under a version of its own, so the
# kernel's line says which one booted. A bad slot is the same kernel with
# one byte changed after signing. The runs:
#
#   1. no governor/ directory on the medium: the built-in kernel;
#   2. governor/try names b, both slots good: slot b;
#   3. slot b altered: refused, and slot a boots as a fallback;
#   4. both altered: the built-in kernel, as a fallback;
#   5. the floor, in one variable store kept across runs (QEMU_VARS): slot a
#      at security version 3, confirmed, boots and raises the floor from 0
#      to 3; the next boot finds 3; slot b at security version 2 is then
#      refused as below it, and a boots instead;
#   6. both slots below the floor, or refused, and the built-in kernel (at
#      security version 1) below it too: nothing boots, and the loader
#      ends the run with the reasons;
#   7. netboot: the same slots on QEMU's TFTP server, with try naming b:
#      the loader reads them over TFTP from the server it came from.
#
# What it can't check: the box's flash keeping the variable through a power
# cut, and the bench's dnsmasq serving the slots. The checkoff list has
# those. The floor variable's two odd states (runtime access, or a value of
# another size) are only checked by governor_boot's unit tests, since
# nothing outside the firmware can set a boot-services variable.

set -euo pipefail
cd "$(dirname "$0")/.."

target="${CARGO_TARGET_DIR:-target}"
esp="$target/boot/qemu/debug/esp"
kernel="$target/boot/qemu/debug/kernel.elf"
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
trap 'exit 130' INT TERM

say() {
    printf 'signed-boot-check: %s\n' "$*"
}

fail() {
    printf 'signed-boot-check: FAIL: %s\n' "$*" >&2
    exit 1
}

[[ -f "$esp/EFI/BOOT/BOOTX64.EFI" && -f "$kernel" ]] ||
    fail "the check needs the QEMU image: cargo xtask build"

# A copy of the image to put slots on.
medium() { # <name>
    rm -rf "${work:?}/$1"
    cp -r "$esp" "$work/$1"
    mkdir -p "$work/$1/governor/a" "$work/$1/governor/b"
}

sign() { # <medium> <slot> <version> <security version>
    cargo xtask sign-kernel --kernel "$kernel" --version "$3" \
        --security-version "$4" --slot "$work/$1/governor/$2" >"$work/sign.log" 2>&1 || {
        cat "$work/sign.log"
        fail "xtask couldn't sign slot $2 of $1"
    }
}

alter() { # <medium> <slot>: one byte changed, well inside the kernel
    python3 -I - "$work/$1/governor/$2/kernel.elf" <<'EOF'
import sys
path = sys.argv[1]
data = bytearray(open(path, "rb").read())
data[len(data) // 2] ^= 0x01
open(path, "wb").write(data)
EOF
}

# Runs the image and keeps its log without the firmware's escapes. The
# status is the run's: 0 for the kernel's success, 1 for a loader panic.
boot() { # <log name> [qemu-run options...] <medium dir>
    local log="$work/$1.log" status=0
    shift
    scripts/qemu-run.sh --tcg "$@" >"$log.raw" 2>&1 || status=$?
    sed 's/\x1b\[[0-9;?]*[a-zA-Z]//g; s/\r//g' "$log.raw" >"$log"
    return "$status"
}

expect() { # <log name> <line, matched whole>
    grep -Fqx -- "$2" "$work/$1.log" || {
        cat "$work/$1.log"
        fail "$1: no line: $2"
    }
}

show() { # <log name>
    grep -E "^(The security floor|Kernel slots|  (slot [ab]|the built-in kernel): |This kernel is)" "$work/$1.log" | sed 's/^/    /'
}

say "1. no slots: the built-in kernel"
medium none
rm -r "$work/none/governor"
boot none "$work/none" || fail "the image with no slots didn't boot"
expect none "Kernel slots: from the disk the loader came from; no try file, so only the built-in kernel"
expect none "This kernel is the built-in kernel: version 0.1.0, security version 1, security floor 0"
show none

say "2. try names b, both slots good: slot b"
medium two
sign two a 0.9.1-a 1
sign two b 0.9.2-b 1
echo b >"$work/two/governor/try"
boot two "$work/two" || fail "the image with two good slots didn't boot"
expect two "Kernel slots: from the disk the loader came from; the try file names slot b"
expect two "  slot b: boots: version 0.9.2-b, security version 1"
expect two "This kernel is slot b: version 0.9.2-b, security version 1, security floor 0"
show two

say "3. slot b altered: slot a, as a fallback"
alter two b
boot fallback "$work/two" || fail "the image with slot b altered didn't boot"
expect fallback "  slot b: refused: the signature doesn't match the kernel"
expect fallback "  slot a: boots: version 0.9.1-a, security version 1"
expect fallback "This kernel is slot a, a fallback: version 0.9.1-a, security version 1, security floor 0"
show fallback

say "4. both altered: the built-in kernel, as a fallback"
alter two a
boot neither "$work/two" || fail "the image with both slots altered didn't boot"
expect neither "  slot a: refused: the signature doesn't match the kernel"
expect neither "This kernel is the built-in kernel, a fallback: version 0.1.0, security version 1, security floor 0"
show neither

say "5. a confirmed slot raises the floor, and the floor holds"
vars="$work/OVMF_VARS.fd"
medium floor
sign floor a 0.9.3-a 3
touch "$work/floor/governor/a/confirmed"
echo a >"$work/floor/governor/try"
QEMU_VARS="$vars" boot raise "$work/floor" || fail "the confirmed slot didn't boot"
expect raise "The security floor: 0, as no floor was ever set, raised to 3 by this boot"
expect raise "  slot a: boots: version 0.9.3-a, security version 3 (confirmed)"
expect raise "This kernel is slot a: version 0.9.3-a, security version 3, security floor 3"
show raise
QEMU_VARS="$vars" boot kept "$work/floor" || fail "the confirmed slot didn't boot again"
expect kept "The security floor: 3"
show kept
sign floor b 0.9.4-b 2
echo b >"$work/floor/governor/try"
QEMU_VARS="$vars" boot below "$work/floor" || fail "slot a didn't boot after b was refused"
expect below "  slot b: refused: security version 2 is below the floor, 3"
expect below "This kernel is slot a, a fallback: version 0.9.3-a, security version 3, security floor 3"
show below

say "6. nothing at or above the floor: nothing boots"
alter floor a
status=0
QEMU_VARS="$vars" boot none-boots "$work/floor" || status=$?
[[ "$status" -eq 1 ]] || {
    cat "$work/none-boots.log"
    fail "a medium with nothing bootable ended with status $status, not the loader's panic"
}
grep -q "^panic: panicked at crates/loader/src/main.rs:" "$work/none-boots.log" || {
    cat "$work/none-boots.log"
    fail "none-boots: the loader didn't panic"
}
expect none-boots "no kernel is signed by the node release key and at or above the security floor"
expect none-boots "  the built-in kernel: refused: security version 1 is below the floor, 3"
grep -A6 "^no kernel is signed" "$work/none-boots.log" | sed 's/^/    /'

say "7. netboot: the slots over TFTP"
medium tftp
sign tftp a 0.9.5-a 1
sign tftp b 0.9.6-b 1
echo b >"$work/tftp/governor/try"
boot tftp --netboot "$work/tftp" || fail "the netbooted image with two slots didn't boot"
expect tftp "Kernel slots: from the TFTP server at 10.0.2.2, which the loader came from; the try file names slot b"
expect tftp "This kernel is slot b: version 0.9.6-b, security version 1, security floor 0"
show tftp

say "PASS: the loader boots the right slot, falls back, and keeps the floor"
