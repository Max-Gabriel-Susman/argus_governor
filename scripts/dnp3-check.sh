#!/usr/bin/env bash
# The gateway's DNP3 outstation against an independent master: opendnp3's,
# through the pinned yadnp3 package (scripts/dnp3-requirements.txt) in the
# venv .venv/ inside the clone, made here if it isn't there. One command,
# ending in PASS or FAIL:
#
#     scripts/dnp3-check.sh
#
# It runs the gateway with --uplink dnp3 and its simulated node three
# times:
#   1. listening on a loopback port, with the master connecting to it;
#   2. dialing the master, which listens on a loopback port;
#   3. on a serial line at 19200 baud, 8N1: two pseudo-terminals the master
#      joins, one end the gateway's and the other the master's. The master
#      starts once the gateway's log says its end is open, since opening
#      the port throws away anything already waiting.
# Each time, the master (scripts/dnp3-master.py) runs for DNP3_SECONDS
# (default 12) and checks what it got: an integrity poll with every point's
# current value, a class 2 event on each of the five analog inputs for
# every record, in order and none twice, unsolicited responses carrying
# them, the restart indication cleared, the lease offline and not in force.
# Then the gateway, stopped with Ctrl-C, must exit 0, must not have refused
# a record, and must have deleted from its store what the master confirmed:
# at most 3 records left at the last report, the last few seconds'.
#
# Everything goes in target/dnp3-check: the logs and the stores, each made
# afresh. DNP3_PORT is the first loopback port (default 20200), and the
# second run uses the next. Needs python3 with its venv module.

set -euo pipefail
cd "$(dirname "$0")/.."

target="${CARGO_TARGET_DIR:-target}"
bin="$target/debug"
dir="$target/dnp3-check"
port="${DNP3_PORT:-20200}"
seconds="${DNP3_SECONDS:-12}"
gateway_pid=

say() {
    printf 'dnp3-check: %s\n' "$*"
}

fail() {
    printf 'dnp3-check: FAIL: %s\n' "$*" >&2
    printf 'dnp3-check: the logs are in %s\n' "$dir" >&2
    exit 1
}

cleanup() {
    if [[ -n "$gateway_pid" ]]; then
        { kill -KILL "$gateway_pid" && wait "$gateway_pid"; } 2>/dev/null || true
    fi
}
trap cleanup EXIT
trap 'exit 130' INT TERM

# Waits up to $3 seconds for a line of log $1 that matches the extended
# regular expression $2.
wait_for() {
    local log=$1 pattern=$2 limit=$3
    for _ in $(seq "$((limit * 10))"); do
        if grep -Eq "$pattern" "$log" 2>/dev/null; then
            return 0
        fi
        sleep 0.1
    done
    return 1
}

mkdir -p "$dir"
find "$dir" -maxdepth 1 -type f -name '*.db*' -delete

if [[ ! -x .venv/bin/python ]]; then
    python3 -m venv .venv
fi
.venv/bin/python -I -m pip install --quiet --disable-pip-version-check \
    --require-hashes --only-binary=:all: -r scripts/dnp3-requirements.txt

cargo build --quiet --package governor_gateway

# One run: $1 names it, $2 is the gateway's --dnp3 and $3 the master's
# arguments. The master starts first when it listens, so the gateway's
# first dial finds it.
run() {
    local name=$1 endpoint=$2 master_args=$3
    local log="$dir/$name-gateway.log" master_log="$dir/$name-master.log"
    local master_pid status
    say "$name: the gateway on ${endpoint}, the master with ${master_args}"
    # shellcheck disable=SC2086 # the master's arguments are words
    .venv/bin/python -I scripts/dnp3-master.py $master_args --seconds "$seconds" \
        >"$master_log" 2>&1 &
    master_pid=$!
    if [[ "$endpoint" == dial:* ]]; then
        wait_for "$master_log" "channel ChannelState.OPENING" 10 ||
            fail "$name: the master didn't start listening"
    elif [[ "$endpoint" == serial ]]; then
        wait_for "$dir/serial-line" "^/" 10 ||
            fail "$name: the master didn't make the serial line"
        endpoint="$(cat "$dir/serial-line")"
    fi
    "$bin/governor_gateway" --uplink dnp3 --dnp3 "$endpoint" \
        --store "$dir/$name.db" >"$log" 2>&1 &
    gateway_pid=$!
    if [[ "$name" == serial ]]; then
        wait_for "$log" "the DNP3 serial port is open" 10 ||
            fail "$name: the gateway didn't open its end of the serial line"
        : >"$dir/serial-line.open"
    fi
    status=0
    wait "$master_pid" || status=$?
    cat "$master_log"
    if ((status != 0)); then
        fail "$name: the master's checks failed"
    fi
    kill -INT "$gateway_pid"
    status=0
    wait "$gateway_pid" || status=$?
    gateway_pid=
    if ((status != 0)); then
        fail "$name: the gateway exited $status after Ctrl-C"
    fi
    if grep -q "the outstation refused" "$log"; then
        fail "$name: the gateway's outstation refused a record"
    fi
    local left
    left="$(grep -Eo '[0-9]+ unacknowledged' "$log" | tail -n 1 | cut -d' ' -f1)"
    if [[ -z "$left" ]] || ((left > 3)); then
        fail "$name: ${left:-no} records left in the store at the last report: the master's confirmations didn't delete them"
    fi
    say "$name: passed, $left records left in the store at the end"
}

run listen "listen:127.0.0.1:$port" "--connect $port"
run dial "dial:127.0.0.1:$((port + 1))" "--listen $((port + 1))"
: >"$dir/serial-line"
find "$dir" -maxdepth 1 -name serial-line.open -delete
run serial serial "--serial $dir/serial-line"
say PASS
