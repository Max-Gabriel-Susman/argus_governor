#!/usr/bin/env bash
# Checks the I210 and 82576 driver (crates/nic) in QEMU, under TCG, on two
# of QEMU's igb devices, an emulated 82576 (docs/nic.md):
#
#     scripts/nic-check.sh
#
# The QEMU image, told through fw_cfg to run the port check, finds both
# ports on PCI Express, brings each up with MSI, and answers what
# scripts/nic-check.py sends over each port's network: echoes of the test
# ethertype, PTP Syncs answered with receive and transmit timestamps, and a
# stop frame, after which it reports each port's counts on COM1 and ends the
# run with the loader's success code.
#
# QEMU has had the igb device since 8.0, so this runs in CI's ubuntu:24.04
# job (QEMU 8.2). With an older QEMU, as in the ubuntu:22.04 job (QEMU
# 6.2), it says SKIP and passes, unless NIC_CHECK_STRICT is 1, as in the
# 24.04 job, which fails. It needs the QEMU image: cargo xtask build.
# What it can't check: the I210 itself (its NVM
# and PHY bring-up, the semaphore with its firmware, LaunchTime), which
# QEMU doesn't emulate; the checkoff list has those for the box.

set -euo pipefail
cd "$(dirname "$0")/.."

target="${CARGO_TARGET_DIR:-target}"
esp="$target/boot/qemu/debug/esp"

if ! qemu-system-x86_64 -device help 2>/dev/null | grep -q '"igb"'; then
    if [[ "${NIC_CHECK_STRICT:-0}" == 1 ]]; then
        echo "nic-check: FAIL: this QEMU has no igb device; it needs QEMU 8.0 or later" >&2
        exit 1
    fi
    echo "nic-check: SKIP: this QEMU has no igb device; it needs QEMU 8.0 or later"
    exit 0
fi
[[ -f "$esp/EFI/BOOT/BOOTX64.EFI" ]] || {
    echo "nic-check: the check needs the QEMU image: cargo xtask build" >&2
    exit 2
}

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
NIC_CHECK_WORK="$work" python3 scripts/nic-check.py "$esp"
