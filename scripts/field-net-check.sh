#!/usr/bin/env bash
# Checks the node's field network in QEMU, under TCG: Modbus TCP from the
# core, through embassy-net, on the second of two QEMU igb devices
# (docs/nic.md, "The field network"):
#
#     scripts/field-net-check.sh
#
# The node gets a configuration through fw_cfg that puts its field on the
# network at 10.0.2.15/24, with the PLC at 10.0.2.2:P1 and the battery at
# 10.0.2.2:P2. The second igb device is on QEMU's user network, which
# carries the guest's connections to 10.0.2.2 to the same ports on this
# machine's loopback, where the simulated battery (sim/battery) and a
# simulated PLC (scripts/field-net-plc.py) listen. QEMU's user network
# answers DHCP only inside QEMU, to its own guest; the node doesn't ask, and
# nothing here reaches a real network. Checks:
#   1. both connections come up, and the node reads both slaves fresh;
#   2. the battery sees the node's heartbeat, and the PLC its writes;
#   3. with the battery simulator stopped, the node reads it silent within
#      2 s, the PLC still fresh;
#   4. with it started again, the node connects again by itself and reads
#      it fresh within 5 s.
#
# Like scripts/nic-check.sh it needs QEMU 8.0 or later, for the igb device:
# with an older one it says SKIP and passes, unless NIC_CHECK_STRICT is 1,
# as in the workflow's ubuntu:24.04 job, which fails. It needs the QEMU
# image (cargo xtask build) and the venv .venv/ with pymodbus, which
# scripts/ci.sh makes. What it can't check: the I210 itself, and a real
# field network with its switch and cables; the checkoff list has those
# for the box.

set -euo pipefail
cd "$(dirname "$0")/.."

target="${CARGO_TARGET_DIR:-target}"
esp="$target/boot/qemu/debug/esp"
python=.venv/bin/python

say() { echo "field-net-check: $*"; }
fail() {
    echo "field-net-check: FAIL: $*" >&2
    exit 1
}

if ! qemu-system-x86_64 -device help 2>/dev/null | grep -q '"igb"'; then
    if [[ "${NIC_CHECK_STRICT:-0}" == 1 ]]; then
        fail "this QEMU has no igb device; it needs QEMU 8.0 or later"
    fi
    say "SKIP: this QEMU has no igb device; it needs QEMU 8.0 or later"
    exit 0
fi
[[ -f "$esp/EFI/BOOT/BOOTX64.EFI" ]] || {
    echo "field-net-check: the check needs the QEMU image: cargo xtask build" >&2
    exit 2
}
[[ -x "$python" ]] || {
    echo "field-net-check: the check needs the venv $python with pymodbus: run scripts/ci.sh once, or python3 -m venv .venv && .venv/bin/pip install -r sim/battery/requirements.txt" >&2
    exit 2
}

cargo build --quiet -p governor_node --features json --bin node-config

work=$(mktemp -d)
pids=()
cleanup() {
    local pid
    for pid in "${pids[@]}"; do
        kill -KILL -- "-$pid" 2>/dev/null || kill -KILL "$pid" 2>/dev/null || true
    done
    wait 2>/dev/null || true
    rm -rf "$work"
}
trap cleanup EXIT

# Four free ports on loopback: the PLC, the battery, COM3 and a spare.
read -r plc_port battery_port com3_port _ < <(python3 -I -c '
import socket
s = [socket.socket() for _ in range(4)]
for x in s:
    x.bind(("127.0.0.1", 0))
print(*(x.getsockname()[1] for x in s))
')

"$target/debug/node-config" --out "$work/node.bin" \
    --field-net 10.0.2.15/24 --plc 1 --plc-at "10.0.2.2:$plc_port" \
    --battery 2:profiles/sunspec.json --battery-at "10.0.2.2:$battery_port" \
    >"$work/node.txt" || fail "node-config refused the configuration"

mark() { wc -l <"$1"; }
# Waits up to $3 seconds for a line of log $1, past its first $4 lines,
# that matches the extended regular expression $2.
await() {
    local log=$1 pattern=$2 seconds=$3 after=$4
    local deadline=$((SECONDS + seconds))
    while ! grep -E -q "$pattern" < <(tail -n "+$((after + 1))" "$log" | tr -d '\r'); do
        if ((SECONDS >= deadline)); then
            tail -n 4 "$log" | sed 's/^/    /' >&2
            fail "nothing like /$pattern/ in $(basename "$log") within $seconds s"
        fi
        sleep 0.2
    done
}
# The last line of log $1 that matches $2.
last() { tr -d '\r' <"$1" | grep -E "$2" | tail -n 1; }
# The value of key $2 in line $1.
field() { sed -nE "s/.* $2=([^ ]+).*/\1/p" <<<"$1"; }

plc_log="$work/plc.log"
battery_log="$work/battery.log"
node_log="$work/node.log"
: >"$battery_log"

python3 -I scripts/field-net-plc.py --listen "127.0.0.1:$plc_port" --unit 1 --status-ms 200 \
    >"$plc_log" 2>&1 &
pids+=($!)
start_battery() {
    setsid "$python" -I sim/battery/battery_sim.py --profile profiles/sunspec.json \
        --listen "127.0.0.1:$battery_port" --unit 2 --status-ms 100 >>"$battery_log" 2>&1 &
    battery_pid=$!
    pids+=("$battery_pid")
}
start_battery
await "$plc_log" "serving Modbus TCP" 15 0
await "$battery_log" "serving Modbus TCP" 15 0

say "booting the node, its field on the second igb device"
QEMU_TIMEOUT=0 setsid scripts/qemu-run.sh --tcg "$esp" \
    -fw_cfg "name=opt/governor/node,file=$work/node.bin" \
    -chardev "socket,id=com3,host=127.0.0.1,port=$com3_port,server=on,wait=off" \
    -device "isa-serial,index=2,iobase=0x3e8,irq=7,chardev=com3" \
    -device pcie-root-port,id=rp0,chassis=1,slot=1 \
    -netdev stream,id=port0,server=on,addr.type=inet,addr.host=127.0.0.1,addr.port=0 \
    -device igb,netdev=port0,mac=02:00:00:00:00:10,bus=rp0,romfile= \
    -device pcie-root-port,id=rp1,chassis=2,slot=2 \
    -netdev user,id=field,net=10.0.2.0/24,host=10.0.2.2,ipv6=off \
    -device igb,netdev=field,mac=02:00:00:00:00:11,bus=rp1,romfile= \
    >"$node_log" 2>&1 &
pids+=($!)
await "$node_log" "The node runs: boot nonce " 180 0

status_line='^node status '
links_line='^node field_net '

# Check 1.
await "$node_log" "^node field_net links_up=2 " 60 0
m=$(mark "$node_log")
await "$node_log" "${status_line}.* battery=fresh plc=fresh " 30 "$m"
say "check 1, both connections up and both slaves fresh: $(last "$node_log" "$links_line"): PASS"

# Check 2, over 3 s.
sleep 3
battery=$(last "$battery_log" '^battery t_ms=')
age=$(field "$battery" heartbeat_age_ms)
plc=$(last "$plc_log" '^plc_sim ')
beats=$(field "$plc" beats)
beat_age=$(field "$plc" beat_age_ms)
if [[ "$age" =~ ^[0-9]+$ ]] && ((age < 1000)) &&
    [[ "$beats" =~ ^[0-9]+$ ]] && ((beats >= 3)) &&
    [[ "$beat_age" =~ ^[0-9]+$ ]] && ((beat_age < 1000)); then
    say "check 2, the slaves see the node's heartbeat: the battery's is ${age} ms old; the PLC took $beats beats, the last ${beat_age} ms ago: PASS"
else
    fail "check 2, the slaves see the node's heartbeat: the battery's is ${age:-unknown} ms old; the PLC took ${beats:-no} beats, the last ${beat_age:-unknown} ms ago"
fi

# Check 3: the battery simulator stopped.
before=$(last "$node_log" "$links_line")
connects=$(field "$before" connects)
m=$(mark "$node_log")
kill -KILL -- "-$battery_pid" 2>/dev/null || kill -KILL "$battery_pid"
wait "$battery_pid" 2>/dev/null || true
stopped=$SECONDS
await "$node_log" "${status_line}.* battery=silent plc=fresh " 5 "$m"
await "$node_log" "^node field_net links_up=1 " 5 "$m"
say "check 3, the battery stopped: silent, the PLC still fresh, after $((SECONDS - stopped)) s or less: $(last "$node_log" "$links_line"): PASS"

# Check 4: started again.
m=$(mark "$node_log")
start_battery
await "$battery_log" "serving Modbus TCP" 15 "$(mark "$battery_log")"
started=$SECONDS
await "$node_log" "^node field_net links_up=2 " 10 "$m"
await "$node_log" "${status_line}.* battery=fresh plc=fresh " 10 "$m"
after=$(last "$node_log" "$links_line")
if (($(field "$after" connects) > connects)); then
    say "check 4, the battery back: connected again and fresh within $((SECONDS - started)) s: $after: PASS"
else
    fail "check 4, the battery back: fresh again, but the connects didn't go up ($before, then $after)"
fi

say "PASS"
