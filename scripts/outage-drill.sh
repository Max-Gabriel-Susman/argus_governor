#!/usr/bin/env bash
# The outage drill: runs the stand-in host and the gateway, puts them through
# the failures milestone 4 is built for, then checks the site's two promises
# against what the host saw. One command, ending in PASS or FAIL:
#
#     scripts/outage-drill.sh
#
# Four phases, each starting and ending with the gateway at full output and
# at most one sample waiting for an acknowledgment:
#   1. Host stopped: the host stops (SIGTERM), and starts again once the
#      gateway's lease has lapsed and its output is down to 0 W.
#   2. Host frozen: the host is stopped with SIGSTOP, which keeps its
#      connections open, and resumed once the gateway has given up on it and
#      its output is down to 0 W.
#   3. Gateway restarted while the host is down: the host stops, the gateway
#      restarts within the last lease's duration, and the host starts again
#      only once that lease would have run out.
#   4. Gateway killed: with the host frozen and at least 8 samples waiting,
#      the gateway gets kill -9. The host resumes, and the gateway starts
#      again on the same store.
#
# The host offers 3000 W and 1500 var with every lease.
#
# Then two checks, made from the host's side so the gateway doesn't grade
# itself:
#   1. Without a valid lease, the output only moves toward 0 W and 0 var.
#      The output comes from the host's record file, where the samples taken
#      during an outage arrive as replays with their original times. The
#      leases are the ones the host's log says it sent: when, and the boot
#      nonce each quoted. A gateway run that hasn't been sent a lease quoting
#      its boot nonce is at 0 W and 0 var. Once a lease's duration has passed
#      with no renewal, neither output's magnitude ever rises, and each is 0
#      from that duration plus its setpoint over the ramp rate plus one
#      sample period on (10 s for the watts and 8.5 s for the vars on the
#      bench). Samples are a second apart, so a rise between two of them is
#      left to the core's property test.
#   2. Every sample stored exactly once. The host's record file holds the
#      gateway's stream from sequence 1 on, each number once and none
#      missing; with what still waits in the gateway's store, it covers every
#      number the gateway gave out; and the stream has lost nothing.
#
# Then a fifth phase, with the node as it runs on the box and the battery as
# a process of its own, once for each device profile in profiles/: the node
# in QEMU (the QEMU image from cargo xtask build, under TCG, configured
# through fw_cfg by node-config), as the master of a field bus that is
# simulated (sim/bus/rtu_bus.py joins its COM2 to each slave's Modbus RTU
# over TCP); the battery simulator (sim/battery, simulated) on that bus at
# unit 2; the PLC configured at unit 1 and not there, so that slave times out
# every cycle; and a gateway driving the node over its COM3 (--node tcp:).
# With the battery at full output, three checks on the node:
#  10. The field bus's timing fits the lease: the worst cycle node-config
#      works out (the timeout times the tries times the slaves, on top of a
#      cycle with every slave answering) is a quarter of the lease or less,
#      and no cycle the node reports, with the PLC timing out in each, is
#      longer than that worst.
#  11. Polling never delays the control step: over 5 s with the PLC timing
#      out every cycle, no two control steps are more than 150 ms apart, by
#      the node's own count.
#  12. A lapsed lease ramps the battery to 0 W through the node: with the
#      host frozen and the node still beating the battery's heartbeat, from
#      the battery's own lines neither output's magnitude ever rises once
#      the lease has lapsed (a duration after the host's last lease, by its
#      log), and each reaches 0 within check 1's bound of the freeze.
# Then the node gets kill -9, and nothing is left to write the battery's
# heartbeat. Check 3 reads the simulator's own status lines, ten a
# second, each with the time since the heartbeat last changed and, once it's
# lost, the time after the last beat at which each output reached 0, which
# the simulator works out from its ramp: from the kill on neither output's
# magnitude ever rises, and each reached 0 within the battery's heartbeat
# timeout plus the output over the battery's ramp rate (3.5 s for the watts
# and 2.75 s for the vars on the bench), with every line agreeing. It needs
# the venv .venv/ with pymodbus, which scripts/ci.sh makes, and the QEMU
# image. DRILL_NODE_PORT is the node's COM3 (default 1511), DRILL_BUS_PORT
# the field bus's (default 1510) and DRILL_PLC_RTU_PORT the PLC stand-in's
# Modbus RTU port on it (default 1505).
#
# And a check on the site's health reports, which the gateway sends as each
# connection opens and every 10 s after, and the host notes in each summary
# line:
#   7. The host hears the site's health. Across the drill its summary lines
#      say the lease was valid and, after an outage, lapsed; never valid when
#      it was renewed a lease's duration and the grace ago or more, and never
#      lapsed when it was renewed less than a lease's duration ago.
#
# It also measures the link's bandwidth, from the bytes the host counts as
# they go through its socket and logs once a second: in steady state, over 20 s at full
# output before phase 1, and per replayed record, over every replay in the
# drill. Those are figures, not checks: the drill fails on them only if it
# couldn't measure them.
#
#     scripts/outage-drill.sh --slow-disk
#
# runs the gateway under strace instead, with every fsync and fdatasync held
# up 2 s, for 30 s at full output, and checks that the control loop kept its
# 10 Hz (no gap over 150 ms between two steps) and that leases kept getting
# through (the output held at 3000 W and 1500 var). It needs strace, and in a
# container ptrace (--cap-add=SYS_PTRACE, as CI's container has).
#
#     scripts/outage-drill.sh --sparkplug
#
# runs phases 1 to 4 and checks 1, 2 and 7 again with both programs in their
# Sparkplug modes (--uplink sparkplug), through the bench's broker
# (scripts/broker.sh on a loopback port, with certificates from
# scripts/make-certs.sh in a temporary directory). Two phases go differently
# over Sparkplug. There's no acknowledgment timeout, so in phase 2 it's the
# broker that gives up on the frozen host, once it has been quiet for one
# and a half keepalives: it publishes the host's will, its STATE offline, and
# the gateway publishes its NDEATH and leaves. In phase 4 the gateway is
# killed with 5 samples waiting rather than 8, while the frozen host is
# still online, so that it dies born. Two more checks, from the host's side:
#   4. Births and deaths. The host heard an NBIRTH each time the gateway was
#      born, and never heard data from the site while it wasn't born (it
#      would have asked for a rebirth, and logged that). A watcher
#      (governor_upstream watch), a client of its own that stays connected
#      through the host's outages, saw every NBIRTH too, and no NDATA from
#      the site between an NDEATH that ends its birth and the next NBIRTH,
#      or before the first. When the gateway was killed, the host heard its
#      NDEATH, the will the broker publishes for it, with the bdSeq of the
#      birth before.
#   5. History. Records stored before the birth they go out under (replays,
#      and samples taken while the site wasn't born) come flagged
#      is_historical (the host counts them), the host kept some records from
#      history and some live, and each one it kept carries the time its
#      sample was taken,
#      not when it was sent: in sequence order, each at least a quarter of a
#      sample period after the one before. Replays go out at up to 500 a
#      second, so one stamped as it went would be milliseconds from the next.
# It measures the bandwidth too, the same way, from the host's byte counts:
# over Sparkplug they're each message's topic and payload, not the MQTT and
# TLS framing around them. Phase 5 and check 3 belong to the JSON-lines run
# alone. The run's files go in target/drill-sparkplug, and the broker's log
# with them. DRILL_BROKER_PORT is the broker's port (default 18884, beside
# the end-to-end run's 18883). It needs mosquitto and openssl too.
#
#     scripts/outage-drill.sh --netem slow|lossy|flapping
#
# runs the Sparkplug setup over a bad link instead: the gateway reaches the
# broker through a second loopback port (DRILL_NETEM_PORT, default 18885)
# that nftables forwards to the broker's, so the broker and its certificate
# stay on 127.0.0.1 and nothing else on the machine is touched. Each profile
# shapes only that one connection, both ways, and twice cuts it for 13 s, the
# bound for the watts plus three samples, by dropping every packet on it,
# which the gateway sees as silent loss, not a closed connection:
#   slow:     300 ms of delay, give or take 200 ms (netem, under an htb
#             class the connection's packets are steered into);
#   lossy:    20 ms of delay, 10% of packets reordered, 2% lost and 1%
#             duplicated (netem, the same way);
#   flapping: no shaping, but before each cut the link drops out three
#             times, for 3 s each, 4 s apart.
# A lease can arrive late over such a link, and the gateway counts it from
# when it arrives, so check 1 is judged from the cuts instead of the leases:
# from a cut's start plus the lease's duration on, neither output's
# magnitude rises, and from its start plus each bound to its end, each is 0.
# Check 2 is as above. And one more:
#   6. The gateway notices a silent link within the cut: it logs its
#      connection to the broker ending before each cut is over. Nothing
#      reaches it, so its MQTT client pings once it has heard nothing for
#      the keepalive (5 s), and gives up when no PINGRESP comes (2 s).
# It needs nft and CAP_NET_ADMIN, and slow and lossy
# need tc (iproute2) and a kernel with the htb and netem qdiscs. Without
# them a profile says SKIP, says why and exits 0, unless DRILL_NETEM_STRICT
# is 1, when a missing nft or CAP_NET_ADMIN fails it instead (a missing
# netem still skips). It refuses to start if its nftables table or a root
# qdisc on lo is already there, and removes both when it ends. Its files go
# in target/drill-netem-<profile>. scripts/ci.sh runs flapping; slow and
# lossy run there too and skip where the kernel lacks netem.
# Before anything else, skipped or not, it writes its ruleset to
# netem-rules.nft in that directory and checks it with nft -c: here if it
# may change nftables, otherwise in a new user and network namespace
# (unshare -rn), which may. It prints the nft version that accepted it,
# and fails on a rule nft rejects or on a `ct original proto-dst` without
# `meta l4proto tcp` in front of it, which nftables 1.0.2, Ubuntu 22.04's,
# can't parse.
#
#     scripts/outage-drill.sh --plc
#
# runs drill 2: site control dies and the PLC trips on its own. It runs the
# PLC stand-in (plc/standin.py, simulated: the trip program compiled from
# plc/ by scripts/plc-check.sh, on the node's field bus at unit 1 over
# Modbus RTU), the battery simulator on the same bus at unit 2 and linked to
# the PLC (--plc, simulated, over Modbus TCP: relay 2 is the battery's
# enable, the feedback its contactor, and it writes the DC current into
# the PLC's registers), the node in QEMU as the bus's master, writing both
# heartbeats, the stand-in host, and a gateway driving the node. A press
# of the PLC's reset, through the stand-in's control port, takes it to
# RUNNING, and the site to full output. Then the node gets kill -9, and
# nothing writes either heartbeat. Two checks, from the PLC's and the
# battery's own lines, so neither the node nor the gateway grades itself:
#   8. The PLC trips on its own, by the register map's rules: STOPPING,
#      with the enable (relay 2) open and the contactor (relay 1) still
#      closed, within 1 s plus two scans of the last beat; then TRIPPED,
#      with both open, on a fresh current reading under 0.5 A or once 2 s
#      have passed, no later than 2 s plus two scans; then nothing leaves
#      TRIPPED.
#   9. The battery stops because the PLC dropped its enable: the enable
#      drops before the battery's own heartbeat timeout, the output is
#      already below full by that timeout, it never rises and reaches 0, and
#      the contactor opens only after the enable has dropped.
# Then the latch: the node and the gateway start again (a node that
# restarts has a new boot nonce, which ends the gateway that knew the old
# one), and for 3 s the PLC stays
# TRIPPED and the battery at 0 W, though leases arrive; only a press brings
# it back to RUNNING and the gateway back to full output. The whole drill
# runs once over JSON lines and then again over Sparkplug, through the
# bench's broker, and each time the host must hear the PLC's state in the
# site's health: RUNNING before the kill, TRIPPED after the restart and
# RUNNING again after the press.
# Its files go in target/drill-plc. It needs the venv, the compiled program
# (target/plc/build/libtrip.so, from scripts/plc-check.sh compile, which
# scripts/ci.sh runs first), mosquitto and openssl. DRILL_PLC_PORT is the
# stand-in's Modbus TCP port (default 1504) and DRILL_PLC_CONTROL its
# control port (default 1604).
#
# Everything goes in target/drill, emptied first: the logs, the host's record
# file and the gateway's store, left there to read afterwards. Needs sqlite3,
# to read the store. DRILL_PORT is the host's port (default 7421, so a host
# already running on 7420 isn't in the way), and DRILL_MODBUS_PORT the
# battery simulator's (default 1503, beside the simulator's own 1502).

set -euo pipefail
cd "$(dirname "$0")/.."
# The checkers.
source scripts/drill-checks.sh

target="${CARGO_TARGET_DIR:-target}"
bin="$target/debug"
# The Sparkplug run keeps its files apart, so both runs can be read after CI.
profile=
if [[ "${1:-}" == --sparkplug ]]; then
    sparkplug=true
    dir="$target/drill-sparkplug"
elif [[ "${1:-}" == --plc ]]; then
    sparkplug=false
    dir="$target/drill-plc"
elif [[ "${1:-}" == --netem ]]; then
    profile="${2:-}"
    case "$profile" in
        slow | lossy | flapping) ;;
        *)
            echo "usage: scripts/outage-drill.sh --netem slow|lossy|flapping" >&2
            exit 2
            ;;
    esac
    sparkplug=true
    dir="$target/drill-netem-$profile"
else
    sparkplug=false
    dir="$target/drill"
fi
port="${DRILL_PORT:-7421}"
broker_port="${DRILL_BROKER_PORT:-18884}"
broker_log="$dir/broker.log"
watch_log="$dir/watch.log"
# The certificates, in a temporary directory, removed at the end.
certs=
host_log="$dir/host.log"
gateway_log="$dir/gateway.log"
records="$dir/records.jsonl"
store="$dir/telemetry.db"
# When each gateway run started, by the wall clock, one per line.
starts="$dir/starts.txt"
modbus_port="${DRILL_MODBUS_PORT:-1503}"
plc_port="${DRILL_PLC_PORT:-1504}"
plc_control="${DRILL_PLC_CONTROL:-1604}"
plc_lib="$target/plc/build/libtrip.so"
python=.venv/bin/python
# The node in QEMU, for phase 5 and drill 2: the port its COM3 listens on for
# the gateway, the simulated field bus's port for its COM2, the PLC
# stand-in's Modbus RTU port on that bus, and its ESP and configuration tool.
node_port="${DRILL_NODE_PORT:-1511}"
bus_port="${DRILL_BUS_PORT:-1510}"
plc_rtu_port="${DRILL_PLC_RTU_PORT:-1505}"
node_esp="$target/boot/qemu/debug/esp"
node_pid=
bus_pid=
host_pid=
gateway_pid=
strace_pid=
battery_pid=
broker_pid=
watch_pid=
plc_pid=
# The line the last await found.
found=
# For --netem: the port the gateway dials, which nftables forwards to the
# broker's; the nftables table; whether the table and the qdiscs on lo are
# there to remove; the cuts, "start_ms end_ms", one per line; and how long
# each cut lasts.
netem_port="${DRILL_NETEM_PORT:-18885}"
netem_table=governor_drill
netem_nft=false
netem_tc=false
cuts="$dir/cuts.txt"
cut_ms=13000

# How each program reaches the other, what the host logs once it's ready,
# and what the gateway logs once the host has heard its birth: JSON lines
# here, and Sparkplug's once start_broker has run.
host_uplink=(--listen "127.0.0.1:$port")
gateway_uplink=(--uplink json --upstream "127.0.0.1:$port")
host_ready="waiting for sites"
born="connected, birth sent"
# What the host logs when a site arrives, and what its byte counts are: the
# steady stretch must hold no arrival, and the bandwidth line says which.
host_arrival="site connected"
counted="JSON lines, payload bytes counted by the host at its socket"
# What the host's replay counts count: over JSON lines, records that went
# out before; over Sparkplug, records flagged is_historical, which also
# takes in an outage's backlog.
flagged="replayed"

# The bench's numbers, which check 1's bound is worked out from: the lease the
# host offers (passed to it below), the site's ramp limit (`max_ramp` in
# crates/node/src/site.rs) and the gateway's sample period (`REPORT` in its
# main.rs).
# The ramp limit covers vars too, at the same number per second.
setpoint_w=3000
setpoint_var=1500
duration_ms=6000
ramp_w_per_s=1000
sample_ms=1000
# How long past a lease's duration the output may still be rising: the
# gateway counts the lease from when it arrived, a moment after the host sent
# it, and acts on a lapse at its next 100 ms control step.
grace_ms=250
# How long the link's bytes are counted in steady state, before phase 1.
steady_s=20
bound_ms=$((duration_ms + setpoint_w * 1000 / ramp_w_per_s + sample_ms))
var_bound_ms=$((duration_ms + setpoint_var * 1000 / ramp_w_per_s + sample_ms))
# The simulated battery's own numbers, passed to it below: its heartbeat
# timeout and its ramp rate, in W a second and var a second. Check 3's bounds
# are worked out from them, counted from the last beat, and rounded up to a
# whole millisecond: an output off the ramp's grid reaches 0 part way through
# a millisecond, and a bound cut short of that could fail a correct battery.
battery_timeout_ms=2000
battery_ramp_w_per_s=2000
battery_bound_ms=$((battery_timeout_ms + (setpoint_w * 1000 + battery_ramp_w_per_s - 1) / battery_ramp_w_per_s))
battery_var_bound_ms=$((battery_timeout_ms + (setpoint_var * 1000 + battery_ramp_w_per_s - 1) / battery_ramp_w_per_s))

# A status line at full output, real and reactive, with at most one sample
# waiting: the one taken that second.
steady="output $setpoint_w W, $setpoint_var var, .*, [01] unacknowledged, "

say() {
    printf 'outage-drill: %s\n' "$*"
}

fail() {
    printf 'outage-drill: FAIL: %s\n' "$*" >&2
    printf 'outage-drill: the logs are in %s\n' "$dir" >&2
    exit 1
}

# However the drill ends, Ctrl-C included, nothing it started keeps running.
cleanup() {
    for pid in $host_pid $gateway_pid $strace_pid $battery_pid $watch_pid $broker_pid $plc_pid $bus_pid; do
        kill -KILL "$pid" 2>/dev/null || true
    done
    # QEMU and the timeout around it, as one process group.
    if [[ -n "$node_pid" ]]; then
        kill -KILL -- "-$node_pid" 2>/dev/null || true
    fi
    if [[ -n "$certs" ]]; then
        rm -rf "$certs"
    fi
    if [[ "$netem_nft" == true ]]; then
        nft delete table inet "$netem_table" 2>/dev/null || true
    fi
    if [[ "$netem_tc" == true ]]; then
        tc qdisc del dev lo root 2>/dev/null || true
    fi
}
trap cleanup EXIT
trap 'exit 130' INT TERM

# Milliseconds since the Unix epoch, the time base of the samples and of the
# host's lease log.
now_ms() {
    date +%s%3N
}

# A span in milliseconds, as seconds to one decimal place.
seconds() {
    local ms=$1 sign=
    if ((ms < 0)); then
        sign=-
        ms=$((-ms))
    fi
    printf '%s%d.%d' "$sign" $((ms / 1000)) $((ms % 1000 / 100))
}

# Sleeps until the wall clock passes $1, in milliseconds since the epoch.
sleep_until() {
    while (($(now_ms) < $1)); do
        sleep 0.2
    done
}

# How many lines a log has, so a wait can look only at what comes after.
mark() {
    wc -l <"$1"
}

# Waits up to $3 seconds for a line of log $1, past its first $4 lines, that
# matches the extended regular expression $2, and keeps it in $found.
await() {
    local log=$1 pattern=$2 seconds=$3 after=$4
    local deadline=$((SECONDS + seconds))
    while :; do
        found=$(tail -n "+$((after + 1))" "$log" | grep -E -m1 "$pattern" || true)
        if [[ -n "$found" ]]; then
            return
        fi
        if ((SECONDS >= deadline)); then
            tail -n 3 "$log" | sed 's/^/    /' >&2
            fail "nothing like /$pattern/ in $(basename "$log") within $seconds s"
        fi
        sleep 0.2
    done
}

# Whether a line of log $1, past its first $4 lines, matches the extended
# regular expression $2 within $3 seconds. Unlike await, it doesn't fail the
# drill: it's for what a check judges afterwards.
within() {
    local log=$1 pattern=$2 seconds=$3 after=$4
    local deadline=$((SECONDS + seconds))
    # grep reads a process substitution, not a pipe, so that its stopping at
    # the first match can't fail the pipeline under pipefail.
    while ! grep -E -q "$pattern" < <(tail -n "+$((after + 1))" "$log"); do
        if ((SECONDS >= deadline)); then
            return 1
        fi
        sleep 0.2
    done
}

# The number of samples waiting, from a status line.
waiting() {
    sed -E 's/.*, ([0-9]+) unacknowledged, .*/\1/' <<<"$1"
}

# When the host last sent a lease, from its log.
last_lease() {
    sed -nE 's/.* sending a lease .* sent_ms=([0-9]+).*/\1/p' "$host_log" | tail -n 1
}

# Starts the host, logging to $1 and keeping records in $2 (by default the
# drill's own).
start_host() {
    local log=${1:-$host_log} kept=${2:-$records} before
    before=$(mark "$log")
    "$bin/governor_upstream" "${host_uplink[@]}" --setpoint "$setpoint_w" \
        --reactive "$setpoint_var" --duration "$duration_ms" --record "$kept" >>"$log" 2>&1 &
    host_pid=$!
    await "$log" "$host_ready" 10 "$before"
}

start_gateway() {
    now_ms >>"$starts"
    "$bin/governor_gateway" "${gateway_uplink[@]}" --store "$store" >>"$gateway_log" 2>&1 &
    gateway_pid=$!
}

# For --sparkplug: certificates in a temporary directory, the bench's broker
# on a loopback port, and both programs pointed at it.
start_broker() {
    certs=$(mktemp -d)
    scripts/make-certs.sh "$certs" bench-1 host watcher >"$dir/certs.log" 2>&1 ||
        fail "scripts/make-certs.sh couldn't make the certificates (it needs openssl)"
    scripts/broker.sh "$certs" "$broker_port" >"$broker_log" 2>&1 &
    broker_pid=$!
    for _ in $(seq 50); do
        if (: <"/dev/tcp/127.0.0.1/$broker_port") 2>/dev/null; then
            break
        fi
        kill -0 "$broker_pid" 2>/dev/null || fail "the broker stopped (it needs mosquitto): $(tail -n 2 "$broker_log")"
        sleep 0.1
    done
    (: <"/dev/tcp/127.0.0.1/$broker_port") 2>/dev/null || fail "the broker isn't listening on 127.0.0.1:$broker_port"
    # The watcher, before anything that publishes, so it sees every node
    # message from the first.
    "$bin/governor_upstream" watch --broker "127.0.0.1:$broker_port" --certs "$certs" >"$watch_log" 2>&1 &
    watch_pid=$!
    await "$watch_log" "watch: connected, subscribed to " 10 0
    host_uplink=(--uplink sparkplug --broker "127.0.0.1:$broker_port" --certs "$certs")
    gateway_uplink=(--uplink sparkplug --broker "127.0.0.1:$broker_port" --certs "$certs")
    host_ready="connected to the broker, online"
    born="born: sending everything unacknowledged again"
    host_arrival=" INFO birth site="
    counted="Sparkplug B, each message's topic and payload counted by the host"
    flagged="historical"
    say "the broker is up on 127.0.0.1:$broker_port"
}

stop() {
    kill -TERM "$1" 2>/dev/null || true
    wait "$1" 2>/dev/null || true
}

# Builds both programs and starts with an empty target/drill.
prepare() {
    say "building"
    cargo build --quiet -p governor_upstream -p governor_gateway
    cargo build --quiet -p governor_node --features json --bin node-config
    # The node's QEMU image, so a drill run by itself never boots a node
    # older than the tree. After ci.sh's own build this is a no-op.
    cargo xtask build >"$target/drill-xtask-build.log" 2>&1 ||
        { cat "$target/drill-xtask-build.log" >&2; fail "cargo xtask build failed"; }
    rm -rf "$dir"
    mkdir -p "$dir"
    : >"$host_log"
    : >"$gateway_log"
    : >"$starts"
}

# The gateway under strace, with every fsync and fdatasync held up 2 s, at
# full output for 30 s. The control loop must keep its 10 Hz, and leases must
# keep getting through: every status line at both setpoints, neither below
# them nor above them.
slow_disk() {
    command -v strace >/dev/null || {
        echo "outage-drill: --slow-disk needs strace: sudo apt install strace" >&2
        exit 2
    }
    prepare
    start_host
    now_ms >>"$starts"
    # --seccomp-bpf stops the gateway at the two traced calls only, so the
    # rest of it runs at full speed.
    strace -f --seccomp-bpf -qq -o "$dir/strace.log" -e trace=fsync,fdatasync \
        -e inject=fsync,fdatasync:delay_enter=2000000 \
        "$bin/governor_gateway" --uplink json --upstream "127.0.0.1:$port" --store "$store" >>"$gateway_log" 2>&1 &
    strace_pid=$!
    await "$gateway_log" "telemetry store open" 30 0
    # The gateway is strace's child. Stopping strace would leave it running.
    gateway_pid=$(cat "/proc/$strace_pid/task/$strace_pid/children")
    gateway_pid=${gateway_pid%% *}
    await "$gateway_log" "output $setpoint_w W, $setpoint_var var, " 30 0
    local m
    m=$(mark "$gateway_log")
    say "slow disk: the gateway is at $setpoint_w W and $setpoint_var var, with every fsync held up 2 s; watching it for 30 s"
    sleep 30
    stop "$gateway_pid"
    wait "$strace_pid" 2>/dev/null || true
    stop "$host_pid"

    # The status lines, and from each its widest step gap and its real and
    # reactive output, so the count, the gaps and the outputs all describe
    # the same lines. Each must carry a gap.
    local status lines gaps gapped widest delayed outputs watts vars lowest highest lowest_var highest_var
    status=$(tail -n "+$((m + 1))" "$gateway_log" | grep -E ' INFO output -?[0-9]+ W, -?[0-9]+ var, ' || true)
    lines=$(grep -c . <<<"$status" || true)
    gaps=$(sed -nE 's/.*steps at most ([0-9]+) ms apart.*/\1/p' <<<"$status")
    gapped=$(grep -c . <<<"$gaps" || true)
    widest=$(sort -n <<<"$gaps" | tail -n 1)
    delayed=$(grep -c 'DELAY' "$dir/strace.log" || true)
    # Each status line's real and reactive output, as "watts vars".
    outputs=$(sed -nE 's/.* INFO output (-?[0-9]+) W, (-?[0-9]+) var, .*/\1 \2/p' <<<"$status")
    watts=$(cut -d ' ' -f 1 <<<"$outputs" | sort -n)
    lowest=$(head -n 1 <<<"$watts")
    highest=$(tail -n 1 <<<"$watts")
    vars=$(cut -d ' ' -f 2 <<<"$outputs" | sort -n)
    lowest_var=$(head -n 1 <<<"$vars")
    highest_var=$(tail -n 1 <<<"$vars")
    local summary="$delayed syncs held up 2 s each; over $lines status lines ($gapped with a step gap) the widest gap between two control steps was ${widest:-?} ms, the output was $(held "$lowest" "$highest" W), and the reactive output $(held "$lowest_var" "$highest_var" var)"
    if ((lines >= 20 && gapped == lines && delayed >= 3)) && [[ -n "$widest" && -n "$lowest" && -n "$lowest_var" ]] &&
        ((widest <= 150 && lowest == setpoint_w && highest == setpoint_w && lowest_var == setpoint_var && highest_var == setpoint_var)); then
        say "slow disk: $summary: PASS"
    else
        say "slow disk: $summary: FAIL"
        fail "the control loop didn't keep its 10 Hz (a gap over 150 ms, or a status line with no gap), leases stopped holding the output at its setpoints, or the drill saw too little"
    fi
}

# "held at 3000 W" when the lowest ($1) and highest ($2) agree, and "between
# 2900 and 3000 W" when they don't, in the unit $3.
held() {
    if [[ "$1" == "$2" ]]; then
        echo "held at ${1:-?} $3"
    else
        echo "between ${1:-?} and ${2:-?} $3"
    fi
}

# A span in milliseconds, as seconds to two decimal places.
centiseconds() {
    printf '%d.%02d' $(($1 / 1000)) $(($1 % 1000 / 10))
}

# The node in QEMU (TCG, as every QEMU run in CI), on a field bus of its own.
# Its COM3 listens on $node_port for the gateway (--node tcp:...); its COM2
# dials the simulated field bus (sim/bus/rtu_bus.py, simulated), which joins
# it to each slave's Modbus RTU over TCP. Its configuration comes through
# fw_cfg, from node-config, as the box's comes built into its image.

# A configuration file $1 from node-config's arguments $3..., its
# description saved in $2.
node_config() {
    local out=$1 described=$2
    shift 2
    "$bin/node-config" --out "$out" "$@" >"$described" || fail "node-config refused: $*"
}

# The simulated field bus, logging to $1, joining the slaves at the ports
# $2...
start_bus() {
    local log=$1 slaves=() port
    shift
    for port in "$@"; do
        slaves+=(--slave "127.0.0.1:$port")
    done
    "$python" -I sim/bus/rtu_bus.py --listen "127.0.0.1:$bus_port" "${slaves[@]}" >>"$log" 2>&1 &
    bus_pid=$!
    await "$log" "bus: listening on " 15 0
}

# The node, booting the QEMU image with configuration $2, its console
# appended to $1, waiting until it runs. setsid makes it a process group of
# its own, so kill_node takes QEMU with the script and timeout around it.
start_node() {
    local log=$1 config=$2 m
    [[ -f "$node_esp/EFI/BOOT/BOOTX64.EFI" ]] || fail "the node needs the QEMU image: cargo xtask build"
    touch "$log"
    m=$(mark "$log")
    QEMU_TIMEOUT=0 setsid scripts/qemu-run.sh --tcg "$node_esp" \
        -fw_cfg "name=opt/governor/node,file=$config" \
        -chardev "socket,id=com2,host=127.0.0.1,port=$bus_port,reconnect=1" \
        -device "isa-serial,index=1,iobase=0x2f8,irq=3,chardev=com2" \
        -chardev "socket,id=com3,host=127.0.0.1,port=$node_port,server=on,wait=off" \
        -device "isa-serial,index=2,iobase=0x3e8,irq=7,chardev=com3" >>"$log" 2>&1 &
    node_pid=$!
    await "$log" "The node runs: boot nonce " 120 "$m"
}

# The node gone at once, as a power cut or a crash leaves it.
kill_node() {
    kill -KILL -- "-$node_pid" 2>/dev/null || true
    wait "$node_pid" 2>/dev/null || true
    node_pid=
}

# The node's status lines in log $1 past line $2, as "widest step, cycle,
# PLC", one per line.
node_lines() {
    tail -n "+$(($2 + 1))" "$1" | tr -d '\r' |
        sed -nE 's/^node status .* plc=([a-z]+) .* widest_step_ms=([0-9]+) cycle_ms=([0-9]+) .*/\2 \3 \1/p'
}

# The widest a control step may be from the last, by the node's own count,
# with the field bus at its worst: the step is 100 ms, and under TCG a step
# may be late by a tick or two of the emulated timer.
widest_step_ms=150

# Checks 10, 11 and 12, one line per profile, and whether each passed.
node_checks=
node_passed=true

# Check 3's results, one line per profile, and whether each passed.
check3=
check3_passed=true

# Phase 5 for the device profile profiles/$1.json, with a host already
# running: the battery simulator on the field bus at unit 2, serving Modbus
# RTU; the node in QEMU as the field bus's master, with the PLC configured at
# unit 1 and not there, so that slave times out every cycle; and the gateway
# driving the node over its link. With the battery at full output:
#   check 10, the timing budget: node-config's worst cycle fits a quarter
#     of the lease (field::Budget::fits_lease), and no cycle the node
#     reports, the PLC timing out in each, is longer than that worst;
#   check 11, polling never delays the lease check: over 5 s with the PLC
#     timing out every cycle, no two control steps are more than
#     $widest_step_ms ms apart, by the node's own count;
#   check 12, a lapsed lease ramps the battery to 0 W: the host is frozen,
#     and from the battery's own lines, with the node still beating its
#     heartbeat, neither output's magnitude ever rises after the lapse and
#     each reaches 0 within check 1's bound. Then the host resumes, back to
#     full output.
# Then the node is killed, and nothing is left to write the battery's
# heartbeat: check 3 is judged on the simulator's status lines from just
# before the kill, by the time since the heartbeat last changed and the zero
# ages, which they carry (check3_judge below).
battery_phase() {
    local name=$1
    local battery_log="$dir/battery-$name.log" log="$dir/gateway-node-$name.log"
    local node_log="$dir/node-$name.log" bus_log="$dir/bus-$name.log" m nm
    : >"$battery_log"
    : >"$log"
    : >"$node_log"
    : >"$bus_log"
    node_config "$dir/node-$name.bin" "$dir/node-$name.txt" \
        --field 19200,8E1 --plc 1 --battery "2:profiles/$name.json"
    "$python" -I sim/battery/battery_sim.py --profile "profiles/$name.json" \
        --rtu-tcp "127.0.0.1:$modbus_port" --unit 2 --status-ms 100 \
        --heartbeat-timeout-ms "$battery_timeout_ms" --ramp-w-per-s "$battery_ramp_w_per_s" \
        >>"$battery_log" 2>&1 &
    battery_pid=$!
    await "$battery_log" "serving Modbus RTU" 15 0
    start_bus "$bus_log" "$modbus_port" "$plc_rtu_port"
    start_node "$node_log" "$dir/node-$name.bin"
    "$bin/governor_gateway" --uplink json --upstream "127.0.0.1:$port" --store "$dir/node-$name.db" \
        --node "tcp:127.0.0.1:$node_port" >>"$log" 2>&1 &
    gateway_pid=$!
    await "$log" "output $setpoint_w W, $setpoint_var var, .*the battery reads $setpoint_w W and $setpoint_var var, the PLC isn't answering, " 60 0
    await "$battery_log" "output_w=$setpoint_w output_var=$setpoint_var .*state=running" 5 0

    # Checks 10 and 11, over 5 s at full output.
    nm=$(mark "$node_log")
    sleep 5
    node_lines "$node_log" "$nm" >"$dir/node-$name-steps.txt"
    local worst widest cycle lines silent
    worst=$(sed -nE "s/^the field bus's worst cycle: ([0-9]+) ms .*/\1/p" "$dir/node-$name.txt")
    [[ -n "$worst" ]] || fail "node-config gave no worst cycle for $name"
    read -r lines widest cycle silent < <(awk '
        { n++; if ($1 > w) w = $1; if ($2 > c) c = $2; if ($3 == "silent") s++ }
        END { print n + 0, w + 0, c + 0, s + 0 }' "$dir/node-$name-steps.txt")
    local summary="node-config's worst cycle is $worst ms, against a quarter of the $duration_ms ms lease, $((duration_ms / 4)) ms; over $lines status lines with the PLC silent in $silent, the longest cycle was $cycle ms"
    if ((lines >= 3 && silent == lines && worst * 4 <= duration_ms && cycle <= worst && cycle > 0)); then
        node_checks+="check 10, $name, the field bus's timing fits the lease: $summary: PASS"$'\n'
    else
        node_checks+="check 10, $name, the field bus's timing fits the lease: $summary: FAIL"$'\n'
        node_passed=false
    fi
    summary="over $lines status lines, with the PLC timing out every cycle, control steps were at most $widest ms apart (bound $widest_step_ms ms)"
    if ((lines >= 3 && silent == lines && widest > 0 && widest <= widest_step_ms)); then
        node_checks+="check 11, $name, polling never delays the control step: $summary: PASS"$'\n'
    else
        node_checks+="check 11, $name, polling never delays the control step: $summary: FAIL"$'\n'
        node_passed=false
    fi

    # Check 12: the host frozen, the lease left to lapse.
    m=$(mark "$battery_log")
    local frozen_ms
    frozen_ms=$(now_ms)
    kill -STOP "$host_pid"
    say "  $name: the battery at $setpoint_w W and $setpoint_var var through the node; froze the host"
    if within "$battery_log" "output_w=0 output_var=0 .*state=running" $(((bound_ms + 5000) / 1000)) "$m"; then :; fi
    sleep 1
    # The lines are taken while the host is still frozen: once it resumes,
    # a fresh lease takes the battery back up, and a line from then would
    # read as a rise.
    tail -n "+$((m + 1))" "$battery_log" |
        sed -nE 's/^battery t_ms=([0-9]+) output_w=(-?[0-9]+) output_var=(-?[0-9]+) .* state=([a-z_]+) .* heartbeat_age_ms=([0-9]+)$/\1 \2 \3 \4 \5/p' \
            >"$dir/lapse-$name.txt"
    kill -CONT "$host_pid"
    # The lease lapses a duration after the host sent its last one before
    # the freeze, by the host's log, which is wall-clock time; the battery's lines count from
    # the first one after the freeze. Until the lapse the lease holds, and
    # the output may dip and come back: a battery reading that goes stale
    # for a moment (a late reply under TCG) leaves the controller without a
    # state of charge, which takes it toward 0 until the next reading.
    local last_sent lapse_ms
    last_sent=$(sed -nE 's/.* sending a lease .* sent_ms=([0-9]+) .*/\1/p' "$dir/battery-host.log" |
        awk -v frozen="$frozen_ms" '$1 <= frozen { last = $1 } END { print last }')
    [[ -n "$last_sent" ]] || fail "the host's log names no lease sent"
    lapse_ms=$((last_sent + duration_ms - frozen_ms))
    local rose zero_w zero_var beats_lost
    read -r lines rose zero_w zero_var beats_lost < <(awk -v timeout="$battery_timeout_ms" -v lapse="$lapse_ms" '
        NR == 1 { t0 = $1 }
        {
            n++
            w = $2 < 0 ? -$2 : $2; v = $3 < 0 ? -$3 : $3
            if (NR > 1 && $1 - t0 >= lapse && (w > lw || v > lv)) rose++
            if (w == 0 && zw == "") zw = $1 - t0
            if (v == 0 && zv == "") zv = $1 - t0
            if ($4 != "running" || $5 >= timeout) lost++
            lw = w; lv = v
        }
        END { print n + 0, rose + 0, (zw == "" ? "none" : zw), (zv == "" ? "none" : zv), lost + 0 }' "$dir/lapse-$name.txt")
    summary="over $lines status lines from the freeze, the battery reached 0 W $(zero_age "$zero_w" "$bound_ms") and 0 var $(zero_age "$zero_var" "$var_bound_ms"), with $rose rises from the lapse, $lapse_ms ms after the freeze, and $beats_lost lines without a fresh heartbeat"
    if ((lines >= 20 && rose == 0 && beats_lost == 0)) && [[ $zero_w != none && $zero_var != none ]] &&
        ((zero_w <= bound_ms && zero_var <= var_bound_ms)); then
        node_checks+="check 12, $name, a lapsed lease ramps the battery to 0 W through the node: $summary: PASS"$'\n'
    else
        node_checks+="check 12, $name, a lapsed lease ramps the battery to 0 W through the node: $summary: FAIL"$'\n'
        node_passed=false
    fi
    m=$(mark "$log")
    await "$log" "output $setpoint_w W, $setpoint_var var, .*the battery reads $setpoint_w W and $setpoint_var var, " 60 "$m"
    await "$battery_log" "output_w=$setpoint_w output_var=$setpoint_var .*state=running" 5 "$(mark "$battery_log")"

    # Check 3: the node killed.
    m=$(mark "$battery_log")
    kill_node
    say "  $name: the simulator was at $setpoint_w W and $setpoint_var var; killed the node"
    await "$battery_log" "output_w=0 output_var=0 .*state=heartbeat_lost" 15 "$m"
    sleep 1
    stop "$gateway_pid"
    gateway_pid=
    stop "$bus_pid"
    bus_pid=
    stop "$battery_pid"
    battery_pid=
    # Each status line since the mark as "heartbeat age, watts, vars, and
    # the heartbeat ages at which the simulator says each output reached 0".
    tail -n "+$((m + 1))" "$battery_log" |
        sed -nE 's/^battery t_ms=[0-9]+ output_w=(-?[0-9]+) output_var=(-?[0-9]+) .* w_zero_age_ms=([0-9]+|none) var_zero_age_ms=([0-9]+|none) heartbeat_age_ms=([0-9]+)$/\5 \1 \2 \3 \4/p' \
            >"$dir/battery-$name.txt"
    local wrong past zero var_past var_zero
    read -r wrong lines past zero var_past var_zero < <(check3_judge "$battery_bound_ms" "$battery_var_bound_ms" <"$dir/battery-$name.txt")
    [[ -n "${var_zero:-}" ]] || fail "check 3 couldn't be worked out for $name"
    summary="over $lines status lines, the simulator says it reached 0 W $(zero_age "$zero" "$battery_bound_ms") and 0 var $(zero_age "$var_zero" "$battery_var_bound_ms"), counted from the last beat"
    if ((wrong == 0 && past >= 3 && var_past >= 3)) && [[ $zero != none && $var_zero != none ]] &&
        ((zero <= battery_bound_ms && var_zero <= battery_var_bound_ms)); then
        check3+="check 3, $name, once the heartbeat stops the battery only moves toward 0 W and 0 var by itself: $summary: PASS"$'\n'
    else
        check3+="check 3, $name, once the heartbeat stops the battery only moves toward 0 W and 0 var by itself: $summary, $wrong lines wrong, $past and $var_past past the bounds: FAIL"$'\n'
        check3_passed=false
    fi
}


# A zero age $1 against its bound $2, both in milliseconds.
zero_age() {
    if [[ $1 == none ]]; then
        echo "at no time it gave"
    elif (($1 < $2)); then
        echo "at $1 ms ($(($2 - $1)) ms inside the $(centiseconds "$2") s bound)"
    elif (($1 == $2)); then
        echo "at $1 ms (right at the $(centiseconds "$2") s bound)"
    else
        echo "at $1 ms ($(($1 - $2)) ms past the $(centiseconds "$2") s bound)"
    fi
}

# Phase 5 for both profiles, with a host of its own (its log and records
# beside the others, so checks 1 and 2 see only the first four phases).
battery_phases() {
    [[ -x "$python" ]] || fail "phase 5 needs the venv $python with pymodbus: run scripts/ci.sh once, or python3 -m venv .venv && .venv/bin/pip install -r sim/battery/requirements.txt"
    say "phase 5, the node in QEMU driving the battery as a process of its own on its field bus, then killed: once for each device profile"
    : >"$dir/battery-host.log"
    start_host "$dir/battery-host.log" "$dir/battery-records.jsonl"
    battery_phase sunspec
    battery_phase vendor-awkward
    stop "$host_pid"
}

# Drill 2's figures, from the register map (docs/register-map.md, "The
# PLC's trip"): the heartbeat timeout, the scan, STOPPING's longest wait,
# the low current in tenths of an amp, and how long a current stays fresh.
plc_timeout_ms=1000
plc_scan_ms=10
plc_wait_ms=2000
plc_low_tenths=5
plc_fresh_ms=500
plc_checks=
plc_passed=true

# One line to the stand-in's control port, and its answer, in $answer.
plc_say() {
    exec 3<>"/dev/tcp/127.0.0.1/$plc_control"
    printf '%s\n' "$1" >&3
    IFS= read -r -t 5 answer <&3 || answer=
    exec 3<&-
    [[ "$answer" == ok* ]] || fail "the PLC stand-in answered \"$1\" with \"$answer\""
}

# Drill 2 over the uplink set up now ($1 names it): see the header.
plc_drill() {
    local over=$1
    local sub
    sub="$dir/$(tr "A-Z " "a-z-" <<<"$over")"
    local plc_log="$sub/plc.log" battery_log="$sub/battery.log" log="$sub/gateway.log"
    local node_log="$sub/node.log" bus_log="$sub/bus.log"
    local plc_host_log="$sub/host.log" m pm bm hm
    mkdir -p "$sub"
    : >"$plc_log"
    : >"$battery_log"
    : >"$log"
    : >"$node_log"
    : >"$bus_log"
    : >"$plc_host_log"
    say "drill 2 over $over: the PLC stand-in and the battery linked to it on the node's field bus, the node in QEMU, the host and the gateway"
    node_config "$sub/node.bin" "$sub/node.txt" --field 19200,8E1 --plc 1 --battery 2:profiles/sunspec.json
    start_host "$plc_host_log" "$sub/records.jsonl"
    # The stand-in serves the node over RTU at unit 1, and the battery's
    # side of the wiring over Modbus TCP.
    "$python" -I plc/standin.py --lib "$plc_lib" --rtu-tcp "127.0.0.1:$plc_rtu_port" --unit 1 \
        --tcp "127.0.0.1:$plc_port" --control "127.0.0.1:$plc_control" --status-ms 1000 >>"$plc_log" 2>&1 &
    plc_pid=$!
    await "$plc_log" "plc: control on " 15 0
    "$python" -I sim/battery/battery_sim.py --profile profiles/sunspec.json \
        --rtu-tcp "127.0.0.1:$modbus_port" --unit 2 --status-ms 100 \
        --heartbeat-timeout-ms "$battery_timeout_ms" --ramp-w-per-s "$battery_ramp_w_per_s" \
        --plc "127.0.0.1:$plc_port" >>"$battery_log" 2>&1 &
    battery_pid=$!
    await "$battery_log" "serving Modbus RTU" 15 0
    start_bus "$bus_log" "$modbus_port" "$plc_rtu_port"
    # The node and the gateway on it: a restarted node has a new boot
    # nonce, which ends the gateway, so they start together.
    plc_site() {
        start_node "$node_log" "$sub/node.bin"
        "$bin/governor_gateway" "${gateway_uplink[@]}" --store "$sub/telemetry.db" \
            --node "tcp:127.0.0.1:$node_port" >>"$log" 2>&1 &
        gateway_pid=$!
    }
    plc_site
    await "$log" "the PLC's trip is TRIPPED" 60 0
    # Leases come, but the PLC holds the enable off, so the battery stays
    # at 0 W until the reset.
    await "$log" "lease accepted" 20 0
    await "$log" "output $setpoint_w W, .*the battery reads 0 W and 0 var, the PLC's trip is TRIPPED" 15 0
    plc_say press
    await "$plc_log" "^plc event .* state=RUNNING relay1=1 relay2=1 " 5 0
    await "$log" "output $setpoint_w W, $setpoint_var var, .*the battery reads $setpoint_w W and $setpoint_var var, the PLC's trip is RUNNING" 30 0
    await "$battery_log" "output_w=$setpoint_w output_var=$setpoint_var .*state=running .*plc_enable=1 contactor=closed" 5 0
    await "$plc_host_log" "health=\".*the PLC's trip RUNNING\"" 25 0
    pm=$(mark "$plc_log")
    bm=$(mark "$battery_log")
    kill_node
    say "  the PLC was RUNNING and the battery at $setpoint_w W; killed the node"
    await "$plc_log" "^plc event .* state=TRIPPED " 10 "$pm"
    await "$battery_log" "output_w=0 .*contactor=open" 10 "$bm"
    sleep 1
    tail -n "+$((pm + 1))" "$plc_log" >"$sub/plc-after-kill.txt"
    tail -n "+$((bm + 1))" "$battery_log" >"$sub/battery-after-kill.txt"
    stop "$gateway_pid"
    gateway_pid=

    # The latch: the node and the gateway back, leases arriving, and still
    # TRIPPED.
    m=$(mark "$log")
    pm=$(mark "$plc_log")
    hm=$(mark "$plc_host_log")
    plc_site
    await "$log" "the PLC's trip is TRIPPED" 60 "$m"
    await "$log" "lease accepted" 20 "$m"
    sleep 3
    plc_say status
    local latched=$answer held_at
    held_at=$(tail -n 1 "$battery_log")
    local left=0
    left=$(tail -n "+$((pm + 1))" "$plc_log" | grep -c "^plc event " || true)
    await "$plc_host_log" "health=\".*the PLC's trip TRIPPED\"" 15 "$hm"
    hm=$(mark "$plc_host_log")
    plc_say press
    await "$plc_log" "^plc event .* state=RUNNING relay1=1 relay2=1 " 5 "$pm"
    await "$log" "output $setpoint_w W, $setpoint_var var, .*the battery reads $setpoint_w W and $setpoint_var var, the PLC's trip is RUNNING" 30 "$m"
    await "$plc_host_log" "health=\".*the PLC's trip RUNNING\"" 25 "$hm"
    stop "$gateway_pid"
    gateway_pid=
    kill_node
    stop "$bus_pid"
    bus_pid=
    stop "$battery_pid"
    battery_pid=
    stop "$plc_pid"
    plc_pid=
    stop "$host_pid"
    host_pid=

    local stop_age trip_after trip_by later wrong
    read -r stop_age trip_after trip_by later wrong < <(check8_trip "$plc_timeout_ms" "$plc_scan_ms" "$plc_wait_ms" "$plc_low_tenths" "$plc_fresh_ms" <"$sub/plc-after-kill.txt")
    [[ -n "${wrong:-}" ]] || fail "check 8 couldn't be worked out over $over"
    local summary="STOPPING $stop_age ms after the last beat (bound $((plc_timeout_ms + 2 * plc_scan_ms)) ms), TRIPPED $trip_after ms later on the $trip_by"
    if ((wrong == 0)); then
        plc_checks+="check 8, over $over, the PLC trips on its own: $summary: PASS"$'\n'
    else
        plc_checks+="check 8, over $over, the PLC trips on its own: $summary, $wrong rules broken: FAIL"$'\n'
        plc_passed=false
    fi
    local enable_age at_timeout zero_age open_age
    read -r enable_age at_timeout zero_age open_age wrong < <(check9_battery "$setpoint_w" "$battery_timeout_ms" <"$sub/battery-after-kill.txt")
    [[ -n "${wrong:-}" ]] || fail "check 9 couldn't be worked out over $over"
    summary="the enable dropped $enable_age ms after the last beat, $at_timeout W at the battery's own $battery_timeout_ms ms, 0 W at $zero_age ms, the contactor open at $open_age ms"
    if ((wrong == 0)); then
        plc_checks+="check 9, over $over, the battery stops on the PLC's enable: $summary: PASS"$'\n'
    else
        plc_checks+="check 9, over $over, the battery stops on the PLC's enable: $summary, $wrong rules broken: FAIL"$'\n'
        plc_passed=false
    fi
    if ((left == 0)) && [[ "$latched" == *" state=TRIPPED relay1=0 relay2=0 "* && "$held_at" == *" output_w=0 "*" plc_enable=0 contactor=open"* ]]; then
        plc_checks+="latch, over $over: with the node and the gateway back and leases arriving, the PLC stayed TRIPPED and the battery at 0 W until a press, and a press brought it back: PASS"$'\n'
    else
        plc_checks+="latch, over $over: $left PLC events before the press; the PLC said \"$latched\"; the battery said \"$held_at\": FAIL"$'\n'
        plc_passed=false
    fi
}

# Drill 2, over JSON lines and then over Sparkplug.
plc_drills() {
    [[ -x "$python" ]] || fail "drill 2 needs the venv $python with pymodbus: run scripts/ci.sh once, or python3 -m venv .venv && .venv/bin/pip install -r sim/battery/requirements.txt"
    [[ -f "$plc_lib" ]] || fail "drill 2 needs the compiled trip program $plc_lib: run scripts/plc-check.sh compile"
    plc_drill "JSON lines"
    start_broker
    plc_drill Sparkplug
    stop "$watch_pid"
    watch_pid=
    stop "$broker_pid"
    broker_pid=
}

# Check 2. The host's record file holds each record it kept, in the order it
# kept them.
check2() {
    local sequences stored misplaced other lost_sent last lost left first final still covered
    sequences=$(grep -F "\"stream\":$stream," "$records" | sed -E 's/.*"sequence":([0-9]+),.*/\1/' || true)
    stored=$(grep -c . <<<"$sequences" || true)
    misplaced=$(awk 'NF && NR != $1 { print "line " NR " holds " $1 }' <<<"$sequences" | head -n 3)
    other=$(grep -v -c -F "\"stream\":$stream," "$records" || true)
    lost_sent=$(grep -F "\"stream\":$stream," "$records" | grep -c '"lost":[1-9]' || true)
    IFS='|' read -r last lost < <(sqlite3 -batch -noheader "$store" 'SELECT last_sequence, lost FROM stream;')
    IFS='|' read -r left first final < <(
        sqlite3 -batch -noheader "$store" \
            'SELECT count(*), coalesce(min(sequence), 0), coalesce(max(sequence), 0) FROM samples;'
    )
    [[ -n "${lost:-}" && -n "${final:-}" ]] || fail "couldn't read the gateway's store"
    if ((left == 0)); then
        still="the store is empty"
        covered=$((stored == last))
    else
        still="the store still holds $first to $final"
        ((left > 1)) || still="the store still holds $first"
        covered=$((first <= stored + 1 && final == last && final - first + 1 == left))
    fi
    if ((stored > 0 && covered && other == 0 && lost == 0 && lost_sent == 0)) && [[ -z "$misplaced" ]]; then
        say "check 2, every sample stored exactly once: the host kept 1 to $stored, $still, the gateway numbered up to $last, and none was lost: PASS"
    else
        say "check 2, every sample stored exactly once: the host kept $stored records ($other from another stream), $still, the gateway numbered up to $last, and the stream lost $lost: FAIL"
        [[ -z "$misplaced" ]] || sed 's/^/    /' <<<"$misplaced" >&2
        passed=false
    fi
}

# The drill's verdict, once every check has had its say.
finish() {
    if [[ "$passed" == true ]]; then
        say "PASS, in $SECONDS s; the logs are in $dir"
    else
        fail "a check failed"
    fi
}

# For --netem. Ends the drill with SKIP and why. netem_setup has already
# checked the ruleset, so a run that can't shape the link still finds a
# rule this nft rejects.
netem_skip() {
    say "SKIP: --netem $profile $*"
    exit 0
}

# The drill's nftables ruleset, as nft -f reads it. nftables 1.0.2, Ubuntu
# 22.04's, gives `ct original proto-dst` no type unless an earlier
# expression in the rule names the transport protocol, so each such rule
# starts with `meta l4proto tcp`.
netem_ruleset() {
    cat <<NFT
table inet $netem_table {
    chain forward_to_broker {
        type nat hook output priority -100; policy accept;
        oifname "lo" ip daddr 127.0.0.1 tcp dport $netem_port dnat ip to 127.0.0.1:$broker_port
    }
    chain steer {
        type filter hook output priority 0; policy accept;
        meta l4proto tcp ct original proto-dst $netem_port meta priority set 1:30
    }
    chain cut {
        type filter hook input priority 0; policy accept;
    }
}
NFT
}

# The rule netem_cut adds to the cut chain, as nft's arguments.
netem_cut_rule=(meta l4proto tcp ct original proto-dst "$netem_port" drop)

# Checks the ruleset and the cut rule with nft -c, which asks the kernel
# without changing anything: here if this process may change nftables,
# otherwise in a new user and network namespace (unshare -rn), where it
# may. Fails on a rule nft rejects, and on a `ct original proto-dst` with
# no `meta l4proto tcp` in front of it, which a newer nft accepts but
# 1.0.2 doesn't; says so when it can't run nft.
netem_check_rules() {
    local rules="$dir/netem-rules.nft" where= out
    PATH="$PATH:/usr/sbin:/sbin"
    { netem_ruleset; echo "add rule inet $netem_table cut ${netem_cut_rule[*]}"; } >"$rules"
    if grep 'ct original proto-dst' "$rules" | grep -qv 'meta l4proto tcp ct original proto-dst'; then
        fail "a rule in $rules matches ct original proto-dst without meta l4proto tcp in front of it, which nftables 1.0.2 rejects"
    fi
    if ! command -v nft >/dev/null; then
        say "couldn't check the ruleset with nft: no nft"
        return 0
    fi
    if nft list tables >/dev/null 2>&1; then
        where=here
    elif unshare -rn nft list tables >/dev/null 2>&1; then
        where="in a user namespace"
    else
        say "couldn't check the ruleset with nft: no CAP_NET_ADMIN, and unshare -rn doesn't work here"
        return 0
    fi
    if [[ "$where" == here ]]; then
        out=$(nft -c -f "$rules" 2>&1)
    else
        out=$(unshare -rn nft -c -f "$rules" 2>&1)
    fi || fail "$(nft --version) rejects the drill's ruleset ($rules):
$out"
    say "$(nft --version) accepts the drill's ruleset, checked $where with nft -c"
}

# What the profile does to the link: netem's arguments (none for flapping)
# and a description.
netem_profile() {
    case "$profile" in
        slow)
            netem_args=(delay 300ms 200ms)
            netem_text="300 ms of delay, give or take 200 ms"
            ;;
        lossy)
            netem_args=(delay 20ms reorder 10% 50% loss 2% duplicate 1%)
            netem_text="20 ms of delay, 10% reordered, 2% lost and 1% duplicated"
            ;;
        flapping)
            netem_args=()
            netem_text="dropping out for 3 s three times before each cut"
            ;;
    esac
}

# The bad link. nftables forwards the gateway's port to the broker's, marks
# that connection's packets, both ways, for htb class 1:30 on lo, whose leaf
# is netem, and holds an empty chain for the cuts. htb puts a packet whose
# priority names one of its classes in that class without any filter, and
# sends everything else straight through.
netem_setup() {
    local strict="${DRILL_NETEM_STRICT:-0}" missing=
    PATH="$PATH:/usr/sbin:/sbin"
    netem_check_rules
    if ! command -v nft >/dev/null; then
        missing="needs nft (sudo apt install nftables)"
    elif ! nft list tables >/dev/null 2>&1; then
        missing="needs CAP_NET_ADMIN, to change nftables and the qdiscs on lo (run it as root, or in a container with --cap-add=NET_ADMIN)"
    fi
    if [[ -n "$missing" ]]; then
        [[ "$strict" != 1 ]] || fail "--netem $profile $missing, and DRILL_NETEM_STRICT is 1"
        netem_skip "$missing"
    fi
    if nft list table inet "$netem_table" >/dev/null 2>&1; then
        fail "the nftables table inet $netem_table is already there, from another run; remove it with: nft delete table inet $netem_table"
    fi
    if ((${#netem_args[@]} > 0)); then
        command -v tc >/dev/null || netem_skip "needs tc (sudo apt install iproute2)"
        if tc qdisc show dev lo | grep -q ' root ' && ! tc qdisc show dev lo | grep -q '^qdisc noqueue 0: root'; then
            fail "lo already has a root qdisc ($(tc qdisc show dev lo | head -n 1)); remove it with: tc qdisc del dev lo root"
        fi
        netem_tc=true
        tc qdisc add dev lo root handle 1: htb 2>/dev/null || {
            netem_tc=false
            netem_skip "needs the htb qdisc, which this kernel lacks"
        }
        tc class add dev lo parent 1: classid 1:30 htb rate 10gbit quantum 200000
        tc qdisc add dev lo parent 1:30 handle 30: netem "${netem_args[@]}" 2>/dev/null ||
            netem_skip "needs the netem qdisc, which this kernel lacks (CONFIG_NET_SCHED_NETEM); the next run on a kernel with it is its real test"
    fi
    netem_nft=true
    netem_ruleset | nft -f -
    say "the gateway reaches the broker through 127.0.0.1:$netem_port: $netem_text"
}

# Drops every packet of the gateway's connection for $1 ms, at the input
# hook so that packets already on their way go too, and adds the cut to
# file $2, if given.
netem_cut() {
    local ms=$1 file=${2:-} start end
    nft add rule inet "$netem_table" cut "${netem_cut_rule[@]}"
    start=$(now_ms)
    sleep_until $((start + ms))
    end=$(now_ms)
    nft flush chain inet "$netem_table" cut
    if [[ -n "$file" ]]; then
        echo "$start $end" >>"$file"
    fi
}

# The time a gateway log line was written, in milliseconds since the epoch,
# from its leading RFC 3339 timestamp; nothing for no line.
logged_ms() {
    [[ -n "$1" ]] || return 0
    date -d "${1%% *}" +%s%3N
}

# How the cuts did against a bound: $1 cuts judged, the closest margin $2,
# the bound $3 and the unit $4, counted from each cut's start.
cut_against() {
    local count=$1 closest=$2 limit=$3 unit=$4
    if ((count == 0)); then
        echo "no cut had two samples past the $(seconds "$limit") s bound for $unit, so none could be judged"
    elif ((closest >= 0)); then
        echo "$count cuts had samples past the $(seconds "$limit") s bound for $unit, each last above 0 $unit at least $(seconds "$closest") s before it"
    else
        echo "$count cuts had samples past the $(seconds "$limit") s bound for $unit, the slowest still above 0 $unit $(seconds $((-closest))) s after it"
    fi
}

# The drill over a bad link: the Sparkplug setup, the gateway through the
# shaped port, two rounds of a 13 s cut (each after three short drops for
# flapping), then check 1 judged from the cuts, and check 2.
netem_run() {
    local round wrong judged margin var_judged var_margin summary before start end back ended noticed
    local noticed_in_cut=0 noticed_latest=0
    netem_profile
    prepare
    : >"$cuts"
    say "over Sparkplug B, through the bench's broker, over a bad link: $profile"
    netem_setup
    start_broker
    gateway_uplink=(--uplink sparkplug --broker "127.0.0.1:$netem_port" --certs "$certs")
    start_host
    start_gateway
    await "$gateway_log" "$steady" 60 0
    stream=$(sed -nE 's/.*telemetry store open .*stream=([0-9]+).*/\1/p' "$gateway_log" | head -n 1)
    say "started: the gateway is at 3000 W, on stream $stream"
    for round in 1 2; do
        if [[ "$profile" == flapping ]]; then
            say "round $round: three drops of 3 s, 4 s apart"
            for _ in 1 2 3; do
                netem_cut 3000
                sleep 4
            done
            m=$(mark "$gateway_log")
            await "$gateway_log" "$steady" 60 "$m"
        fi
        say "round $round: cutting the link for $(seconds $cut_ms) s"
        before=$(mark "$gateway_log")
        netem_cut "$cut_ms" "$cuts"
        read -r start end < <(tail -n 1 "$cuts")
        m=$(mark "$gateway_log")
        await "$gateway_log" "$steady" 90 "$m"
        back=$(now_ms)
        ended=$(logged_ms "$(tail -n "+$((before + 1))" "$gateway_log" | grep -m1 -F 'the connection to the broker ended' || true)")
        if [[ -z "$ended" ]]; then
            noticed="the gateway never logged the connection ending"
        elif ((ended <= end)); then
            noticed="the gateway logged the connection ending $(seconds $((ended - start))) s into the cut"
            noticed_in_cut=$((noticed_in_cut + 1))
            if ((ended - start > noticed_latest)); then
                noticed_latest=$((ended - start))
            fi
        else
            noticed="the gateway logged the connection ending only $(seconds $((ended - end))) s after the link came back"
        fi
        say "  $noticed, and was at 3000 W again within $(seconds $((back - end))) s of the link's return"
    done
    stop "$gateway_pid"
    stop "$host_pid"
    stop "$watch_pid"
    watch_pid=
    stop "$broker_pid"
    broker_pid=
    passed=true
    grep -F "\"stream\":$stream," "$records" |
        sed -E 's/.*"time_ms":([0-9]+),"output_w":(-?[0-9]+),"output_var":(-?[0-9]+),.*/\1 \2 \3/' >"$dir/samples.txt" || true
    read -r wrong judged margin var_judged var_margin < <(
        check1_cuts "$duration_ms" "$grace_ms" "$bound_ms" "$var_bound_ms" "$cuts" "$dir/samples.txt"
    )
    [[ -n "${var_margin:-}" ]] || fail "check 1 couldn't be worked out"
    summary="$(cut_against "$judged" "$margin" "$bound_ms" W); $(cut_against "$var_judged" "$var_margin" "$var_bound_ms" var)"
    if ((wrong == 0 && judged == 2 && var_judged == 2 && margin >= 0 && var_margin >= 0)); then
        say "check 1, over a bad link, after each cut the output only moves toward 0 W and 0 var: $summary: PASS"
    else
        say "check 1, over a bad link, after each cut the output only moves toward 0 W and 0 var: $summary, $wrong samples wrong: FAIL"
        passed=false
    fi
    check2
    # Check 6. The gateway's MQTT client hears nothing once a cut starts, so
    # it pings, and ends the session when no PINGRESP comes: within the
    # keepalive plus the PINGRESP timeout of the last thing it heard, which
    # is well inside a cut.
    if ((noticed_in_cut == 2)); then
        say "check 6, the gateway notices a silent link within the cut: it logged the connection ending inside both cuts, at most $(seconds "$noticed_latest") s in: PASS"
    else
        say "check 6, the gateway notices a silent link within the cut: it logged the connection ending inside $noticed_in_cut of 2 cuts: FAIL"
        passed=false
    fi
    finish
}

command -v sqlite3 >/dev/null || {
    echo "outage-drill: needs sqlite3, to read the gateway's store: sudo apt install sqlite3" >&2
    exit 2
}

case "${1:-}" in
    "" | --sparkplug) ;;
    --slow-disk)
        slow_disk
        exit 0
        ;;
    --netem)
        netem_run
        exit 0
        ;;
    --plc)
        prepare
        plc_drills
        printf '%s' "$plc_checks" | while IFS= read -r line; do say "$line"; done
        [[ "$plc_passed" == true ]] || fail "drill 2 failed"
        say "PASS, in $SECONDS s; the logs are in $dir"
        exit 0
        ;;
    --battery)
        # Phase 5 and its checks (3, 10, 11 and 12) alone.
        prepare
        battery_phases
        printf '%s' "$check3$node_checks" | while IFS= read -r line; do say "$line"; done
        [[ "$check3_passed" == true ]] || fail "check 3 failed"
        [[ "$node_passed" == true ]] || fail "the node's checks failed"
        say "PASS, in $SECONDS s; the logs are in $dir"
        exit 0
        ;;
    *)
        echo "usage: scripts/outage-drill.sh [--sparkplug | --slow-disk | --battery | --plc | --netem slow|lossy|flapping]" >&2
        exit 2
        ;;
esac

prepare
if [[ "$sparkplug" == true ]]; then
    say "over Sparkplug B, through the bench's broker"
    start_broker
fi
start_host
start_gateway
await "$gateway_log" "$steady" 20 0
stream=$(sed -nE 's/.*telemetry store open .*stream=([0-9]+).*/\1/p' "$gateway_log" | head -n 1)
say "started: the gateway is at 3000 W, on stream $stream"

# The link's bytes in steady state, as the host counted them: its summary
# lines over a stretch with no outage, the first line's bytes left out since
# they came before the stretch began.
say "steady: counting the link's bytes for ${steady_s} s"
m=$(mark "$host_log")
sleep "$steady_s"
steady_lines=$(tail -n "+$((m + 1))" "$host_log" | grep -F ' telemetry: ' || true)
steady_reconnects=$(tail -n "+$((m + 1))" "$host_log" | grep -c -F "$host_arrival" || true)

say "phase 1, host stopped: stopping the host"
m=$(mark "$gateway_log")
stop "$host_pid"
last=$(last_lease)
await "$gateway_log" "output 0 W, .*lease lapsed" 20 "$m"
# Past the bound, with a sample to show it, before the next lease can come.
sleep_until $((last + bound_ms + sample_ms + 500))
say "  the lease lapsed and the output is at 0 W, with $(waiting "$found") samples waiting; starting the host"
m=$(mark "$gateway_log")
start_host
await "$gateway_log" "$born" 15 "$m"
await "$gateway_log" "$steady" 25 "$m"
say "  reconnected, the backlog went up, and the gateway is back at 3000 W"

say "phase 2, host frozen: stopping the host with SIGSTOP"
m=$(mark "$gateway_log")
kill -STOP "$host_pid"
last=$(last_lease)
if [[ "$sparkplug" == true ]]; then
    # The broker gives up on the host after one and a half keepalives
    # (7.5 s), publishes its will, and the gateway leaves.
    await "$gateway_log" "the connection to the broker ended" 20 "$m"
    gave_up="the broker published the frozen host's will, and the gateway left"
else
    await "$gateway_log" "the host acknowledged nothing for 5 s" 15 "$m"
    gave_up="the gateway gave up on the host after 5 s"
fi
await "$gateway_log" "output 0 W, .*lease lapsed" 20 "$m"
sleep_until $((last + bound_ms + sample_ms + 500))
say "  $gave_up, and the output is at 0 W, with $(waiting "$found") samples waiting; resuming the host"
m=$(mark "$gateway_log")
kill -CONT "$host_pid"
await "$gateway_log" "$steady" 30 "$m"
say "  the backlog went up, and the gateway is back at 3000 W"

say "phase 3, gateway restarted while the host is down: stopping the host"
stop "$host_pid"
last=$(last_lease)
sleep 1
stop "$gateway_pid"
m=$(mark "$gateway_log")
start_gateway
restarted=$(tail -n 1 "$starts")
await "$gateway_log" " INFO output " 10 "$m"
# Until the last lease would have run out, and a few samples after. What the
# output did meanwhile is for check 1 to judge.
sleep_until $((last + duration_ms + 3 * sample_ms))
say "  restarted $(seconds $((restarted - last))) s after the host's last lease, inside its $(seconds $duration_ms) s; starting the host once that lease would have run out"
m=$(mark "$gateway_log")
start_host
await "$gateway_log" "lease accepted" 15 "$m"
await "$gateway_log" "$steady" 25 "$m"
say "  a lease quoting the new boot nonce came, and the gateway is back at 3000 W"

# Over Sparkplug, the gateway must die born, so it's killed before the broker
# gives up on the frozen host (7.5 s), with 5 samples waiting rather than 8.
if [[ "$sparkplug" == true ]]; then
    kill_waiting=5
    kill_pattern=', ([5-9]|[1-9][0-9]+) unacknowledged, '
else
    kill_waiting=8
    kill_pattern=', ([89]|[1-9][0-9]+) unacknowledged, '
fi
say "phase 4, gateway killed: freezing the host until $kill_waiting samples wait"
m=$(mark "$gateway_log")
kill -STOP "$host_pid"
await "$gateway_log" "$kill_pattern" 25 "$m"
waited=$(waiting "$found")
if [[ "$sparkplug" == true ]]; then
    if grep -q "the connection to the broker ended" < <(tail -n "+$((m + 1))" "$gateway_log"); then
        fail "the broker gave up on the frozen host before $kill_waiting samples waited, so the gateway wouldn't die born"
    fi
    # The birth the host heard last, whose bdSeq the gateway's will carries.
    killed_bd_seq=$(sed -nE 's/.* INFO birth site="[^"]*" bd_seq=([0-9]+) .*/\1/p' "$host_log" | tail -n 1)
    host_mark=$(mark "$host_log")
fi
kill -KILL "$gateway_pid"
wait "$gateway_pid" 2>/dev/null || true
say "  killed the gateway with $waited samples waiting; resuming the host and starting the gateway again"
kill -CONT "$host_pid"
if [[ "$sparkplug" == true ]]; then
    # Judged in check 4. Nothing the gateway sent could be its NDEATH: it
    # died at once, so only the broker could have published it, as its will.
    will_heard=false
    if [[ -n "$killed_bd_seq" ]] &&
        within "$host_log" " INFO death site=\"[^\"]*\" bd_seq=$killed_bd_seq( |\$)" 10 "$host_mark"; then
        will_heard=true
    fi
fi
m=$(mark "$gateway_log")
start_gateway
await "$gateway_log" "telemetry store open" 10 "$m"
again=$(sed -nE 's/.* stream=([0-9]+) .* unacknowledged=([0-9]+).*/\1 \2/p' <<<"$found")
read -r restream kept <<<"$again"
[[ "$restream" == "$stream" ]] || fail "the gateway came back on stream $restream, not $stream"
((kept >= waited)) || fail "the gateway came back with $kept samples waiting, not $waited"
await "$gateway_log" "$steady" 25 "$m"
say "  it came back on stream $stream with $kept samples waiting, sent them, and is back at 3000 W"

stop "$gateway_pid"
stop "$host_pid"

if [[ "$sparkplug" == true ]]; then
    # Judged in check 4: still connected after all four phases.
    watch_alive=false
    if kill -0 "$watch_pid" 2>/dev/null && ! grep -q 'watch: the connection ended' "$watch_log"; then
        watch_alive=true
    fi
    stop "$watch_pid"
    watch_pid=
    stop "$broker_pid"
    broker_pid=
else
    battery_phases
fi

passed=true

# Check 1. The samples of the gateway's stream, from the host's record file,
# in the order the host kept them, which is sequence order: their time and
# output, real and reactive. The leases the host sent: when, and the boot
# nonce each quoted.
grep -F "\"stream\":$stream," "$records" |
    sed -E 's/.*"time_ms":([0-9]+),"output_w":(-?[0-9]+),"output_var":(-?[0-9]+),.*/\1 \2 \3/' >"$dir/samples.txt" || true
sed -nE 's/.* sending a lease .* boot_nonce=([0-9]+) .* sent_ms=([0-9]+).*/\2 \1/p' "$host_log" >"$dir/leases.txt"
read -r wrong lapses margin var_lapses var_margin restarted held_over < <(
    check1_judge "$duration_ms" "$grace_ms" "$bound_ms" "$var_bound_ms" "$starts" "$dir/leases.txt" "$dir/samples.txt"
)
[[ -n "${held_over:-}" ]] || fail "check 1 couldn't be worked out"
# How the lapses that outlasted a bound did against it: $1 lapses, the closest
# margin $2, the bound $3, and the unit $4.
against() {
    local count=$1 closest=$2 limit=$3 unit=$4
    if ((count == 0)); then
        echo "no lapse lasted past the $(seconds "$limit") s bound for $unit, so none could be judged"
    elif ((closest >= 0)); then
        echo "$count lapses lasted past the $(seconds "$limit") s bound for $unit, each last above 0 $unit at least $(seconds "$closest") s before it"
    else
        echo "$count lapses lasted past the $(seconds "$limit") s bound for $unit, the slowest still above 0 $unit $(seconds $((-closest))) s after it"
    fi
}
judged="$(against "$lapses" "$margin" "$bound_ms" W); $(against "$var_lapses" "$var_margin" "$var_bound_ms" var)"
summary="$judged; after the restarts, $restarted samples were 0 W and 0 var until a lease quoted the new boot nonce, $held_over of them while the last lease before would still have held"
if ((wrong == 0 && lapses >= 2 && var_lapses >= 2 && held_over >= 2)); then
    say "check 1, without a valid lease the output only moves toward 0 W and 0 var: $summary: PASS"
else
    say "check 1, without a valid lease the output only moves toward 0 W and 0 var: $summary, $wrong samples wrong: FAIL"
    passed=false
fi

check2

if [[ "$sparkplug" == true ]]; then
    # Check 4. From the host's log: it heard every birth the gateway logged,
    # it never heard data from the site while it wasn't born (it would have
    # asked for a rebirth, and logged it), and the killed gateway's will
    # reached it (phase 4).
    births=$(grep -c ' INFO birth site=' "$host_log" || true)
    borns=$(grep -c "$born" "$gateway_log" || true)
    unborn=$(grep -c 'lost track of the site' "$host_log" || true)
    will="the host heard the NDEATH with bdSeq ${killed_bd_seq:-?}"
    [[ "$will_heard" == true ]] || will="the host never heard an NDEATH with bdSeq ${killed_bd_seq:-?}"
    read -r watched_births watched_deaths watched_data watched_unborn watched_bad < <(check4_watch <"$watch_log")
    [[ -n "${watched_bad:-}" ]] || fail "check 4 couldn't be worked out from the watcher's log"
    stayed="it stayed connected throughout"
    [[ "$watch_alive" == true ]] || stayed="its connection ended before the drill did"
    summary="the gateway was born $borns times and the host heard $births NBIRTHs, and asked for $unborn rebirths for data from a site that wasn't born; a watcher of the site's topics saw $watched_births NBIRTHs, $watched_deaths NDEATHs and $watched_data NDATA, $watched_unborn of them while the site wasn't born and $watched_bad unreadable, and $stayed; after the gateway's kill -9, $will"
    if ((births >= 5 && births == borns && unborn == 0 && watched_births == borns && watched_data > 0 &&
        watched_unborn == 0 && watched_bad == 0)) && [[ "$will_heard" == true && "$watch_alive" == true ]]; then
        say "check 4, the host hears each birth before any data, and a killed gateway's will: $summary: PASS"
    else
        say "check 4, the host hears each birth before any data, and a killed gateway's will: $summary: FAIL"
        passed=false
    fi

    # Check 5. The historical records the host counted, each one a record
    # that came flagged is_historical, then the records it kept, in sequence order (as
    # check 2 found them): how many came from history and how many live, and
    # how close each came after the one before, by the time it carries. Only
    # records of the same gateway run are compared: a run takes its first
    # sample as it starts, which can be soon after the last run's last one.
    # And two things that must never happen: a record the host already held
    # coming without the flag (it can only have been sent again), which the
    # host counts as unflagged, and an NDATA whose metrics disagree on the
    # time or the flag, which it can't read as a record and skips.
    read -r replays_heard unflagged unflagged_lines summary_lines < <(check5_counts <"$host_log")
    unreadable=$(grep -c 'skipped a message.*NotARecord' "$host_log" || true)
    least_ms=$((sample_ms / 4))
    grep -F "\"stream\":$stream," "$records" |
        sed -nE 's/.*"replay":(true|false),.*"time_ms":([0-9]+),.*/\2 \1/p' >"$dir/kept.txt" || true
    read -r kept_replays kept_live near closest < <(check5_spacing "$least_ms" "$starts" "$dir/kept.txt")
    [[ -n "${closest:-}" ]] || fail "check 5 couldn't be worked out"
    summary="the host heard $replays_heard records flagged is_historical, $unflagged it already held without the flag, and $unreadable it couldn't read as one record, and of the $((kept_replays + kept_live)) records it kept, $kept_replays from history and $kept_live live, the closest came $closest ms after the one before, by the times they carry ($least_ms ms at least)"
    if ((replays_heard > 0 && unflagged == 0 && unreadable == 0 && unflagged_lines == summary_lines && summary_lines > 0 &&
        kept_replays > 0 && kept_live > 0 && near == 0 && closest >= least_ms)); then
        say "check 5, history comes back flagged, with its original times: $summary: PASS"
    else
        say "check 5, history comes back flagged, with its original times: $summary, $near too close: FAIL"
        passed=false
    fi
fi

# The bandwidth, measured rather than checked: it fails only if the drill
# couldn't measure it. Each of the host's summary lines carries the
# messages and bytes since the line before, by kind, and the time since the
# site's birth.
# Steady: the lines of the steady stretch after its first, over the time
# they cover. A replay: every line of the drill, since every replayed record
# is counted in one. A field missing from a line, or one that isn't a whole
# number, is counted in `missing` and fails the measurement, rather than
# being added in as some number.
bandwidth() {
    local steady_ms steady_live steady_live_bytes steady_up steady_leases steady_lease_bytes
    local steady_acks steady_ack_bytes steady_replayed steady_health steady_health_bytes steady_missing
    local replays replay_bytes replay_missing figures
    read -r steady_ms steady_live steady_live_bytes steady_up steady_leases steady_lease_bytes steady_acks steady_ack_bytes steady_replayed steady_health steady_health_bytes steady_missing < <(
        bandwidth_steady <<<"$steady_lines"
    )
    read -r replays replay_bytes replay_missing < <(
        grep -F ' telemetry: ' "$host_log" |
            bandwidth_replays
    )
    if ((steady_missing == 0 && replay_missing == 0 && steady_reconnects == 0 && steady_replayed == 0 &&
        steady_live >= steady_s * 3 / 4 && steady_ms > 0 && steady_leases > 0 && steady_acks > 0 && steady_health > 0 && replays > 0)); then
        figures=$(awk -v ms="$steady_ms" -v live="$steady_live" -v live_bytes="$steady_live_bytes" -v up="$steady_up" \
            -v health="$steady_health" -v health_bytes="$steady_health_bytes" \
            -v leases="$steady_leases" -v lease_bytes="$steady_lease_bytes" -v acks="$steady_acks" -v ack_bytes="$steady_ack_bytes" \
            -v replays="$replays" -v replay_bytes="$replay_bytes" -v flagged="$flagged" 'BEGIN {
                day = 86400000 / ms
                down = lease_bytes + ack_bytes
                each = replay_bytes / replays
                printf "steady over %.1f s, %d records of %.0f bytes each and %d health reports of %.0f bytes each up, and %d leases of %.0f bytes each and %d acknowledgments of %.0f bytes each down: ", ms / 1000, live, live_bytes / live, health, health_bytes / health, leases, lease_bytes / leases, acks, ack_bytes / acks
                printf "%.0f bytes a second up and %.0f down, so %.1f MB a day up and %.1f MB down; ", up * 1000 / ms, down * 1000 / ms, up * day / 1e6, down * day / 1e6
                printf "%d %s records, %.0f bytes each, so a day of samples replays as %.1f MB", replays, flagged, each, each * 86400 / 1e6
            }')
        say "bandwidth, $counted: $figures"
    else
        say "bandwidth: couldn't be measured ($((steady_missing + replay_missing)) fields missing or not numbers in the host's summary lines; $steady_reconnects reconnects and $steady_replayed replayed bytes in the steady stretch, $steady_live records, $steady_health health reports, $steady_leases leases and $steady_acks acknowledgments over $steady_ms ms; $replays replays in the drill): FAIL"
        passed=false
    fi
}

# Check 7. The site's health, as the host heard it: the health in each of
# its summary lines, the latest report when the line was written. The
# outages run past a lease, so the host should hear the lease both valid and
# lapsed, and never a state the lease's timing rules out.
read -r health_valid health_lapsed health_never health_wrong < <(check7_health "$duration_ms" "$grace_ms" <"$host_log")
summary="of the host's summary lines, $health_valid said the lease was valid, $health_lapsed lapsed and $health_never not yet held, and $health_wrong said something the lease's timing rules out"
if ((health_valid > 0 && health_lapsed > 0 && health_wrong == 0)); then
    say "check 7, the host hears the site's health: $summary: PASS"
else
    say "check 7, the host hears the site's health: $summary: FAIL"
    passed=false
fi

if [[ "$sparkplug" == true ]]; then
    bandwidth
    finish
    exit 0
fi

# Checks 3, 10, 11 and 12, worked out in phase 5.
printf '%s' "$check3$node_checks" | while IFS= read -r line; do say "$line"; done
[[ "$check3_passed" == true ]] || passed=false
[[ "$node_passed" == true ]] || passed=false

bandwidth
finish
