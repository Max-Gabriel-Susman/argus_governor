#!/usr/bin/env bash
# Checks the files in deploy/ without installing them:
#
#     scripts/deploy-check.sh
#
#   1. every unit with `systemd-analyze verify`, with the binaries and
#      scripts it names put in their built or checked-out places (verify
#      wants each to exist and be executable). verify exits 0 on an unknown
#      key or a value it can't parse, which it only prints, so any output
#      at all fails the check;
#   2. every unit named in an OnFailure=, Conflicts= or the updater's
#      --systemd is one deploy/ has, which verify doesn't check;
#   3. deploy/apt-snapshot.sh writes sources pointing at the snapshot it's
#      given, and refuses a time that isn't one, as does
#      deploy/host-os-update.sh;
#   4. the gateway speaks the notify protocol its Type=notify unit and
#      WatchdogSec= rely on: started with NOTIFY_SOCKET naming a socket
#      this script listens on, it must send READY=1, then WATCHDOG=1 at
#      least every 2 s (well inside the unit's 10 s), and STOPPING=1 when
#      it's sent SIGTERM, and then exit 0.
#
# It builds the gateway and the updater first. It needs systemd-analyze
# (the systemd package), which runs here without systemd running.

set -euo pipefail
cd "$(dirname "$0")/.."

target="${CARGO_TARGET_DIR:-target}"
bin=$(realpath -m "$target/debug")
deploy=$(pwd)/deploy

fail() {
    printf 'deploy-check: FAIL: %s\n' "$*" >&2
    exit 1
}

command -v systemd-analyze >/dev/null || fail "no systemd-analyze here: sudo apt install systemd"
for package in governor_gateway governor_updater; do
    cargo build --quiet -p "$package"
done

units=$(mktemp -d)
trap 'rm -rf "$units"' EXIT
for unit in deploy/*.service; do
    sed -e "s|/opt/governor/current/governor_gateway|$bin/governor_gateway|" \
        -e "s|/opt/governor/updater/governor_updater\.previous|$bin/governor_updater|" \
        -e "s|/opt/governor/updater/governor_updater|$bin/governor_updater|" \
        -e "s|/opt/governor/deploy/|$deploy/|" "$unit" >"$units/$(basename "$unit")"
done
# A template is verified through an instance of it.
cp "$units/governor-apt-snapshot@.service" "$units/governor-apt-snapshot@20261201T000000Z.service"
checked=()
for unit in "$units"/*.service; do
    [[ "$unit" == *@.service ]] || checked+=("$unit")
done
out=$(systemd-analyze verify --man=no "${checked[@]}" 2>&1) || fail "systemd-analyze verify failed: $out"
[[ -z "$out" ]] || fail "systemd-analyze verify had something to say: $out"
echo "deploy-check: systemd-analyze verify passes ${#checked[@]} units"

names=$(grep -hoE '^(OnFailure|Conflicts)=.*' deploy/*.service | cut -d= -f2- | tr ' ' '\n'
    grep -hoE -- '--systemd [^ ]+' deploy/*.service | cut -d' ' -f2)
for name in $names; do
    [[ -f "deploy/$name" ]] || fail "a unit names $name, which deploy/ doesn't have"
done
echo "deploy-check: every unit the units name is in deploy/"

sources=$(deploy/apt-snapshot.sh --print 20261201T000000Z)
grep -qxF "URIs: https://snapshot.ubuntu.com/ubuntu/20261201T000000Z" <<<"$sources" ||
    fail "apt-snapshot.sh --print didn't point at the snapshot: $sources"
for bad in 20261201 20261201T000000 "20261201T000000Z; rm -rf /" ../20261201T000000Z; do
    if deploy/apt-snapshot.sh --print "$bad" >/dev/null 2>&1; then
        fail "apt-snapshot.sh took $bad for a snapshot time"
    fi
    if deploy/host-os-update.sh "$bad" >/dev/null 2>&1; then
        fail "host-os-update.sh took $bad for a snapshot time"
    fi
done
echo "deploy-check: apt-snapshot.sh writes the snapshot's sources and refuses what isn't a snapshot time"
# The notify protocol, as systemd would see it, with python3 standing in for
# systemd's socket. The gateway points at a port nothing listens on: it's
# ready once its control loop runs, whether or not its link is up.
work=$(mktemp -d)
trap 'rm -rf "$units" "$work"' EXIT
python3 -I - "$work/notify" "$work/heard" <<'PY' &
import socket, sys, time
sock = socket.socket(socket.AF_UNIX, socket.SOCK_DGRAM)
sock.bind(sys.argv[1])
sock.settimeout(1)
end = time.monotonic() + 30
with open(sys.argv[2], "w", buffering=1) as heard:
    while time.monotonic() < end:
        try:
            message = sock.recv(4096).decode()
        except socket.timeout:
            continue
        heard.write(f"{time.monotonic():.3f} {message}\n")
        if message.startswith("STOPPING=1"):
            break
PY
listener=$!
for _ in $(seq 50); do [[ -S "$work/notify" ]] && break; sleep 0.1; done
[[ -S "$work/notify" ]] || fail "the stand-in for systemd's socket didn't start"
NOTIFY_SOCKET="$work/notify" "$bin/governor_gateway" --uplink json --upstream 127.0.0.1:9 --site notify-check \
    --store "$work/telemetry.db" --health "$work/health.json" >"$work/gateway.log" 2>&1 &
gateway=$!
sleep 6
kill -TERM "$gateway"
status=0
wait "$gateway" || status=$?
wait "$listener" || true
[[ "$status" == 0 ]] || fail "the gateway exited $status on SIGTERM, not 0: $(tail -n 3 "$work/gateway.log")"
grep -q " READY=1" "$work/heard" || fail "the gateway never sent READY=1: $(cat "$work/heard")"
grep -q " STOPPING=1" "$work/heard" || fail "the gateway didn't send STOPPING=1 on SIGTERM: $(cat "$work/heard")"
watchdogs=$(grep -c " WATCHDOG=1" "$work/heard" || true)
((watchdogs >= 3)) || fail "the gateway sent $watchdogs WATCHDOG=1 in 6 s: $(cat "$work/heard")"
gap=$(awk '/ WATCHDOG=1/ { if (last != "" && $1 - last > max) max = $1 - last; last = $1 } END { printf "%.1f", max }' "$work/heard")
awk -v gap="$gap" 'BEGIN { exit !(gap <= 2) }' || fail "the gateway went $gap s between watchdog pings"
first=$(grep -m1 -oE " (READY|WATCHDOG)=1" "$work/heard")
[[ "$first" == " READY=1" ]] || fail "the gateway's first message wasn't READY=1: $(cat "$work/heard")"
echo "deploy-check: the gateway sends READY=1, $watchdogs WATCHDOG=1 in 6 s (at most $gap s apart) and STOPPING=1 on SIGTERM"

echo "deploy-check: PASS"
