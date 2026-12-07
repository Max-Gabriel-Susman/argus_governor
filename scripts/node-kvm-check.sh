#!/usr/bin/env bash
# Checks the KVM option's launch script, deploy/node-kvm.sh, without KVM:
#
#     scripts/node-kvm-check.sh
#
#   1. it refuses what it must: a CPU model in place of +feature words, a
#      port setting that isn't a serial device or the socket form that port
#      takes, the same port twice, and, where /dev/kvm isn't usable, a start
#      without --tcg;
#   2. the QEMU command line it prints: the named CPU model and no other,
#      one vCPU, no reboot, the ESP behind a throwaway overlay, and COM2 and
#      COM3 passed through from /dev/ttyS1 and /dev/ttyS2 at the box's
#      addresses and IRQs (0x2F8 on IRQ 3, 0x3E8 on IRQ 7);
#   3. `prepare` sets each passed-through port's rx_trig_bytes to 1, in a
#      stand-in for sysfs, and leaves a port without one alone;
#   4. the hardware image, built with a node configuration, boots through
#      `run --tcg` with COM3 as a socket, and a gateway with --node tcp:
#      hears the node's first telemetry. Then the release images are built
#      again without the configuration, as the rest of CI expects them.
#
# What it can't check: KVM itself, and a real serial port's timing (the
# README's "The KVM option", and the checkoff list).

set -euo pipefail
cd "$(dirname "$0")/.."

target="${CARGO_TARGET_DIR:-target}"
script=deploy/node-kvm.sh
work=$(mktemp -d)
pids=()
cleanup() {
    for pid in "${pids[@]}"; do kill "$pid" 2>/dev/null || true; done
    rm -rf "$work"
}
trap cleanup EXIT

fail() {
    printf 'node-kvm-check: FAIL: %s\n' "$*" >&2
    exit 1
}

# A stand-in ESP for the printed command lines; the boot below uses a real one.
mkdir -p "$work/fake-esp/EFI/BOOT"
: >"$work/fake-esp/EFI/BOOT/BOOTX64.EFI"
base=(env -u NODE_COM2 -u NODE_COM3 -u NODE_CPU_FLAGS NODE_ESP="$work/fake-esp" NODE_STATE="$work/state")

# ---- 1. Refusals --------------------------------------------------------------
refuse() {
    local why="$1"
    shift
    if out=$("${base[@]}" "$@" 2>&1); then
        fail "it took $why: $out"
    fi
}
refuse "a CPU model for the flags" NODE_CPU_FLAGS=host "$script" print --tcg
refuse "max for the flags" NODE_CPU_FLAGS=max "$script" print --tcg
refuse "a model after the flags" NODE_CPU_FLAGS="+invtsc,host" "$script" print --tcg
refuse "another option in the flags" NODE_CPU_FLAGS="+invtsc -cpu max" "$script" print --tcg
refuse "an option after COM2's device" NODE_COM2="/dev/ttyS1,logfile=$work/x" "$script" print --tcg
refuse "a file for COM2" NODE_COM2=/etc/passwd "$script" print --tcg
refuse "a listening socket for COM2" NODE_COM2=listen:127.0.0.1:1510 "$script" print --tcg
refuse "a socket QEMU connects to for COM3" NODE_COM3=tcp:127.0.0.1:1511 "$script" print --tcg
refuse "a socket address with an option in it" NODE_COM3="listen:127.0.0.1:1511,server=off" "$script" print --tcg
refuse "the same port for COM2 and COM3" NODE_COM2=/dev/ttyS2 NODE_COM3=/dev/ttyS2 "$script" print --tcg
refuse "an unknown action" "$script" start
refuse "an unknown argument" "$script" print --kvm
refuse "a missing ESP" NODE_ESP="$work/nothing" "$script" print --tcg
if [[ -r /dev/kvm && -w /dev/kvm ]]; then
    "${base[@]}" "$script" print | grep -q -- '-accel kvm' || fail "with /dev/kvm usable, print didn't ask for KVM"
    kvm="it asks for KVM"
else
    refuse "a start without KVM or --tcg" "$script" print
    kvm="without /dev/kvm it refuses to start unless --tcg"
fi
echo "node-kvm-check: it refuses 13 settings it must, and $kvm"

# ---- 2. The command line ------------------------------------------------------
# printf %q escapes the commas; take them back for the checks.
line=$("${base[@]}" "$script" print --tcg | sed 's/\\,/,/g')
words=$(tr ' ' '\n' <<<"$line")
cpus=$(grep -c -x -- '-cpu' <<<"$words" || true)
[[ "$cpus" == 1 ]] || fail "the command line has $cpus -cpu options: $line"
cpu=$(grep -A1 -x -- '-cpu' <<<"$words" | tail -n 1)
[[ "$cpu" == "Denverton-v2,+invtsc,check=off" ]] || fail "the CPU is $cpu, not Denverton-v2 with the invariant TSC"
for word in host max; do
    ! grep -qw -- "$word" <<<"$cpu" || fail "the CPU names $word: $cpu"
done
for want in '-smp 1' '-no-reboot' '-nodefaults' 'snapshot=on,file=fat:' \
    '-chardev serial,id=com2,path=/dev/ttyS1' '-device isa-serial,index=1,iobase=0x2f8,irq=3,chardev=com2' \
    '-chardev serial,id=com3,path=/dev/ttyS2' '-device isa-serial,index=2,iobase=0x3e8,irq=7,chardev=com3'; do
    grep -qF -- "$want" <<<"$line" || fail "the command line has no '$want': $line"
done
sockets=$("${base[@]}" NODE_COM2=tcp:127.0.0.1:1510 NODE_COM3=listen:127.0.0.1:1511 "$script" print --tcg | sed 's/\\,/,/g')
grep -qF 'socket,id=com2,host=127.0.0.1,port=1510,reconnect=1' <<<"$sockets" || fail "COM2 as tcp: isn't a socket QEMU connects to: $sockets"
grep -qF 'socket,id=com3,host=127.0.0.1,port=1511,server=on,wait=off' <<<"$sockets" || fail "COM3 as listen: isn't a socket QEMU listens on: $sockets"
echo "node-kvm-check: the command line names $cpu, one vCPU, no reboot, and COM2 and COM3 at 0x2f8 (IRQ 3) and 0x3e8 (IRQ 7)"

# ---- 3. prepare ---------------------------------------------------------------
for tty in ttyS1 ttyS2; do
    mkdir -p "$work/sysfs/$tty"
    echo 14 >"$work/sysfs/$tty/rx_trig_bytes"
done
"${base[@]}" NODE_SYSFS_TTY="$work/sysfs" "$script" prepare >"$work/prepare.log" 2>&1 ||
    fail "prepare failed: $(cat "$work/prepare.log")"
for tty in ttyS1 ttyS2; do
    [[ "$(cat "$work/sysfs/$tty/rx_trig_bytes")" == 1 ]] || fail "prepare left $tty's rx_trig_bytes at $(cat "$work/sysfs/$tty/rx_trig_bytes")"
done
echo 14 >"$work/sysfs/ttyS2/rx_trig_bytes"
"${base[@]}" NODE_SYSFS_TTY="$work/sysfs" NODE_COM2=/dev/ttyUSB0 NODE_COM3=listen:127.0.0.1:1511 "$script" prepare \
    >"$work/prepare.log" 2>&1 || fail "prepare failed with a USB adapter and a socket: $(cat "$work/prepare.log")"
grep -q "has no receive trigger" "$work/prepare.log" || fail "prepare didn't say the USB adapter has no trigger: $(cat "$work/prepare.log")"
[[ "$(cat "$work/sysfs/ttyS2/rx_trig_bytes")" == 14 ]] || fail "prepare touched ttyS2, which wasn't passed through"
echo "node-kvm-check: prepare sets the ports' receive trigger to 1 byte, and leaves alone what isn't passed through"

# ---- 4. A boot ----------------------------------------------------------------
cargo run --quiet -p governor_node --features json --bin node-config -- --out "$work/node.bin" >/dev/null
GOVERNOR_NODE_CONFIG="$work/node.bin" cargo xtask build --release >"$work/build.log" 2>&1 ||
    { cat "$work/build.log" >&2; fail "the hardware image didn't build with a node configuration"; }
cp -r "$target/boot/hardware/release/esp" "$work/esp"
cargo build --quiet -p governor_gateway
port=$(python3 -I -c 'import socket; s = socket.socket(); s.bind(("127.0.0.1", 0)); print(s.getsockname()[1])')
NODE_ESP="$work/esp" NODE_STATE="$work/state" NODE_COM2=tcp:127.0.0.1:9 NODE_COM3="listen:127.0.0.1:$port" \
    "$script" run --tcg </dev/null >"$work/com1.log" 2>&1 &
pids+=($!)
"$target/debug/governor_gateway" --uplink json --upstream 127.0.0.1:9 --site kvm-check --store "$work/telemetry.db" \
    --node "tcp:127.0.0.1:$port" >"$work/gateway.log" 2>&1 &
pids+=($!)
answered=false
for _ in $(seq 120); do
    if grep -q "the node answered: starting the uplink" "$work/gateway.log"; then
        answered=true
        break
    fi
    sleep 1
done
for pid in "${pids[@]}"; do kill "$pid" 2>/dev/null || true; done
wait 2>/dev/null || true
pids=()
if [[ "$answered" != true ]]; then
    tail -n 20 "$work/com1.log" >&2
    tail -n 5 "$work/gateway.log" >&2
    fail "the gateway never heard the node booted through node-kvm.sh"
fi
grep -q "^The node runs: .*the gateway's link on COM3 at 0x3e8 (IRQ 7)" "$work/com1.log" ||
    fail "the node's line doesn't put the gateway's link on COM3 at 0x3e8: $(grep 'The node' "$work/com1.log")"
cargo xtask build --release >"$work/build.log" 2>&1 ||
    { cat "$work/build.log" >&2; fail "the release images didn't build again without the configuration"; }
echo "node-kvm-check: the hardware image with a node configuration boots through node-kvm.sh under TCG, and the gateway hears the node on COM3"
echo "node-kvm-check: PASS"
