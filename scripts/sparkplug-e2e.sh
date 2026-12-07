#!/usr/bin/env bash
# The Sparkplug end-to-end run: the stand-in host and the gateway, each in
# its Sparkplug mode, through the bench's broker. One command, ending in PASS
# or FAIL:
#
#     scripts/sparkplug-e2e.sh
#
# It makes certificates in a temporary directory (scripts/make-certs.sh),
# starts the broker on a loopback port (scripts/broker.sh), then the host,
# offering 3000 W and 1500 var with a command port and a record file, and
# then the gateway. It checks, from both sides:
#   1. the site is born: the host hears an NBIRTH quoting the boot nonce the
#      gateway drew;
#   2. a lease arrives: the gateway accepts the host's leases and reaches
#      3000 W and 1500 var;
#   3. telemetry is acknowledged: the host keeps the gateway's records and
#      the gateway's store drains to at most the sample taken that second;
#   4. a command reaches the site: real-down on the host's command port, and
#      the gateway follows it to 2500 W;
#   5. the gateway stopped with Ctrl-C (SIGINT) leaves cleanly: it exits 0,
#      and the host hears its NDEATH and stops leasing it;
#   6. the host stopped with Ctrl-C leaves cleanly: it says it has left the
#      broker, the broker logs a clean disconnect, and it exits 0 (nothing
#      here watches its STATE: a_stopped_host_says_it_is_offline_and_its_sites_die
#      shows that the offline STATE goes out first);
#   7. the host's record file holds the gateway's stream from 1 on, each
#      sequence once and none missing.
#
# Everything goes in target/sparkplug-e2e, emptied first: the logs and the
# host's record file. The certificates go in a temporary directory, removed
# at the end. SPARKPLUG_PORT is the broker's port (default 18883, so a broker
# already on 8883 isn't in the way) and SPARKPLUG_COMMANDS_PORT the host's
# command port (default 7423). Needs mosquitto and openssl.

set -euo pipefail
cd "$(dirname "$0")/.."

target="${CARGO_TARGET_DIR:-target}"
bin="$target/debug"
dir="$target/sparkplug-e2e"
port="${SPARKPLUG_PORT:-18883}"
commands_port="${SPARKPLUG_COMMANDS_PORT:-7423}"
broker_log="$dir/broker.log"
host_log="$dir/host.log"
gateway_log="$dir/gateway.log"
records="$dir/records.jsonl"
store="$dir/telemetry.db"
certs=
broker_pid=
host_pid=
gateway_pid=
found=

setpoint_w=3000
setpoint_var=1500
stepped_w=2500

say() {
    printf 'sparkplug-e2e: %s\n' "$*"
}

fail() {
    printf 'sparkplug-e2e: FAIL: %s\n' "$*" >&2
    printf 'sparkplug-e2e: the logs are in %s\n' "$dir" >&2
    exit 1
}

# However it ends, nothing it started keeps running, and the keys go.
cleanup() {
    for pid in $gateway_pid $host_pid $broker_pid; do
        { kill -KILL "$pid" && wait "$pid"; } 2>/dev/null || true
    done
    if [[ -n "$certs" ]]; then
        rm -rf "$certs"
    fi
}
trap cleanup EXIT
trap 'exit 130' INT TERM

# Waits up to $3 seconds for a line of log $1 that matches the extended
# regular expression $2, and keeps it in $found.
await() {
    local log=$1 pattern=$2 seconds=$3
    local deadline=$((SECONDS + seconds))
    while :; do
        found=$(grep -E -m1 "$pattern" "$log" || true)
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

# Stops process $1 with SIGINT, as Ctrl-C would, and fails unless it exits 0
# within 5 s.
interrupt() {
    local pid=$1 name=$2 status=0
    kill -INT "$pid"
    for _ in $(seq 50); do
        kill -0 "$pid" 2>/dev/null || break
        sleep 0.1
    done
    if kill -0 "$pid" 2>/dev/null; then
        fail "the $name was still running 5 s after Ctrl-C"
    fi
    wait "$pid" || status=$?
    if ((status != 0)); then
        fail "the $name exited $status after Ctrl-C"
    fi
}

say "building"
cargo build --quiet -p governor_upstream -p governor_gateway
rm -rf "$dir"
mkdir -p "$dir"
certs=$(mktemp -d)
scripts/make-certs.sh "$certs" >"$dir/certs.log" 2>&1 || fail "scripts/make-certs.sh couldn't make the certificates (it needs openssl)"

scripts/broker.sh "$certs" "$port" >"$broker_log" 2>&1 &
broker_pid=$!
for _ in $(seq 50); do
    if (: <"/dev/tcp/127.0.0.1/$port") 2>/dev/null; then
        break
    fi
    kill -0 "$broker_pid" 2>/dev/null || fail "the broker stopped (it needs mosquitto): $(tail -n 2 "$broker_log")"
    sleep 0.1
done
(: <"/dev/tcp/127.0.0.1/$port") 2>/dev/null || fail "the broker isn't listening on 127.0.0.1:$port"
say "the broker is up on 127.0.0.1:$port"

"$bin/governor_upstream" --uplink sparkplug --broker "127.0.0.1:$port" --certs "$certs" \
    --setpoint "$setpoint_w" --reactive "$setpoint_var" --record "$records" \
    --commands "127.0.0.1:$commands_port" >"$host_log" 2>&1 &
host_pid=$!
await "$host_log" "connected to the broker, online" 10
"$bin/governor_gateway" --uplink sparkplug --broker "127.0.0.1:$port" --certs "$certs" \
    --store "$store" >"$gateway_log" 2>&1 &
gateway_pid=$!

# 1. Born, with the gateway's own boot nonce.
await "$gateway_log" "the node answered: starting the uplink" 20
nonce=$(sed -nE 's/.* boot_nonce=([0-9]+).*/\1/p' <<<"$found")
await "$host_log" "INFO birth site=\"bench-1\" " 20
born_nonce=$(sed -nE 's/.* boot_nonce=([0-9]+).*/\1/p' <<<"$found")
if [[ -z "$nonce" || "$nonce" != "$born_nonce" ]]; then
    fail "the host heard a birth quoting boot nonce ${born_nonce:-?}, but the gateway drew ${nonce:-?}"
fi
say "check 1, the site is born: the host heard its NBIRTH with the gateway's boot nonce $nonce: PASS"

# 2. A lease arrives, and the output reaches it.
await "$gateway_log" "lease accepted" 20
await "$gateway_log" "INFO output $setpoint_w W, $setpoint_var var, " 20
say "check 2, a lease arrives: the gateway accepted the host's lease and reached $setpoint_w W and $setpoint_var var: PASS"

# 3. Telemetry kept and acknowledged: the host has kept at least 3 records,
# and after that the gateway's store holds at most the sample taken that
# second.
await "$host_log" "stored_through=([3-9]|[1-9][0-9]+) " 20
kept=$(sed -nE 's/.* stored_through=([0-9]+) .*/\1/p' <<<"$found")
from=$(wc -l <"$gateway_log")
deadline=$((SECONDS + 10))
while :; do
    found=$(tail -n "+$((from + 1))" "$gateway_log" | grep -E -m1 ", [01] unacknowledged, " || true)
    [[ -n "$found" ]] && break
    ((SECONDS < deadline)) || fail "the gateway's store didn't drain after the host kept $kept records"
    sleep 0.2
done
say "check 3, telemetry is acknowledged: the host kept records 1 to $kept or more, and the gateway's store drained: PASS"

# 4. A command on the host's port reaches the site as a lease.
reply=$("$bin/governor_upstream" send real-down --to "127.0.0.1:$commands_port") || fail "the host refused real-down: $reply"
if [[ "$reply" != "held $stepped_w W, $setpoint_var var" ]]; then
    fail "the host answered real-down with: $reply"
fi
await "$gateway_log" "INFO output $stepped_w W, $setpoint_var var, " 10
say "check 4, a command reaches the site: the host $reply, and the gateway followed to $stepped_w W: PASS"

# 5. The gateway stopped with Ctrl-C: it exits 0 and the host hears its
# NDEATH, then sends it no more leases. The broker logs a clean DISCONNECT,
# so the NDEATH was the gateway's own and not its will.
interrupt "$gateway_pid" gateway
gateway_pid=
await "$host_log" "INFO death site=\"bench-1\" " 5
await "$broker_log" "Client bench-bench-1 disconnected\.$" 1
leases_then=$(grep -c "sending a lease site=\"bench-1\" " "$host_log" || true)
# Leases go every 2 s, so one would have gone in 3 s.
sleep 3
leases_now=$(grep -c "sending a lease site=\"bench-1\" " "$host_log" || true)
if ((leases_now != leases_then)); then
    fail "the host sent $((leases_now - leases_then)) leases to the site after its NDEATH"
fi
say "check 5, the gateway leaves cleanly: it exited 0 on Ctrl-C, the host heard its NDEATH and stopped leasing it: PASS"

# 6. The host stopped with Ctrl-C: it exits 0, says it has left the broker,
# and the broker logs a clean DISCONNECT. Nothing here subscribes to its
# STATE, so whether the offline STATE went out is left to the host's unit
# test.
interrupt "$host_pid" host
host_pid=
await "$host_log" "offline, and left the broker" 1
await "$broker_log" "Client host disconnected\.$" 1
say "check 6, the host leaves cleanly: it exited 0 on Ctrl-C, said it had left the broker, and the broker logged a clean disconnect: PASS"

# 7. Every record kept once, in order, from 1 on.
sequences=$(sed -nE 's/.*"sequence":([0-9]+).*/\1/p' "$records")
count=$(grep -c . <<<"$sequences" || true)
last=$(tail -n 1 <<<"$sequences")
if [[ -z "$last" ]] || ((last < kept)); then
    fail "the host's record file ends at ${last:-nothing}, but it had kept $kept records"
fi
if [[ "$sequences" != "$(seq 1 "$last")" ]]; then
    fail "the host's record file doesn't hold 1 to ${last:-?} once each, in order"
fi
say "check 7, every record kept once: the host's record file holds sequences 1 to $last, $count records: PASS"

kill -TERM "$broker_pid" 2>/dev/null || true
wait "$broker_pid" 2>/dev/null || true
broker_pid=
say "PASS; the logs are in $dir"
