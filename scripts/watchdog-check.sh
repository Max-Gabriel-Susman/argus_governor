#!/usr/bin/env bash
# Checks the node's watchdog in QEMU, under TCG: that a healthy node keeps
# it fed, and that a hung node gets reset by it.
#
#     scripts/watchdog-check.sh
#
# QEMU's q35 has ICH9's TCO watchdog but no ACPI table describing it, so the
# check hands the firmware one of its own, a WDAT (Microsoft's Watchdog
# Action Table) for the TCO at the PM block plus 0x60, as
# governor_platform::wdat's tests build it: 600 ms a count, the countdown in
# TCO_TMR, the reload register as its reset, TCO1_CNT's halt bit as its
# start and stop, and GCS's NO_REBOOT bit cleared to let it reset the
# machine. The TCO raises an NMI at its first timeout and resets at its
# second, and only with QEMU's noreboot pin strap off; -no-reboot turns that
# reset into QEMU's exit. QEMU's trace of each TCO timeout shows the timeouts
# and both reboot switches.
#
#   1. healthy: the node boots and arms the firmware's watchdog (its line
#      names the table and the countdown, 13 counts for 8 s); over 20 s of
#      status lines it's fed within the last 1.5 s, no feed fails, the TCO
#      never times out and QEMU is still running at the end. One NMI, sent
#      from QEMU's monitor as the TCO's first timeout may send one, is
#      counted, and the node carries on;
#   2. a task that never yields, 5 s after the tasks start: the control step
#      still runs, but stops feeding once the status task has been silent
#      for 3 s; the TCO then times out twice and resets the machine, the
#      second time with both reboot switches off, and no sooner than two
#      countdowns after the hang;
#   3. a loop with interrupts masked, 5 s after the tasks start: nothing
#      runs, and the same two timeouts and reset follow;
#   4. the hardware image as the box's check builds it, with the node's
#      configuration and GOVERNOR_STALL=masked:5 built in: the same reset.
#      Then the debug images are built again without them, as the rest of CI
#      expects them.
#
# What it can't check: the box's own watchdog, the NCT6106D's or the
# firmware's WDAT there, and JWD1's routing of it to reset. The checkoff list
# has those.

set -euo pipefail
cd "$(dirname "$0")/.."

target="${CARGO_TARGET_DIR:-target}"
esp="$target/boot/qemu/debug/esp"
work=$(mktemp -d)
node_pid=
cleanup() {
    if [[ -n "$node_pid" ]]; then
        kill -KILL -- "-$node_pid" 2>/dev/null || true
    fi
    rm -rf "$work"
}
trap cleanup EXIT
trap 'exit 130' INT TERM

say() {
    printf 'watchdog-check: %s\n' "$*"
}

fail() {
    printf 'watchdog-check: FAIL: %s\n' "$*" >&2
    exit 1
}

[[ -f "$esp/EFI/BOOT/BOOTX64.EFI" ]] || fail "the check needs the QEMU image: cargo xtask build"

# The node's configuration, the defaults node-config gives.
cargo run --quiet -p governor_node --features json --bin node-config -- --out "$work/node.bin" >/dev/null ||
    fail "node-config refused its defaults"

# The WDAT for q35's TCO (scripts/qemu-wdat.py).
python3 -I scripts/qemu-wdat.py "$work/wdat.aml"

# A run of the node with the WDAT and the stall $2 (or none), its console and
# QEMU's messages in $1. COM2 and COM3 lead nowhere: the node needs no
# gateway or field bus to feed its watchdog. setsid puts QEMU, its run script
# and the timeout around it in one process group, for cleanup.
start() {
    local log=$1 stall=${2:-} image=${3:-$esp}
    local extra=()
    if [[ -n "$stall" ]]; then
        printf '%s' "$stall" >"$work/stall"
        extra=(-fw_cfg "name=opt/governor/stall,file=$work/stall")
    fi
    QEMU_TIMEOUT=0 setsid scripts/qemu-run.sh --tcg "$image" \
        -fw_cfg "name=opt/governor/node,file=$work/node.bin" \
        "${extra[@]}" \
        -chardev null,id=com2 -device "isa-serial,index=1,iobase=0x2f8,irq=3,chardev=com2" \
        -chardev null,id=com3 -device "isa-serial,index=2,iobase=0x3e8,irq=7,chardev=com3" \
        -acpitable "file=$work/wdat.aml" \
        -global ICH9-LPC.noreboot=false \
        -trace tco_timer_expired \
        -monitor "unix:$work/monitor,server=on,wait=off" \
        >"$log" 2>&1 &
    node_pid=$!
}

stop() {
    kill -KILL -- "-$node_pid" 2>/dev/null || true
    wait "$node_pid" 2>/dev/null || true
    node_pid=
}

# Waits up to $3 seconds for a line of $1 matching /$2/.
await() {
    local log=$1 pattern=$2 seconds=$3
    local deadline=$((SECONDS + seconds))
    until grep -qE "$pattern" "$log"; do
        if ((SECONDS >= deadline)); then
            tail -n 15 "$log" >&2
            fail "nothing like /$pattern/ in $(basename "$log") within $seconds s"
        fi
        sleep 0.2
    done
}

# The lines of $1 that QEMU has finished writing. It writes the console's log
# as the guest sends it, so under TCG a read can land in the middle of a line,
# and a run stopped with KILL can end in one. wc -l counts newlines, so head
# stops before a last line that has none yet.
whole() {
    head -n "$(wc -l <"$1")" "$1"
}

# The boot's watchdog line, checked in every run once it's whole.
armed() {
    local log=$1
    await "$log" "^The node runs: boot nonce " 180
    await "$log" "^(The watchdog|No watchdog)" 10
    local line deadline=$((SECONDS + 10))
    until line=$(whole "$log" | grep -E "^(The watchdog|No watchdog)" | tr -d '\r'); do
        ((SECONDS < deadline)) || fail "the watchdog line didn't end within 10 s: $(grep -E "^(The watchdog|No watchdog)" "$log")"
        sleep 0.2
    done
    [[ "$line" == "The watchdog: the firmware's (WDAT: 600 ms a count, 2 to 1023 counts (1.2 s to 613.8 s), 10 instructions in memory and I/O space), 13 counts (7800 ms), fed every 1000 ms from the control step while the tasks have run within 3000 ms; it hadn't fired" ]] ||
        fail "the watchdog line isn't the firmware's, armed for 13 counts and clear: $line"
}

# ---- 1. Healthy -----------------------------------------------------------------
log="$work/healthy.log"
start "$log"
armed "$log"
grep -q "pm timer: port 0x608, " "$log" || fail "the PM timer isn't at 0x608, so the TCO isn't at 0x660: $(grep 'pm timer' "$log")"
first=$(whole "$log" | grep -c "^node status " || true)
await "$log" "^node status " 10
python3 -I - "$work/monitor" <<'EOF'
import socket, sys, time
monitor = socket.socket(socket.AF_UNIX)
monitor.connect(sys.argv[1])
time.sleep(0.5)
monitor.sendall(b"nmi\n")
time.sleep(0.5)
monitor.close()
EOF
deadline=$((SECONDS + 20))
while ((SECONDS < deadline)); do
    kill -0 "$node_pid" 2>/dev/null || { tail -n 15 "$log" >&2; fail "the healthy node's QEMU stopped"; }
    sleep 1
done
stop
lines=$(whole "$log" | grep "^node status " | tail -n "+$((first + 1))" | tr -d '\r')
count=$(grep -c . <<<"$lines" || true)
((count >= 15)) || fail "only $count status lines in 20 s"
worst=$(sed -n 's/.* watchdog_fed_ms=\(-\{0,1\}[0-9]*\) .*/\1/p' <<<"$lines" | sort -n | tail -n 1)
[[ -n "$worst" ]] && ((worst >= 0 && worst <= 1500)) || fail "the watchdog was fed as long as $worst ms before a status line"
grep -vqE " watchdog_failed=0 nmis=[01]$" <<<"$lines" && fail "a feed failed, or more NMIs arrived than were sent: $(grep -vE ' watchdog_failed=0 nmis=[01]$' <<<"$lines" | head -n 1)"
tail -n 1 <<<"$lines" | grep -q " nmis=1$" || fail "the NMI sent from the monitor wasn't counted: $(tail -n 1 <<<"$lines")"
if grep -q "tco_timer_expired" "$log"; then
    fail "the TCO timed out while the node was healthy: $(grep -m1 tco_timer_expired "$log")"
fi
say "healthy: armed for 13 counts of 600 ms, fed within $worst ms over $count status lines, the monitor's NMI counted, no TCO timeout"

# ---- 2 and 3. Hangs ---------------------------------------------------------------
hang() {
    local name=$1 stall=$2 image=${3:-$esp} log="$work/$1.log"
    start "$log" "$stall" "$image"
    armed "$log"
    await "$log" "^Stall drill: hanging the node now" 30
    local hung=$SECONDS
    local status=0
    for _ in $(seq 120); do
        kill -0 "$node_pid" 2>/dev/null || break
        sleep 0.5
    done
    if kill -0 "$node_pid" 2>/dev/null; then
        stop
        tail -n 15 "$log" >&2
        fail "$name: nothing reset the hung node within 60 s"
    fi
    wait "$node_pid" || status=$?
    node_pid=
    local took=$((SECONDS - hung))
    [[ "$status" == 2 ]] || { tail -n 15 "$log" >&2; fail "$name: QEMU ended with run status $status, not a reset (2)"; }
    local expired
    expired=$(grep "tco_timer_expired" "$log" || true)
    grep -q "timeouts_no=0 " <<<"$expired" || fail "$name: no first TCO timeout before the reset: $expired"
    grep -q "timeouts_no=1 no_reboot=0/0" <<<"$expired" || fail "$name: the reset wasn't the TCO's second timeout with reboots allowed: $expired"
    # Two countdowns of 7.8 s. Wall time under TCG runs at least as long as
    # QEMU's virtual clock, so a reset sooner than 14 s after the hang wasn't
    # the watchdog's.
    ((took >= 14)) || fail "$name: the reset came $took s after the hang, sooner than two countdowns"
    say "$name: the TCO timed out twice and reset the machine $took s after the hang"
}
hang "a task that never yields" "tasks:5"
hang "interrupts masked" "masked:5"

# ---- 4. The bench build -------------------------------------------------------------
GOVERNOR_NODE_CONFIG="$work/node.bin" GOVERNOR_STALL=masked:5 cargo xtask build >"$work/build.log" 2>&1 ||
    { cat "$work/build.log" >&2; fail "the hardware image didn't build with GOVERNOR_STALL"; }
cp -r "$target/boot/hardware/debug/esp" "$work/bench-esp"
cargo xtask build >"$work/build.log" 2>&1 ||
    { cat "$work/build.log" >&2; fail "the debug images didn't build again without GOVERNOR_STALL"; }
hang "the hardware image built with GOVERNOR_STALL=masked:5" "" "$work/bench-esp"
grep -q "^Stall drill: this run hangs the node on purpose, with a loop with interrupts masked, 5 s after the tasks start" "$work/the hardware image built with GOVERNOR_STALL=masked:5.log" ||
    fail "the bench build didn't say it hangs on purpose"

say PASS
