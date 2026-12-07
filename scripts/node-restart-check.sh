#!/usr/bin/env bash
# Checks in QEMU, under TCG, that the gateway can have the node start again,
# and that only a request for the node's current start counts
# (docs/register-map.md, the restart request):
#
#     scripts/node-restart-check.sh
#
#   1. the QEMU image, with a node configuration and a kernel in slot a of
#      its medium, boots and runs the node; the gateway, over COM3 as a TCP
#      socket, writes a health file whose node part names the node's boot
#      nonce and says it runs slot a at the version it was signed with;
#   2. a request in the --node-restart file for another nonce is taken from
#      the file, recorded as stale in the health file, and sent nowhere: the
#      node keeps running;
#   3. a request with the node's own nonce: the node answers it, says so on
#      COM1, resets through the FADT's reset register and boots again, slot a
#      once more, and the gateway, seeing a new nonce, stops (systemd starts
#      it again on the box);
#   4. a gateway started again reads the new start: another nonce, slot a.
#
# QEMU runs with QEMU_REBOOT=1, so the reset reboots the guest as the box's
# does rather than ending the run.
#
# QEMU's socket serial port hands the guest 16 bytes, its FIFO, and the rest
# of a frame only when its main loop next wakes, which under TCG can come
# later than the 1.5 characters a gap inside an RTU frame may last. The
# restart request is 19 bytes, so the node sometimes drops all of the
# gateway's tries as broken frames, which the box's UART, fed at the line's
# own pace, doesn't. As the updater does, step 3 asks again when the health
# file says a request went unanswered, up to 5 requests, and says how many
# it took. What it can't check: the box's own reset
# path (its FADT's register, or the chipset's port), which the checkoff list
# has.

set -euo pipefail
cd "$(dirname "$0")/.."

target="${CARGO_TARGET_DIR:-target}"
esp="$target/boot/qemu/debug/esp"
kernel="$target/boot/qemu/debug/kernel.elf"
work=$(mktemp -d)
pids=()
qemu_pid=
cleanup() {
    for pid in "${pids[@]}"; do kill "$pid" 2>/dev/null || true; done
    # QEMU runs under qemu-run.sh and timeout, in a process group of its own
    # (setsid), so the whole group goes: killing qemu-run.sh alone would
    # leave QEMU running after the check, slowing every check after it.
    if [[ -n "$qemu_pid" ]]; then
        kill -KILL -- "-$qemu_pid" 2>/dev/null || true
    fi
    wait 2>/dev/null || true
    rm -rf "$work"
}
trap cleanup EXIT
trap 'exit 130' INT TERM

say() {
    printf 'node-restart-check: %s\n' "$*"
}

fail() {
    printf 'node-restart-check: FAIL: %s\n' "$*" >&2
    if [[ -f "$work/com1.raw" ]]; then
        echo "--- COM1, the last lines:" >&2
        sed 's/\x1b\[[0-9;?]*[a-zA-Z]//g; s/\r//g' "$work/com1.raw" | tail -n 20 >&2
    fi
    for log in "$work"/gateway-*.log; do
        [[ -f "$log" ]] || continue
        echo "--- $(basename "$log"), the last lines:" >&2
        tail -n 10 "$log" >&2
    done
    exit 1
}

[[ -f "$esp/EFI/BOOT/BOOTX64.EFI" && -f "$kernel" ]] ||
    fail "the check needs the QEMU image: cargo xtask build"

# The medium: the image, with the same kernel signed into slot a.
cp -r "$esp" "$work/medium"
mkdir -p "$work/medium/governor/a"
cargo xtask sign-kernel --kernel "$kernel" --version 0.9.7-a --security-version 1 \
    --slot "$work/medium/governor/a" >"$work/sign.log" 2>&1 ||
    { cat "$work/sign.log" >&2; fail "xtask couldn't sign slot a"; }
echo a >"$work/medium/governor/try"
cargo run --quiet -p governor_node --features json --bin node-config -- --out "$work/node.bin" >/dev/null
cargo build --quiet -p governor_gateway
gateway="$target/debug/governor_gateway"

com1() { # COM1 so far, without the firmware's escapes
    sed 's/\x1b\[[0-9;?]*[a-zA-Z]//g; s/\r//g' "$work/com1.raw"
}

# A field of the health file's node part, or nothing yet.
node_field() { # <python expression on n, the node part>
    python3 -I - "$work/health.json" "$1" <<'EOF' 2>/dev/null || true
import json, sys
try:
    n = json.load(open(sys.argv[1]))["node"]
    print(eval(sys.argv[2], {"n": n}))
except Exception:
    pass
EOF
}

wait_for() { # <seconds> <what> <command...>
    local seconds="$1" what="$2"
    shift 2
    for _ in $(seq "$seconds"); do
        if "$@"; then
            return 0
        fi
        sleep 1
    done
    fail "$what"
}

port=$(python3 -I -c 'import socket; s = socket.socket(); s.bind(("127.0.0.1", 0)); print(s.getsockname()[1])')
QEMU_REBOOT=1 QEMU_TIMEOUT=0 setsid scripts/qemu-run.sh --tcg "$work/medium" \
    -fw_cfg "name=opt/governor/node,file=$work/node.bin" \
    -chardev null,id=com2 -device isa-serial,chardev=com2,index=1,iobase=0x2f8,irq=3 \
    -chardev "socket,id=com3,host=127.0.0.1,port=$port,server=on,wait=off" \
    -device isa-serial,chardev=com3,index=2,iobase=0x3e8,irq=7 \
    </dev/null >"$work/com1.raw" 2>&1 &
qemu_pid=$!

start_gateway() { # <log name>
    rm -f "$work/health.json"
    "$gateway" --uplink json --upstream 127.0.0.1:9 --site restart-check --store "$work/telemetry.db" \
        --node "tcp:127.0.0.1:$port" --health "$work/health.json" --node-restart "$work/restart" \
        >"$work/$1.log" 2>&1 &
    gateway_pid=$!
    pids+=("$gateway_pid")
}

say "1. the node runs slot a, and the gateway's health file says so"
start_gateway gateway-1
booted() { [[ "$(node_field 'n["boot"]["source"] + " " + n["boot"]["version"]')" == "a 0.9.7-a" ]]; }
wait_for 240 "the health file never said the node runs slot a at 0.9.7-a" booted
first=$(node_field 'n["boot_nonce"]')
[[ "$first" =~ ^[0-9a-f]{16}$ ]] || fail "the health file's boot nonce is $first, not 16 hex digits"
com1 | grep -Fqx "This kernel is slot a: version 0.9.7-a, security version 1, security floor 0" ||
    fail "COM1 doesn't say slot a booted"
say "   the node's boot nonce is $first, from slot a, version 0.9.7-a"

say "2. a request for another start is dropped as stale"
other=$(printf '%016x' $(((16#$first + 1) & 0x1fffffffffffff)))
echo "$other" >"$work/restart"
stale() { [[ ! -e "$work/restart" && "$(node_field 'n["restart"]["boot_nonce"] + " " + n["restart"]["outcome"]')" == "$other stale" ]]; }
wait_for 10 "the gateway didn't take the request for $other as stale" stale
sleep 3
kill -0 "$gateway_pid" 2>/dev/null || fail "the gateway stopped after a stale request"
[[ "$(node_field 'n["boot_nonce"]')" == "$first" ]] || fail "the node started again after a stale request"
! com1 | grep -q "The gateway asked for a restart" || fail "the node reset after a stale request"
say "   taken from the file, recorded as stale, and the node still runs as $first"

say "3. a request with the node's own nonce: it resets and boots again"
reset_line() { com1 | grep -q "^The gateway asked for a restart: resetting through "; }
outcome() { node_field 'n["restart"]["boot_nonce"] + " " + n["restart"]["outcome"]'; }
requests=0
while ! reset_line; do
    ((requests < 5)) || fail "the node never reset after 5 requests: $(outcome)"
    requests=$((requests + 1))
    echo "$first" >"$work/restart"
    taken=false
    for _ in $(seq 20); do
        sleep 1
        reset_line && break
        # The outcome counts from the second after the gateway took the file.
        [[ "$taken" == true && "$(outcome)" == "$first unanswered" ]] && break
        [[ -e "$work/restart" ]] || taken=true
    done
done
say "   it took $requests request(s) from the file"
com1 | grep "^The gateway asked for a restart" | sed 's/^/    /'
gateway_stopped() { ! kill -0 "$gateway_pid" 2>/dev/null; }
wait_for 240 "the gateway didn't stop when the node started again" gateway_stopped
status=0
wait "$gateway_pid" || status=$?
[[ "$status" != 0 ]] || fail "the gateway stopped with status 0 when the node started again"
grep -q "the node started again: stopping, to start again with it" "$work/gateway-1.log" ||
    fail "the gateway didn't say why it stopped"
grep -q "the node took the restart request" "$work/gateway-1.log" ||
    fail "the gateway didn't log that the node took the request"
twice() { [[ "$(com1 | grep -Fcx "This kernel is slot a: version 0.9.7-a, security version 1, security floor 0")" -ge 2 ]]; }
wait_for 60 "COM1 doesn't show slot a booting a second time" twice
say "   the node took it, reset, and booted slot a again; the gateway stopped (status $status), as it does when the node starts again"

say "4. a gateway started again reads the new start"
start_gateway gateway-2
again() { [[ "$(node_field 'n["boot"]["source"]')" == "a" ]]; }
wait_for 120 "the second gateway's health file never named the node's start" again
second=$(node_field 'n["boot_nonce"]')
[[ "$second" =~ ^[0-9a-f]{16}$ && "$second" != "$first" ]] ||
    fail "the node's nonce after the restart is $second, against $first before"
say "   the node's boot nonce is now $second, from slot a"
say "PASS"
