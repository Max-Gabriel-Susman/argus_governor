#!/usr/bin/env bash
# The KVM option: the node as a guest on the box's own Ubuntu, beside the
# gateway, instead of on the bare metal. deploy/governor-node.service runs it
# as
#
#     node-kvm.sh prepare     (as root, before the guest starts)
#     node-kvm.sh run         (as governor-node)
#
# and by hand, `node-kvm.sh print` shows the QEMU command line `run` would
# start, without starting it. `run --tcg` and `print --tcg` take TCG where
# there is no KVM, for checks only: the node's timing is KVM's to keep.
#
# The guest is the hardware image, built with the node's configuration
# embedded (GOVERNOR_NODE_CONFIG, the README's "The KVM option"), booted by
# OVMF from its ESP, read-only. It gets:
#   - the CPU model Denverton-v2, the Goldmont core of the box's Atom, named
#     and never `host` or `max`, with the invariant TSC added by default;
#   - one vCPU and 1 GiB of RAM: the node uses the boot CPU only;
#   - COM1 on this script's stdout, so the node's status line goes to the
#     journal;
#   - COM2, the field bus, and COM3, the gateway's link, at the addresses and
#     IRQs the box has (0x2F8 on IRQ 3, 0x3E8 on IRQ 7), each passed through
#     from a serial port of the host's, or a socket for checks and for a
#     gateway on the same machine;
#   - with NODE_NIC set, the box's second I210, the field network, passed
#     through with VFIO, so the guest drives it as the bare-metal node does
#     (docs/nic.md). The first I210 stays the host's, for the gateway.
# Any reset or power-off ends QEMU (-no-reboot), and systemd starts it again.
#
# Settings, from the environment (/etc/governor/node.env under systemd):
#   NODE_ESP        the ESP directory (default /opt/governor/node/esp)
#   NODE_COM2       the field bus: a serial device of the host's (default
#                   /dev/ttyS1), or tcp:HOST:PORT, a socket QEMU connects to
#   NODE_COM3       the gateway's link: a serial device (default
#                   /dev/ttyS2), or listen:HOST:PORT, a socket QEMU listens
#                   on for a gateway on this machine (--node tcp:HOST:PORT)
#   NODE_CPU_FLAGS  +feature or -feature words added to the model, comma
#                   separated (default +invtsc); never another model
#   NODE_STATE      where the firmware's variable store is copied (default
#                   $STATE_DIRECTORY, which systemd sets, or
#                   /var/lib/governor-node)
#   NODE_SYSFS_TTY  the host's tty class in sysfs, for `prepare` (default
#                   /sys/class/tty; another root for checks)
#   NODE_NIC        the PCI address of the I210 to pass through, as
#                   0000:BB:DD.F (default none: no network in the guest)
#   NODE_USER       who runs the guest, given the NIC's VFIO group in
#                   `prepare` (default governor-node)
#   NODE_SYSFS      sysfs, for `prepare`'s NIC steps (default /sys; another
#                   root for checks)
#   NODE_DEV_VFIO   where VFIO's group devices appear (default /dev/vfio)
#   NODE_MODPROBE   what loads vfio-pci (default modprobe; true for checks)
#   OVMF_CODE, OVMF_VARS  the firmware, as in scripts/qemu-run.sh
#
# `prepare` sets each passed-through port's receive FIFO to interrupt at
# every byte (rx_trig_bytes 1), so the host hands the guest bytes as they
# arrive rather than 8 or 14 at a time. The guest times RTU's silences from
# when bytes reach it, and a FIFO's worth arriving late reads as a gap inside
# a frame, which drops the frame. The README's "The KVM option" has the rest
# of what passthrough does to RTU's timing.
#
# With NODE_NIC, `prepare` also hands the NIC to vfio-pci, after checking
# what VFIO needs and what the box can't afford to lose (docs/nic.md, "The
# KVM option"): that the function is an I210 (or QEMU's igb, for checks);
# that it is in an IOMMU group, so the IOMMU is on; that every other
# device in its group is a PCI bridge, since VFIO hands a guest the whole
# group and the gateway's own I210 must never go with it; and that the host
# hasn't brought its interface up, so a wrong address can't cut the
# gateway's network. It then unbinds the host's driver, sets the function's
# driver_override to vfio-pci, has the kernel probe it, and gives the
# group's device to NODE_USER.

set -euo pipefail

fail() {
    printf 'node-kvm: %s\n' "$*" >&2
    exit 2
}

action="${1:-}"
shift || true
tcg=false
while [[ $# -gt 0 ]]; do
    case "$1" in
        --tcg) tcg=true ;;
        *) fail "unknown argument: $1 (usage: node-kvm.sh prepare|run|print [--tcg])" ;;
    esac
    shift
done
case "$action" in
    prepare | run | print) ;;
    *) fail "usage: node-kvm.sh prepare|run|print [--tcg]" ;;
esac

esp="${NODE_ESP:-/opt/governor/node/esp}"
com2="${NODE_COM2:-/dev/ttyS1}"
com3="${NODE_COM3:-/dev/ttyS2}"
cpu_flags="${NODE_CPU_FLAGS-+invtsc}"
state="${NODE_STATE:-${STATE_DIRECTORY:-/var/lib/governor-node}}"
sysfs_tty="${NODE_SYSFS_TTY:-/sys/class/tty}"
nic="${NODE_NIC:-}"
node_user="${NODE_USER:-governor-node}"
sysfs="${NODE_SYSFS:-/sys}"
dev_vfio="${NODE_DEV_VFIO:-/dev/vfio}"
modprobe="${NODE_MODPROBE:-modprobe}"

if [[ -n "$nic" && ! "$nic" =~ ^[0-9a-f]{4}:[0-9a-f]{2}:[01][0-9a-f]\.[0-7]$ ]]; then
    fail "NODE_NIC is a PCI address in lower case, as 0000:02:00.0, not: $nic"
fi

# A serial device of the host's: /dev/ttyS<n>, /dev/ttyUSB<n>, or a stable
# name under /dev/serial/by-id. Nothing QEMU could read as an option.
is_device() {
    [[ "$1" =~ ^/dev/(ttyS[0-9]+|ttyUSB[0-9]+|serial/by-id/[A-Za-z0-9_.:-]+)$ ]]
}
# HOST:PORT, with an IPv4 address or a name, and nothing else.
is_address() {
    [[ "$1" =~ ^[A-Za-z0-9.-]+:[0-9]{1,5}$ ]]
}

# The chardev for one port. $1 the port's name, $2 its setting, $3 the
# socket form it may take instead of a device (tcp or listen).
chardev() {
    local name="$1" setting="$2" socket="$3"
    if is_device "$setting"; then
        printf 'serial,id=%s,path=%s' "$name" "$setting"
    elif [[ "$setting" == "$socket":* ]] && is_address "${setting#"$socket":}"; then
        local address="${setting#"$socket":}"
        local host="${address%:*}" port="${address##*:}"
        if [[ "$socket" == tcp ]]; then
            printf 'socket,id=%s,host=%s,port=%s,reconnect=1' "$name" "$host" "$port"
        else
            printf 'socket,id=%s,host=%s,port=%s,server=on,wait=off' "$name" "$host" "$port"
        fi
    else
        return 1
    fi
}

com2_dev=$(chardev com2 "$com2" tcp) ||
    fail "NODE_COM2 is a serial device (/dev/ttyS1, /dev/ttyUSB0, /dev/serial/by-id/...) or tcp:HOST:PORT, not: $com2"
com3_dev=$(chardev com3 "$com3" listen) ||
    fail "NODE_COM3 is a serial device (/dev/ttyS2, /dev/ttyUSB0, /dev/serial/by-id/...) or listen:HOST:PORT, not: $com3"
if is_device "$com2" && is_device "$com3" && [[ "$(realpath -m "$com2")" == "$(realpath -m "$com3")" ]]; then
    fail "NODE_COM2 and NODE_COM3 are the same port: $com2"
fi

# Hands the NIC to vfio-pci (the header says what it checks first).
prepare_nic() {
    local dev="$sysfs/bus/pci/devices/$nic"
    [[ -d "$dev" ]] || fail "NODE_NIC: no PCI function $nic ($dev)"
    local vendor device
    vendor=$(cat "$dev/vendor")
    device=$(cat "$dev/device")
    case "$vendor:$device" in
        0x8086:0x1533) ;;
        0x8086:0x10c9) ;;
        *) fail "NODE_NIC: $nic is $vendor:$device, not an I210 (0x8086:0x1533) or QEMU's igb (0x8086:0x10c9)" ;;
    esac
    [[ -e "$dev/iommu_group" ]] ||
        fail "NODE_NIC: $nic is in no IOMMU group, so the IOMMU is off: turn on VT-d in the firmware's setup and boot Linux with intel_iommu=on"
    local group
    group=$(basename "$(realpath -m "$dev/iommu_group")")
    local member others=()
    for member in "$dev/iommu_group/devices/"*; do
        member=$(basename "$member")
        [[ "$member" == "$nic" ]] && continue
        local class
        class=$(cat "$sysfs/bus/pci/devices/$member/class")
        if [[ "$class" == 0x0604* ]]; then
            continue
        fi
        others+=("$member ($class)")
    done
    if [[ ${#others[@]} -gt 0 ]]; then
        fail "NODE_NIC: $nic shares IOMMU group $group with ${others[*]}, which VFIO would take from the host too"
    fi
    local net
    for net in "$dev/net/"*; do
        [[ -e "$net/operstate" ]] || continue
        if [[ "$(cat "$net/operstate")" != down ]]; then
            fail "NODE_NIC: the host has $nic up as $(basename "$net"); leave the field network's port unconfigured in netplan"
        fi
    done
    "$modprobe" vfio-pci || fail "can't load vfio-pci"
    local driver=""
    [[ -e "$dev/driver" ]] && driver=$(basename "$(realpath -m "$dev/driver")")
    if [[ "$driver" != vfio-pci ]]; then
        echo vfio-pci >"$dev/driver_override" || fail "can't set $nic's driver_override"
        if [[ -n "$driver" ]]; then
            echo "$nic" >"$dev/driver/unbind" || fail "can't unbind $nic from $driver"
        fi
        echo "$nic" >"$sysfs/bus/pci/drivers_probe" || fail "the kernel wouldn't probe $nic"
    fi
    local waited=0
    until [[ -e "$dev_vfio/$group" ]]; do
        ((waited < 50)) || fail "$dev_vfio/$group never appeared: is vfio-pci bound to $nic?"
        sleep 0.1
        waited=$((waited + 1))
    done
    chown "$node_user" "$dev_vfio/$group" || fail "can't give $dev_vfio/$group to $node_user"
    local was=""
    [[ -n "$driver" && "$driver" != vfio-pci ]] && was=", taken from $driver"
    echo "node-kvm: $nic ($vendor:$device$was) is bound to vfio-pci, alone in IOMMU group $group but for bridges, and $dev_vfio/$group belongs to $node_user"
}

if [[ "$action" == prepare ]]; then
    # Only ports of the host's own 16550s have a receive trigger to set; a
    # USB adapter or a socket has none.
    for setting in "$com2" "$com3"; do
        is_device "$setting" || continue
        tty=$(basename "$(realpath -m "$setting")")
        trigger="$sysfs_tty/$tty/rx_trig_bytes"
        if [[ ! -e "$trigger" ]]; then
            echo "node-kvm: $setting has no receive trigger to set ($trigger); left as it is" >&2
            continue
        fi
        echo 1 >"$trigger" || fail "can't set $trigger to 1"
        echo "node-kvm: $setting's receive FIFO now interrupts at $(cat "$trigger") byte"
    done
    [[ -n "$nic" ]] && prepare_nic
    exit 0
fi

if [[ ! -f "$esp/EFI/BOOT/BOOTX64.EFI" ]]; then
    fail "$esp has no EFI/BOOT/BOOTX64.EFI: build the hardware image with GOVERNOR_NODE_CONFIG and copy its esp/ there"
fi
[[ "$esp" != *,* ]] || fail "$esp has a comma in its path, which QEMU can't take"

# The firmware: Ubuntu's ovmf package, the build without Secure Boot and its
# empty variable store, from the same pair.
if [[ -z "${OVMF_CODE:-}" || -z "${OVMF_VARS:-}" ]]; then
    for suffix in _4M ""; do
        if [[ -f "/usr/share/OVMF/OVMF_CODE$suffix.fd" && -f "/usr/share/OVMF/OVMF_VARS$suffix.fd" ]]; then
            OVMF_CODE="/usr/share/OVMF/OVMF_CODE$suffix.fd"
            OVMF_VARS="/usr/share/OVMF/OVMF_VARS$suffix.fd"
            break
        fi
    done
fi
[[ -f "${OVMF_CODE:-}" && -f "${OVMF_VARS:-}" ]] || fail "OVMF firmware not found: sudo apt install ovmf"

cpu=Denverton-v2
if [[ -n "$cpu_flags" ]]; then
    [[ "$cpu_flags" =~ ^[+-][a-z0-9_.-]+(,[+-][a-z0-9_.-]+)*$ ]] ||
        fail "NODE_CPU_FLAGS takes +feature or -feature words separated by commas, not: $cpu_flags"
    cpu+=",$cpu_flags"
fi
if [[ "$tcg" == true ]]; then
    accel=tcg
    # TCG drops the features it can't emulate either way; check=off only
    # stops it warning about each.
    cpu+=",check=off"
elif [[ -r /dev/kvm && -w /dev/kvm ]]; then
    accel=kvm
else
    fail "/dev/kvm isn't usable here: the KVM option needs KVM (and the unit's user in the kvm group)"
fi

vars="$state/OVMF_VARS.fd"
qemu_args=(
    -nodefaults
    -machine q35
    -accel "$accel"
    -cpu "$cpu"
    -smp 1
    -m 1G
    -drive "if=pflash,format=raw,unit=0,readonly=on,file=$OVMF_CODE"
    -drive "if=pflash,format=raw,unit=1,file=$vars"
    -drive "format=raw,snapshot=on,file=fat:$esp"
    -display none
    -no-reboot
    -chardev "stdio,id=com1,signal=off"
    -device "isa-serial,index=0,iobase=0x3f8,irq=4,chardev=com1"
    -chardev "$com2_dev"
    -device "isa-serial,index=1,iobase=0x2f8,irq=3,chardev=com2"
    -chardev "$com3_dev"
    -device "isa-serial,index=2,iobase=0x3e8,irq=7,chardev=com3"
)
if [[ -n "$nic" ]]; then
    # On a root port of its own, as the box has it behind one, so the guest
    # finds it on PCI Express with MSI.
    qemu_args+=(
        -device "pcie-root-port,id=nic-port,chassis=1,slot=1"
        -device "vfio-pci,host=$nic,bus=nic-port"
    )
fi

if [[ "$action" == print ]]; then
    printf '%q ' qemu-system-x86_64 "${qemu_args[@]}"
    echo
    exit 0
fi

# A fresh variable store each start, as in scripts/qemu-run.sh: no boot
# entries carried over, so every start is the firmware's first.
install -d -m 700 "$state"
install -m 600 "$OVMF_VARS" "$vars"
exec qemu-system-x86_64 "${qemu_args[@]}"
