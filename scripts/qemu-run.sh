#!/usr/bin/env bash
# Boots an ESP directory in QEMU. `cargo run` builds the QEMU image, lays it
# out as an ESP, and calls this as
#
#     scripts/qemu-run.sh [--tcg] [--netboot] <esp dir> [extra QEMU args...]
#
# It boots that directory the way a PC boots a USB stick, where UEFI loads
# EFI/BOOT/BOOTX64.EFI when no boot entry says otherwise. With --netboot the
# directory is a TFTP root instead (`cargo xtask netboot --qemu` stages one):
# the VM has no disk, only a virtio NIC on QEMU's user network, whose built-in
# DHCP and TFTP server hand OVMF's PXE client EFI/BOOT/BOOTX64.EFI, as the
# bench's dnsmasq does for the box (deploy/netboot/). The rest is the same:
#   1. makes a fresh, writable copy of the OVMF variable store next to it;
#   2. starts QEMU on q35 with OVMF (without Secure Boot, unless
#      QEMU_SECURE_BOOT=1), a Goldmont CPU model like the target's Atom
#      x5-E3940, 8 GiB of RAM, the directory as a FAT drive and serial on
#      this terminal. It uses KVM when /dev/kvm is usable and
#      TCG otherwise, or TCG regardless with --tcg;
#   3. turns the loader's isa-debug-exit code into this script's exit status:
#      0 for success, non-zero for anything else (table at the end).
#
# Firmware paths can be overridden: OVMF_CODE=... OVMF_VARS=... cargo run
# QEMU_CPU_FLAGS adds features to the CPU model, never another model: for
# example QEMU_CPU_FLAGS=+invtsc gives KVM runs the invariant TSC, so the
# kernel's TSC clock and TSC-deadline wake-ups can be checked there.
# QEMU_VARS=FILE keeps the variable store in FILE across runs instead of
# starting from a fresh copy, as the box's flash keeps it; FILE is made from
# the empty store the first time. scripts/signed-boot-check.sh uses it to
# show that the security floor stays raised.
# QEMU_REBOOT=1 lets a reset reboot the guest, as the box does, instead of
# ending the run; scripts/node-restart-check.sh uses it to see the node
# start again when the gateway asks.
# QEMU_SECURE_BOOT=1 boots OVMF's Secure Boot build instead, with SMM on and
# the variable store writable only from SMM, as Secure Boot needs; its empty
# store starts in setup mode, with no keys. scripts/secure-boot-check.sh
# enrolls the project's keys in a store kept with QEMU_VARS, then boots
# signed and unsigned loaders against it (docs/secure-boot.md).
# A run still going after QEMU_TIMEOUT seconds (default 60) is stopped.
# QEMU_TIMEOUT=0 waits forever, for poking around the firmware by hand.

set -euo pipefail

force_tcg=false
netboot=false
while [[ "${1:-}" == --tcg || "${1:-}" == --netboot ]]; do
    case "$1" in
        --tcg) force_tcg=true ;;
        --netboot) netboot=true ;;
    esac
    shift
done
esp="${1:?usage: qemu-run.sh [--tcg] [--netboot] <esp dir> [extra QEMU args...]}"
shift

esp="$(cd "$esp" && pwd)"
if [[ "$esp" == *,* ]]; then
    # QEMU ends an option's value at a comma.
    echo "qemu-run: $esp has a comma in its path, which QEMU can't take. Use another directory." >&2
    exit 2
fi
vars="$(dirname "$esp")/OVMF_VARS.fd"
if [[ ! -f "$esp/EFI/BOOT/BOOTX64.EFI" ]]; then
    if [[ "$netboot" == true ]]; then
        echo "qemu-run: $esp has no EFI/BOOT/BOOTX64.EFI. Stage it with: cargo xtask netboot --qemu" >&2
    else
        echo "qemu-run: $esp has no EFI/BOOT/BOOTX64.EFI. Build it with: cargo xtask build" >&2
    fi
    exit 2
fi

# ---- Firmware ---------------------------------------------------------------
# Ubuntu's ovmf package: OVMF_CODE_4M.fd is the build without Secure Boot and
# OVMF_VARS_4M.fd is its empty variable store. 22.04 also ships 2 MB versions
# without the _4M suffix. Code and vars must come from the same pair. The
# Secure Boot build, OVMF_CODE_4M.secboot.fd, pairs with the same empty
# store (OVMF_VARS_4M.ms.fd is the one with Microsoft's keys, never used
# here); it comes only in the 4 MB size.
secure_boot=false
case "${QEMU_SECURE_BOOT:-}" in
    "") ;;
    1) secure_boot=true ;;
    *)
        echo "qemu-run: QEMU_SECURE_BOOT is 1 or unset, not ${QEMU_SECURE_BOOT}." >&2
        exit 2
        ;;
esac
if [[ "$secure_boot" == true && ( -z "${OVMF_CODE:-}" || -z "${OVMF_VARS:-}" ) ]]; then
    if [[ -f /usr/share/OVMF/OVMF_CODE_4M.secboot.fd && -f /usr/share/OVMF/OVMF_VARS_4M.fd ]]; then
        OVMF_CODE=/usr/share/OVMF/OVMF_CODE_4M.secboot.fd
        OVMF_VARS=/usr/share/OVMF/OVMF_VARS_4M.fd
    else
        echo "qemu-run: OVMF's Secure Boot build (OVMF_CODE_4M.secboot.fd) isn't installed." >&2
        exit 2
    fi
fi
if [[ -z "${OVMF_CODE:-}" || -z "${OVMF_VARS:-}" ]]; then
    for suffix in _4M ""; do
        if [[ -f "/usr/share/OVMF/OVMF_CODE$suffix.fd" && -f "/usr/share/OVMF/OVMF_VARS$suffix.fd" ]]; then
            OVMF_CODE="/usr/share/OVMF/OVMF_CODE$suffix.fd"
            OVMF_VARS="/usr/share/OVMF/OVMF_VARS$suffix.fd"
            break
        fi
    done
fi
if [[ ! -f "${OVMF_CODE:-}" || ! -f "${OVMF_VARS:-}" ]]; then
    echo "qemu-run: OVMF firmware not found." >&2
    echo "  Install it:  sudo apt install ovmf" >&2
    echo "  Then check:  dpkg -L ovmf | grep -E 'OVMF_(CODE|VARS)'" >&2
    echo "  and rerun with OVMF_CODE=<code .fd> OVMF_VARS=<vars .fd> if the names differ." >&2
    exit 2
fi

# ---- Variable store ---------------------------------------------------------
# A fresh copy every run: no boot entries carried over, so every run starts
# from the same firmware state. That is what scripted runs and CI want,
# unless QEMU_VARS names a store to keep.
if [[ -n "${QEMU_VARS:-}" ]]; then
    vars="$QEMU_VARS"
    if [[ "$vars" == *,* ]]; then
        echo "qemu-run: QEMU_VARS has a comma in its path, which QEMU can't take." >&2
        exit 2
    fi
    [[ -f "$vars" ]] || install -m 644 "$OVMF_VARS" "$vars"
else
    install -m 644 "$OVMF_VARS" "$vars"
fi

# ---- Accelerator and CPU ----------------------------------------------------
# Denverton-v2: QEMU's Goldmont-core Atom, the same core as the target's
# x5-E3940, without MPX and MONITOR, which KVM hosts rarely provide. Like the
# real chip it has no AVX, AVX2 or BMI. See the README.
cpu=Denverton-v2
if [[ "$force_tcg" == true ]]; then
    accel=tcg
    echo "qemu-run: TCG by request: every instruction is checked against $cpu." >&2
elif [[ -r /dev/kvm && -w /dev/kvm ]]; then
    accel=kvm
else
    accel=tcg
    echo "qemu-run: /dev/kvm is not usable, so QEMU falls back to TCG (works, just slower)." >&2
    if [[ -e /dev/kvm ]]; then
        echo "  Fix: sudo usermod -aG kvm \"\$USER\", then log out and back in." >&2
    else
        echo "  Fix: enable VT-x (Intel) or SVM (AMD) in the PC's firmware setup." >&2
        echo "  'sudo apt install cpu-checker && kvm-ok' reports what is missing." >&2
    fi
fi
if [[ -n "${QEMU_CPU_FLAGS:-}" ]]; then
    # Only +feature and -feature words, so this can't name another model
    # (host or max) or slip in another option.
    if ! [[ "$QEMU_CPU_FLAGS" =~ ^[+-][a-z0-9_.-]+(,[+-][a-z0-9_.-]+)*$ ]]; then
        echo "qemu-run: QEMU_CPU_FLAGS takes +feature or -feature words separated by commas, not: $QEMU_CPU_FLAGS" >&2
        exit 2
    fi
    cpu+=",$QEMU_CPU_FLAGS"
    echo "qemu-run: CPU model $cpu" >&2
fi
if [[ "$accel" == tcg ]]; then
    # TCG can't emulate a few of the model's features and drops them either
    # way. check=off only stops it printing a warning per feature per vCPU.
    cpu+=",check=off"
fi

# ---- QEMU -------------------------------------------------------------------
# -nodefaults: no default VGA, NIC, CD-ROM or monitor. The VM has only what is
# listed here, so the firmware never tries a PXE or DVD boot first, and the
# boot log is the same on QEMU 6.2 (Ubuntu 22.04) and 8.2 (Ubuntu 24.04).
# -smp 4 -m 8G: the box's four cores and 8 GB, so the guest has RAM above
# 4 GiB, as the real box does. reserve=off maps the guest's RAM without
# reserving it up front, so QEMU starts on hosts with less free memory than
# that; the guest only ever touches what it uses.
machine="q35,memory-backend=ram"
if [[ "$secure_boot" == true ]]; then
    # The Secure Boot build keeps its variables behind SMM, so nothing
    # outside the firmware's SMM handler can write them: SMM on, and the
    # flash marked secure.
    machine+=",smm=on"
fi
qemu_args=(
    -nodefaults
    -machine "$machine"
    -accel "$accel"
    -cpu "$cpu"
    -smp 4
    -m 8G
    -object "memory-backend-ram,id=ram,size=8G,reserve=off"
    -drive "if=pflash,format=raw,unit=0,readonly=on,file=$OVMF_CODE"
    -drive "if=pflash,format=raw,unit=1,file=$vars"
    -display none
    -serial stdio
    -device "isa-debug-exit,iobase=0xf4,iosize=0x04"
)
if [[ "$secure_boot" == true ]]; then
    qemu_args+=(-global "driver=cfi.pflash01,property=secure,value=on")
fi
case "${QEMU_REBOOT:-}" in
    "") qemu_args+=(-no-reboot) ;;
    1) ;;
    *)
        echo "qemu-run: QEMU_REBOOT is 1 or unset, not ${QEMU_REBOOT}." >&2
        exit 2
        ;;
esac

# The boot medium. A disk: the directory as a FAT drive. Netboot: a virtio
# NIC on QEMU's user network. restrict=on keeps the guest off the host's
# network (it reaches only QEMU's own DHCP and TFTP server), bootfile= is the
# file name its DHCP offers, as dhcp-boot= does in the bench's dnsmasq, and
# an empty romfile= leaves the NIC without iPXE's option ROM, so OVMF's own
# virtio driver and PXE client do the boot, as the box's firmware does with
# its own NIC.
if [[ "$netboot" == true ]]; then
    qemu_args+=(
        -netdev "user,id=net0,restrict=on,tftp=$esp,bootfile=EFI/BOOT/BOOTX64.EFI"
        -device "virtio-net-pci,netdev=net0,romfile="
    )
else
    qemu_args+=(-drive "format=raw,file=fat:rw:$esp")
fi

# ---- Run and report ---------------------------------------------------------
# The loader writes 0x10 (success), 0x11 (panic) or 0x12 (a CPU exception,
# or an interrupt nothing handles) to isa-debug-exit, and QEMU exits with
# (value << 1) | 1:
#
#   QEMU status  meaning                                  script status
#   33           the loader reported success              0
#   35           the loader panicked                      1
#   37           the guest faulted (its line says how)    3
#   0            the guest stopped without reporting:     2
#                power-off, reset, or a triple fault
#                (which -no-reboot turns into an exit,
#                unless QEMU_REBOOT=1)
#   124          still running after QEMU_TIMEOUT         124
timeout_s="${QEMU_TIMEOUT:-60}"
status=0
timeout --foreground "$timeout_s" qemu-system-x86_64 "${qemu_args[@]}" "$@" || status=$?

case "$status" in
    33) echo "qemu-run: PASS" >&2; exit 0 ;;
    35) echo "qemu-run: FAIL, the loader panicked" >&2; exit 1 ;;
    37) echo "qemu-run: FAIL, the guest took a fault (the line above says which)" >&2; exit 3 ;;
    0) echo "qemu-run: FAIL, the guest stopped without reporting (power-off, reset or triple fault)" >&2; exit 2 ;;
    124) echo "qemu-run: FAIL, no result after ${timeout_s} s (QEMU_TIMEOUT=0 waits forever)" >&2; exit 124 ;;
    *) echo "qemu-run: FAIL, QEMU exited with status $status" >&2; exit "$status" ;;
esac
