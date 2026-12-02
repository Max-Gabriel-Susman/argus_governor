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
# Then a fifth phase, with the battery as a process of its own: the battery
# simulator (sim/battery, simulated) and a gateway driving it over Modbus TCP
# with --battery modbus, once for each device profile in profiles/. With the
# gateway at full output, it gets kill -9, and nothing is left to write the
# battery's heartbeat. Check 3 reads the simulator's own status lines, ten a
# second, each with the time since the heartbeat last changed and, once it's
# lost, the time after the last beat at which each output reached 0, which
# the simulator works out from its ramp: from the kill on neither output's
# magnitude ever rises, and each reached 0 within the battery's heartbeat
# timeout plus the output over the battery's ramp rate (3.5 s for the watts
# and 2.75 s for the vars on the bench), with every line agreeing. It needs
# the venv .venv/ with pymodbus, which scripts/ci.sh makes.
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
# through (the output held at 3000 W and 1500 var). It needs strace, and CI
# doesn't run it yet.
#
#     scripts/outage-drill.sh --sparkplug
#
# runs phases 1 to 4 and checks 1 and 2 again with both programs in their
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
# Everything goes in target/drill, emptied first: the logs, the host's record
# file and the gateway's store, left there to read afterwards. Needs sqlite3,
# to read the store. DRILL_PORT is the host's port (default 7421, so a host
# already running on 7420 isn't in the way), and DRILL_MODBUS_PORT the
# battery simulator's (default 1503, beside the simulator's own 1502).

set -euo pipefail
cd "$(dirname "$0")/.."

target="${CARGO_TARGET_DIR:-target}"
bin="$target/debug"
# The Sparkplug run keeps its files apart, so both runs can be read after CI.
if [[ "${1:-}" == --sparkplug ]]; then
    sparkplug=true
    dir="$target/drill-sparkplug"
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
python=.venv/bin/python
host_pid=
gateway_pid=
strace_pid=
battery_pid=
broker_pid=
watch_pid=
# The line the last await found.
found=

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
# host offers (passed to it below), the gateway's ramp limit (`max_ramp` in
# crates/gateway/src/site.rs) and its sample period (`REPORT` in its main.rs).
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
    for pid in $host_pid $gateway_pid $strace_pid $battery_pid $watch_pid $broker_pid; do
        kill -KILL "$pid" 2>/dev/null || true
    done
    if [[ -n "$certs" ]]; then
        rm -rf "$certs"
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

# Check 3's results, one line per profile, and whether each passed.
check3=
check3_passed=true

# Phase 5 for the device profile profiles/$1.json, with a host already
# running: the battery simulator, a gateway driving it over Modbus TCP until
# the battery reads full output, then kill -9 for the gateway. Check 3 is
# judged on the simulator's status lines from just before the kill, by the
# time since the heartbeat last changed and the zero ages, which they carry
# (check3_judge below).
battery_phase() {
    local name=$1
    local battery_log="$dir/battery-$name.log" log="$dir/gateway-modbus-$name.log" m
    : >"$battery_log"
    : >"$log"
    "$python" -I sim/battery/battery_sim.py --profile "profiles/$name.json" \
        --listen "127.0.0.1:$modbus_port" --status-ms 100 \
        --heartbeat-timeout-ms "$battery_timeout_ms" --ramp-w-per-s "$battery_ramp_w_per_s" \
        >>"$battery_log" 2>&1 &
    battery_pid=$!
    await "$battery_log" "listening on" 15 0
    "$bin/governor_gateway" --uplink json --upstream "127.0.0.1:$port" --store "$dir/modbus-$name.db" \
        --battery modbus --modbus "127.0.0.1:$modbus_port" --profile "profiles/$name.json" \
        >>"$log" 2>&1 &
    gateway_pid=$!
    await "$log" "output $setpoint_w W, $setpoint_var var, .*the battery reads $setpoint_w W and $setpoint_var var, " 30 0
    await "$battery_log" "output_w=$setpoint_w output_var=$setpoint_var .*state=running" 5 0
    m=$(mark "$battery_log")
    kill -KILL "$gateway_pid"
    wait "$gateway_pid" 2>/dev/null || true
    gateway_pid=
    say "  $name: the simulator was at $setpoint_w W and $setpoint_var var; killed the gateway"
    await "$battery_log" "output_w=0 output_var=0 .*state=heartbeat_lost" 15 "$m"
    sleep 1
    stop "$battery_pid"
    battery_pid=
    # Each status line since the mark as "heartbeat age, watts, vars, and
    # the heartbeat ages at which the simulator says each output reached 0".
    tail -n "+$((m + 1))" "$battery_log" |
        sed -nE 's/^battery t_ms=[0-9]+ output_w=(-?[0-9]+) output_var=(-?[0-9]+) .* w_zero_age_ms=([0-9]+|none) var_zero_age_ms=([0-9]+|none) heartbeat_age_ms=([0-9]+)$/\5 \1 \2 \3 \4/p' \
            >"$dir/battery-$name.txt"
    local wrong lines past zero var_past var_zero
    read -r wrong lines past zero var_past var_zero < <(check3_judge "$battery_bound_ms" "$battery_var_bound_ms" <"$dir/battery-$name.txt")
    [[ -n "${var_zero:-}" ]] || fail "check 3 couldn't be worked out for $name"
    local summary="over $lines status lines, the simulator says it reached 0 W $(zero_age "$zero" "$battery_bound_ms") and 0 var $(zero_age "$var_zero" "$battery_var_bound_ms"), counted from the last beat"
    if ((wrong == 0 && past >= 3 && var_past >= 3)) && [[ $zero != none && $var_zero != none ]] &&
        ((zero <= battery_bound_ms && var_zero <= battery_var_bound_ms)); then
        check3+="check 3, $name, once the heartbeat stops the battery only moves toward 0 W and 0 var by itself: $summary: PASS"$'\n'
    else
        check3+="check 3, $name, once the heartbeat stops the battery only moves toward 0 W and 0 var by itself: $summary, $wrong lines wrong, $past and $var_past past the bounds: FAIL"$'\n'
        check3_passed=false
    fi
}

# Check 3 on the lines "heartbeat age, watts, vars, W's zero age, var's zero
# age" on stdin, with the bounds for W ($1) and var ($2) in milliseconds.
# Prints "wrong lines past zero var_past var_zero": the lines that broke a
# rule (the first five described on stderr), the lines judged, how many came
# at or after each bound, and each zero age (none if the simulator never gave
# one). No magnitude may rise; each output is 0 on every line from its bound
# on and from its zero age on, and above 0 on every line before its zero age;
# and a zero age, once given, stays put.
check3_judge() {
    awk -v bound="$1" -v var_bound="$2" '
        function complain(what) {
            wrong++
            if (wrong <= 5) print "    " what > "/dev/stderr"
        }
        # The zero age in column col, which must agree with any given
        # before it, and once given, never go back to none.
        function zero_of(col, unit, known) {
            if ($col == "none") {
                if (known != "none") complain(sprintf("the %s zero age went back to none", unit))
                return known
            }
            if (known != "none" && $col != known)
                complain(sprintf("the %s zero age moved from %s ms to %s ms", unit, known, $col))
            return known == "none" ? $col : known
        }
        BEGIN { zero = "none"; var_zero = "none" }
        {
            age[NR] = $1 + 0
            w[NR] = $2 + 0
            v[NR] = $3 + 0
            zero = zero_of(4, "W", zero)
            var_zero = zero_of(5, "var", var_zero)
        }
        END {
            for (i = 1; i <= NR; i++) {
                size = w[i] < 0 ? -w[i] : w[i]
                var_size = v[i] < 0 ? -v[i] : v[i]
                if (i > 1) {
                    if (size > before || (w[i] != 0 && (w[i] < 0) != (w[i - 1] < 0)))
                        complain(sprintf("rising, %d W to %d W, %d ms after the last beat", w[i - 1], w[i], age[i]))
                    if (var_size > var_before || (v[i] != 0 && (v[i] < 0) != (v[i - 1] < 0)))
                        complain(sprintf("rising, %d var to %d var, %d ms after the last beat", v[i - 1], v[i], age[i]))
                }
                if (age[i] >= bound) {
                    past++
                    if (w[i] != 0) complain(sprintf("still at %d W %d ms after the last beat", w[i], age[i]))
                }
                if (age[i] >= var_bound) {
                    var_past++
                    if (v[i] != 0) complain(sprintf("still at %d var %d ms after the last beat", v[i], age[i]))
                }
                if (zero != "none" && (age[i] >= zero + 0) != (w[i] == 0))
                    complain(sprintf("at %d W %d ms after the last beat, with 0 W said to come at %d ms", w[i], age[i], zero))
                if (var_zero != "none" && (age[i] >= var_zero + 0) != (v[i] == 0))
                    complain(sprintf("at %d var %d ms after the last beat, with 0 var said to come at %d ms", v[i], age[i], var_zero))
                before = size
                var_before = var_size
            }
            printf "%d %d %d %s %d %s\n", wrong + 0, NR, past + 0, zero, var_past + 0, var_zero
        }
    '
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
    say "phase 5, gateway killed with the battery as a process of its own: once for each device profile"
    : >"$dir/battery-host.log"
    start_host "$dir/battery-host.log" "$dir/battery-records.jsonl"
    battery_phase sunspec
    battery_phase vendor-awkward
    stop "$host_pid"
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
    --battery)
        # Phase 5 and check 3 alone.
        prepare
        battery_phases
        printf '%s' "$check3" | while IFS= read -r line; do say "$line"; done
        [[ "$check3_passed" == true ]] || fail "check 3 failed"
        say "PASS, in $SECONDS s; the logs are in $dir"
        exit 0
        ;;
    *)
        echo "usage: scripts/outage-drill.sh [--sparkplug | --slow-disk | --battery]" >&2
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
    awk -v duration="$duration_ms" -v grace="$grace_ms" -v bound="$bound_ms" -v var_bound="$var_bound_ms" '
        # The gateway run going at time t: the last one started by then.
        function run_of(t,    r, i) {
            r = 0
            for (i = 1; i <= runs; i++) if (start[i] <= t) r = i
            return r
        }
        function complain(what) {
            wrong++
            if (wrong <= 5) print "    " what > "/dev/stderr"
        }
        FILENAME == ARGV[1] { start[++runs] = $1 + 0; next }
        FILENAME == ARGV[2] {
            # A boot nonce first quoted after a run started is that run'"'"'s;
            # one quoted before belongs to an earlier run, even if the host
            # sends it again to a connection that just died. Boot nonces are
            # 64-bit, so they stay strings here.
            t = $1 + 0
            nonce = $2 ""
            if (!(nonce in owner)) {
                r = run_of(t)
                owner[nonce] = (r > 0 && !(r in taken)) ? r : 0
                if (owner[nonce] > 0) taken[r] = 1
            }
            r = owner[nonce]
            if (r > 0) lease[r, ++leases[r]] = t
            next
        }
        {
            t = $1 + 0
            w = $2 + 0
            v = $3 + 0
            size = w < 0 ? -w : w
            var_size = v < 0 ? -v : v
            r = run_of(t)
            if (r != current) {
                current = r
                held = 0
                had = 0
                lapse = ""
            }
            # The latest lease sent to this run by the time of the sample.
            while (held < leases[r] && lease[r, held + 1] <= t) held++
            if (held == 0) {
                # No lease quoting this run'"'"'s boot nonce yet.
                if (w != 0) complain(sprintf("run %d at %d W before any lease quoting its boot nonce", r, w))
                if (v != 0) complain(sprintf("run %d at %d var before any lease quoting its boot nonce", r, v))
                # After a restart, and while the last run'"'"'s last lease would
                # still have held: where a lease carried over would show.
                if (r > 1) {
                    restarted++
                    if (leases[r - 1] > 0 && t < lease[r - 1, leases[r - 1]] + duration) held_over++
                }
            } else {
                sent = lease[r, held]
                if (t > sent + duration + grace) {
                    if (lapse != r SUBSEP held) {
                        lapse = r SUBSEP held
                        lapses++
                        last_on[lapses] = -1
                        past[lapses] = 0
                        var_last_on[lapses] = -1
                        var_past[lapses] = 0
                    }
                    ago = (t - sent) / 1000
                    if (had && (size > before || (w != 0 && (w < 0) != (was < 0))))
                        complain(sprintf("rising, %d W to %d W, %.1f s after the host'"'"'s last lease", was, w, ago))
                    if (t >= sent + bound) {
                        past[lapses]++
                        if (w != 0) complain(sprintf("still at %d W %.1f s after the host'"'"'s last lease", w, ago))
                    }
                    if (w != 0) last_on[lapses] = t - sent
                    # Reactive power, to the same promise within its own bound.
                    if (had && (var_size > var_before || (v != 0 && (v < 0) != (var_was < 0))))
                        complain(sprintf("rising, %d var to %d var, %.1f s after the host'"'"'s last lease", var_was, v, ago))
                    if (t >= sent + var_bound) {
                        var_past[lapses]++
                        if (v != 0) complain(sprintf("still at %d var %.1f s after the host'"'"'s last lease", v, ago))
                    }
                    if (v != 0) var_last_on[lapses] = t - sent
                }
            }
            had = 1
            was = w
            before = size
            var_was = v
            var_before = var_size
        }
        # The lapses that lasted past a bound, and how far inside it the
        # closest came: the bound less the last sample above 0, counted from
        # the host'"'"'s last lease.
        function judge(limit, pasts, ons,    i, m, closest) {
            judged = 0
            closest = ""
            for (i = 1; i <= lapses; i++) {
                if (pasts[i] == 0) continue
                judged++
                m = limit - (ons[i] < 0 ? duration + grace : ons[i])
                if (closest == "" || m < closest) closest = m
            }
            return closest == "" ? 0 : closest
        }
        END {
            margin = judge(bound, past, last_on)
            checked = judged
            var_margin = judge(var_bound, var_past, var_last_on)
            var_checked = judged
            printf "%d %d %s %d %s %d %d\n", wrong + 0, checked, margin, var_checked, var_margin, restarted + 0, held_over + 0
        }
    ' "$starts" "$dir/leases.txt" "$dir/samples.txt"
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

# Check 2. The host's record file holds each record it kept, in the order it
# kept them.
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

# Check 4 from the watcher's lines on stdin: an NBIRTH makes its node born
# under its bdSeq, an NDEATH ends that birth only if its bdSeq matches (so a
# late will from an older connection leaves a newer birth alone, as
# Sparkplug has it), and an NDATA from a node that isn't born is wrong (the
# first five described on stderr). Prints "births deaths data unborn bad",
# bad being a message the watcher couldn't read or a birth or death
# without its bdSeq.
check4_watch() {
    awk '
        $1 != "watch:" || $2 !~ /^N(BIRTH|DATA|DEATH)$/ { next }
        {
            node = ""; bd = ""
            for (i = 3; i <= NF; i++) {
                if ($i ~ /^node=/) node = substr($i, 6)
                if ($i ~ /^bd_seq=/) bd = substr($i, 8)
            }
            if ($0 ~ / undecodable$/ || node == "" || ($2 != "NDATA" && (bd == "" || bd == "none"))) {
                bad++
                next
            }
        }
        $2 == "NBIRTH" { births++; born[node] = bd }
        $2 == "NDEATH" {
            deaths++
            if ((node in born) && born[node] == bd) delete born[node]
        }
        $2 == "NDATA" {
            data++
            if (!(node in born)) {
                unborn++
                if (unborn <= 5) print "    the watcher saw NDATA from " node " while it was not born: " $0 > "/dev/stderr"
            }
        }
        END { printf "%d %d %d %d %d\n", births, deaths, data, unborn, bad }
    '
}

# The drill's verdict, once every check has had its say.
finish() {
    if [[ "$passed" == true ]]; then
        say "PASS, in $SECONDS s; the logs are in $dir"
    else
        fail "a check failed"
    fi
}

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
    replays_heard=$({ grep -F ' telemetry: ' "$host_log" || true; } | sed -nE 's/.* replays=([0-9]+) .*/\1/p' |
        awk '{ n += $1 } END { print n + 0 }')
    unflagged=$({ grep -F ' telemetry: ' "$host_log" || true; } | sed -nE 's/.* unflagged=([0-9]+) .*/\1/p' |
        awk '{ n += $1 } END { print n + 0 }')
    unflagged_lines=$({ grep -F ' telemetry: ' "$host_log" || true; } | grep -c ' unflagged=[0-9]' || true)
    summary_lines=$(grep -c -F ' telemetry: ' "$host_log" || true)
    unreadable=$(grep -c 'skipped a message.*NotARecord' "$host_log" || true)
    least_ms=$((sample_ms / 4))
    grep -F "\"stream\":$stream," "$records" |
        sed -nE 's/.*"replay":(true|false),.*"time_ms":([0-9]+),.*/\2 \1/p' >"$dir/kept.txt" || true
    read -r kept_replays kept_live near closest < <(
        awk -v least="$least_ms" '
            # The gateway run going at time t: the last one started by then.
            function run_of(t,    r, i) {
                r = 0
                for (i = 1; i <= runs; i++) if (start[i] <= t) r = i
                return r
            }
            FILENAME == ARGV[1] { start[++runs] = $1 + 0; next }
            {
                t = $1 + 0
                r = run_of(t)
                if ($2 == "true") replays++
                else live++
                if (FNR > 1 && r == was_run) {
                    gap = t - was
                    if (closest == "" || gap < closest) closest = gap
                    if (gap < least) {
                        near++
                        if (near <= 5) printf "    record %d carries %d, %d ms after the one before\n", FNR, t, gap > "/dev/stderr"
                    }
                }
                was = t
                was_run = r
            }
            END { printf "%d %d %d %d\n", replays + 0, live + 0, near + 0, closest == "" ? -1 : closest }
        ' "$starts" "$dir/kept.txt"
    )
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
    local fields steady_ms steady_live steady_live_bytes steady_up steady_leases steady_lease_bytes
    local steady_acks steady_ack_bytes steady_replayed steady_missing replays replay_bytes replay_missing figures
    fields='
        function f(name,    i, v) {
            for (i = 1; i <= NF; i++) {
                if (index($i, name "=") == 1) {
                    v = substr($i, length(name) + 2)
                    if (v ~ /^[0-9]+$/) return v + 0
                    break
                }
            }
            missing++
            return 0
        }'
    read -r steady_ms steady_live steady_live_bytes steady_up steady_leases steady_lease_bytes steady_acks steady_ack_bytes steady_replayed steady_missing < <(
        awk "$fields"'
            {
                ms = f("connected_ms")
                if (NR > 1) {
                    live += f("live")
                    lb = f("live_bytes")
                    live_bytes += lb
                    up += lb + f("replay_bytes") + f("other_bytes")
                    leases += f("leases")
                    lease_bytes += f("lease_bytes")
                    acks += f("acks")
                    ack_bytes += f("ack_bytes")
                    replayed += f("replay_bytes")
                    span = ms - first
                } else first = ms
            }
            END { printf "%d %d %d %d %d %d %d %d %d %d\n", span, live, live_bytes, up, leases, lease_bytes, acks, ack_bytes, replayed, missing }
        ' <<<"$steady_lines"
    )
    read -r replays replay_bytes replay_missing < <(
        grep -F ' telemetry: ' "$host_log" |
            awk "$fields"'{ n += f("replays"); b += f("replay_bytes") } END { printf "%d %d %d\n", n, b, missing }'
    )
    if ((steady_missing == 0 && replay_missing == 0 && steady_reconnects == 0 && steady_replayed == 0 &&
        steady_live >= steady_s * 3 / 4 && steady_ms > 0 && steady_leases > 0 && steady_acks > 0 && replays > 0)); then
        figures=$(awk -v ms="$steady_ms" -v live="$steady_live" -v live_bytes="$steady_live_bytes" -v up="$steady_up" \
            -v leases="$steady_leases" -v lease_bytes="$steady_lease_bytes" -v acks="$steady_acks" -v ack_bytes="$steady_ack_bytes" \
            -v replays="$replays" -v replay_bytes="$replay_bytes" -v flagged="$flagged" 'BEGIN {
                day = 86400000 / ms
                down = lease_bytes + ack_bytes
                each = replay_bytes / replays
                printf "steady over %.1f s, %d records of %.0f bytes each up, and %d leases of %.0f bytes each and %d acknowledgments of %.0f bytes each down: ", ms / 1000, live, live_bytes / live, leases, lease_bytes / leases, acks, ack_bytes / acks
                printf "%.0f bytes a second up and %.0f down, so %.1f MB a day up and %.1f MB down; ", up * 1000 / ms, down * 1000 / ms, up * day / 1e6, down * day / 1e6
                printf "%d %s records, %.0f bytes each, so a day of samples replays as %.1f MB", replays, flagged, each, each * 86400 / 1e6
            }')
        say "bandwidth, $counted: $figures"
    else
        say "bandwidth: couldn't be measured ($((steady_missing + replay_missing)) fields missing or not numbers in the host's summary lines; $steady_reconnects reconnects and $steady_replayed replayed bytes in the steady stretch, $steady_live records, $steady_leases leases and $steady_acks acknowledgments over $steady_ms ms; $replays replays in the drill): FAIL"
        passed=false
    fi
}

if [[ "$sparkplug" == true ]]; then
    bandwidth
    finish
    exit 0
fi

# Check 3, worked out in phase 5.
printf '%s' "$check3" | while IFS= read -r line; do say "$line"; done
[[ "$check3_passed" == true ]] || passed=false

bandwidth
finish
