#!/usr/bin/env bash
# The update drill: an update server, two sites and the stand-in host, all
# as plain processes on loopback, put through every case docs/ota.md lists.
# One command, ending in PASS or FAIL:
#
#     scripts/update-drill.sh
#
# Each site is a governor_updater supervising a governor_gateway (the
# updater starts it itself, as the unit's Restart=on-failure would; CI's
# container has no systemd), with two slot directories and a `current`
# symlink, starting on release 0.1.0. bench-1 is the canary ring and
# bench-2 the fleet ring (fleet/rollout.json). Both gateways stream to one
# stand-in host, which acknowledges what they send, so a healthy release
# can show that its link works. The server speaks TLS 1.3 and asks each
# site for its certificate, from scripts/make-certs.sh.
#
# Six phases, each checked from what the server recorded (the reports each
# site posts, in the repository's reports.jsonl), from each site's own log
# and from its slots:
#   1. A forged targets list, signed by a key the root doesn't name, with a
#      release in it at security version 9, is refused by both sites. Both
#      report the refusal, and neither downloads anything. The drill then
#      takes the forged list away, as an operator would.
#   2. Expired metadata: a timestamp good for 1 s, and a server that doesn't
#      renew it. Once it has expired, both sites refuse it and report that.
#   3. A bundle changed on the server after it was signed: the canary
#      downloads it, finds the hash isn't the one targets lists, reports the
#      version bad and keeps running 0.1.0.
#   4. The canary goes first, and a killed download resumes. 0.2.0 (made by
#      `cargo xtask bundle`, security version 2) is staged to the canary
#      ring, served at a limited rate. Part way through the download the
#      canary's updater gets kill -9 (its gateway goes with it) and starts
#      again on the same state: it resumes from the bytes it had, and the
#      server sees a range request. Promoting to the fleet ring is refused
#      until the canary has reported 0.2.0 confirmed. Then the fleet ring
#      gets it, and bench-2 confirms it too, after bench-1, having
#      downloaded nothing before the promotion.
#   5. A release that fails its health check rolls back. 0.3.0 starts a
#      gateway pointed at a port nobody listens on, so its link never
#      streams. The canary installs it, switches, waits out the trial
#      deadline (20 s here), switches back, reports it rolled back, marks it
#      bad and doesn't fetch it again. The gateway on 0.2.0 streams again.
#   6. A release below the security floor is refused: 0.4.0 at security
#      version 1, after 0.2.0 raised the floor to 2. The canary reports it
#      below the floor without downloading it.
# Through phases 5 and 6, bench-2 stays on 0.2.0.
#
# Before the phases, one check on who may report: a report for bench-1,
# posted with bench-2's certificate, is refused (403) and not recorded,
# and one posted with no certificate never gets past TLS. Every report the
# phases wait for is then also proof that a site's own certificate works.
#
# The run's files go in target/update-drill. The keys and certificates go in
# a temporary directory outside the repository and are deleted at the end.
# DRILL_UPDATE_PORT is the server's port (default 18890) and
# DRILL_UPDATE_HOST_PORT the stand-in host's (default 18891). It needs
# openssl, for the certificates, and curl, for the report check.

set -euo pipefail
cd "$(dirname "$0")/.."

target="${CARGO_TARGET_DIR:-target}"
bin="$target/debug"
dir=$(realpath -m "$target/update-drill")
port="${DRILL_UPDATE_PORT:-18890}"
host_port="${DRILL_UPDATE_HOST_PORT:-18891}"
repo="$dir/repo"
bundles="$dir/bundles"
manifest=fleet/rollout.json
server_log="$dir/server.log"
host_log="$dir/host.log"
sites=(bench-1 bench-2)
# The updater's timings, short for the drill: check every 2 s, give a new
# release 20 s to be healthy and hold it healthy for 3 s, look at its
# health every second, retry a failed download after a second.
timings=(--poll 2 --trial 20 --hold 3 --probe 1 --retry 1)
# The download rate in phase 4, in bytes a second: slow enough that the
# kill lands part way through a debug build's bundle.
rate=3000000

secrets=
server_pid=
host_pid=
declare -A updater_pid=()

say() {
    printf 'update-drill: %s\n' "$*"
}

fail() {
    printf 'update-drill: FAIL: %s\n' "$*" >&2
    printf 'update-drill: the logs are in %s\n' "$dir" >&2
    exit 1
}

cleanup() {
    for pid in "${updater_pid[@]}" $server_pid $host_pid; do
        kill -KILL "$pid" 2>/dev/null || true
        wait "$pid" 2>/dev/null || true
    done
    # A gateway whose updater was killed gets SIGTERM from the kernel; wait
    # a moment for it rather than leave it behind.
    sleep 0.2
    if [[ -n "$secrets" ]]; then
        rm -rf "$secrets"
    fi
}
trap cleanup EXIT
trap 'exit 130' INT TERM

# How many lines a file has, so a wait can look only at what comes after.
mark() {
    if [[ -f "$1" ]]; then
        wc -l <"$1"
    else
        echo 0
    fi
}

# Waits up to $3 seconds for a line of file $1, past its first $4 lines,
# that matches the extended regular expression $2, and keeps it in $found.
found=
await() {
    local file=$1 pattern=$2 seconds=$3 after=$4
    local deadline=$((SECONDS + seconds))
    while :; do
        found=$(tail -n "+$((after + 1))" "$file" 2>/dev/null | grep -E -m1 "$pattern" || true)
        if [[ -n "$found" ]]; then
            return
        fi
        if ((SECONDS >= deadline)); then
            tail -n 5 "$file" 2>/dev/null | sed 's/^/    /' >&2
            fail "nothing like /$pattern/ in $(basename "$file") within $seconds s"
        fi
        sleep 0.2
    done
}

# Fails if a line of file $1, past its first $3 lines, matches $2.
never() {
    local file=$1 pattern=$2 after=$3 why=$4
    if tail -n "+$((after + 1))" "$file" 2>/dev/null | grep -E -q "$pattern"; then
        fail "$why: $(tail -n "+$((after + 1))" "$file" | grep -E -m1 "$pattern")"
    fi
}

# A line in the server's reports from site $1 about gateway version $2 with
# outcome $3, past the first $5 lines, within $4 seconds. Keys are sorted, so
# each is matched on its own.
reported() {
    local site=$1 version=$2 outcome=$3 seconds=$4 after=$5
    local deadline=$((SECONDS + seconds)) line
    while :; do
        line=$(tail -n "+$((after + 1))" "$repo/reports.jsonl" 2>/dev/null |
            grep -F "\"site\":\"$site\"" | grep -F "\"version\":\"$version\"" |
            grep -F "\"outcome\":\"$outcome\"" | head -n 1 || true)
        if [[ -n "$line" ]]; then
            found=$line
            return
        fi
        if ((SECONDS >= deadline)); then
            tail -n 3 "$repo/reports.jsonl" 2>/dev/null | sed 's/^/    /' >&2
            fail "$site didn't report $version $outcome within $seconds s"
        fi
        sleep 0.2
    done
}

# A refusal report from site $1 whose reason contains $2.
refused() {
    local site=$1 why=$2 seconds=$3 after=$4
    local deadline=$((SECONDS + seconds)) line
    while :; do
        line=$(tail -n "+$((after + 1))" "$repo/reports.jsonl" 2>/dev/null |
            grep -F "\"site\":\"$site\"" | grep -F '"outcome":"refused"' |
            grep -F "$why" | head -n 1 || true)
        if [[ -n "$line" ]]; then
            return
        fi
        if ((SECONDS >= deadline)); then
            tail -n 3 "$repo/reports.jsonl" 2>/dev/null | sed 's/^/    /' >&2
            fail "$site didn't report a refusal (\"$why\") within $seconds s"
        fi
        sleep 0.2
    done
}

# Whether process $1 is running: there, and not a zombie waiting to be
# reaped (in a container, whatever is process 1 may be slow to reap).
alive() {
    local state
    state=$(sed -nE 's/^[0-9]+ \(.*\) ([A-Z]).*/\1/p' "/proc/$1/stat" 2>/dev/null) || return 1
    [[ -n "$state" && "$state" != Z ]]
}

# The version in the slot `current` names, for site $1.
running() {
    sed -nE 's/.*"version": *"([^"]+)".*/\1/p' "$dir/$1/slots/current/bundle.json" | head -n 1
}

# The time a report was received, in ms, from a report line.
received() {
    sed -nE 's/.*"received":([0-9]+).*/\1/p' <<<"$1"
}

fleet() {
    "$bin/governor_fleet" "$@"
}

start_server() {
    local before
    before=$(mark "$server_log")
    "$bin/governor_fleet" serve --repo "$repo" --listen "127.0.0.1:$port" \
        --cert "$secrets/certs/broker.crt" --key "$secrets/certs/broker.key" \
        --client-ca "$secrets/certs/ca.crt" --no-refresh "$@" >>"$server_log" 2>&1 &
    server_pid=$!
    await "$server_log" "serving" 10 "$before"
}

stop_server() {
    kill -TERM "$server_pid" 2>/dev/null || true
    wait "$server_pid" 2>/dev/null || true
    server_pid=
}

# Starts site $1's updater, which starts the gateway `current` names.
start_updater() {
    local site=$1 d="$dir/$1"
    "$bin/governor_updater" --server "https://127.0.0.1:$port" --ca "$secrets/certs/ca.crt" \
        --cert "$secrets/certs/$site.crt" --key "$secrets/certs/$site.key" \
        --site "$site" --root "$repo/metadata/1.root.json" --state "$d/state" \
        --slots "$d/slots" --health "$d/health.json" "${timings[@]}" \
        --run "$d/slots/current/governor_gateway" --uplink json \
        --upstream "127.0.0.1:$host_port" --site "$site" --store "$d/store" \
        --health "$d/health.json" >>"$d/log" 2>&1 &
    updater_pid[$site]=$!
}

# Waits for site $1's gateway to say its link is streaming.
await_streaming() {
    local site=$1 seconds=$2 deadline=$((SECONDS + $2))
    until grep -q '"streaming":true' "$dir/$site/health.json" 2>/dev/null; do
        if ((SECONDS >= deadline)); then
            fail "$site's gateway wasn't streaming within $seconds s"
        fi
        sleep 0.2
    done
}

# A bundle of the gateway binary at version $1 and security version $2,
# with more NAME=PATH files after.
pack() {
    local version=$1 sv=$2
    shift 2
    fleet bundle --part gateway --version "$version" --security-version "$sv" \
        --reads "$reads" --writes "$writes" --exec "$exec" \
        --out "$bundles/gateway-$version.tar.gz" "governor_gateway=$gateway" "$@" >/dev/null
}

# --- Setup ---

say "building"
# One package at a time, as `cargo xtask bundle` builds them: built together,
# their features would be unified differently and xtask would build the
# gateway again.
for package in governor_upstream governor_gateway governor_updater governor_fleet; do
    cargo build --quiet -p "$package"
done
rm -rf "$dir"
mkdir -p "$dir" "$bundles"
: >"$server_log"
secrets=$(mktemp -d)
scripts/make-certs.sh "$secrets/certs" "${sites[@]}" >"$dir/certs.log" 2>&1 ||
    fail "scripts/make-certs.sh couldn't make the certificates (it needs openssl)"
fleet keys "$secrets/keys" >/dev/null
fleet keys "$secrets/rogue" >/dev/null
fleet init --repo "$repo" --keys "$secrets/keys" --manifest "$manifest" >/dev/null

# The releases. 0.2.0 is made the way a release is made; the rest are the
# same binary under other versions, and 0.3.0 a script in front of it.
gateway="$bin/governor_gateway"
layouts=$("$gateway" --store-layouts)
reads=$(sed -nE 's/.*"reads":\[([0-9,]+)\].*/\1/p' <<<"$layouts")
writes=$(sed -nE 's/.*"writes":([0-9]+).*/\1/p' <<<"$layouts")
[[ -n "$reads" && -n "$writes" ]] || fail "the gateway's --store-layouts said: $layouts"
exec=governor_gateway
pack 0.1.0 1
pack 0.1.5 1
pack 0.4.0 1
pack 0.9.0 9
cat >"$dir/broken" <<'EOF'
#!/bin/sh
# A release whose link never streams: the real gateway, pointed at a port
# nobody listens on (the last --upstream given wins).
exec "$(dirname "$0")/governor_gateway.real" "$@" --upstream 127.0.0.1:9
EOF
exec=governor_gateway,governor_gateway.real
fleet bundle --part gateway --version 0.3.0 --security-version 2 --reads "$reads" --writes "$writes" \
    --exec "$exec" --out "$bundles/gateway-0.3.0.tar.gz" \
    "governor_gateway=$dir/broken" "governor_gateway.real=$gateway" >/dev/null
say "making 0.2.0 with cargo xtask bundle"
cargo xtask bundle --version 0.2.0 --security-version 2 --out "$bundles/gateway-0.2.0.tar.gz" >"$dir/xtask.log" 2>&1 ||
    fail "cargo xtask bundle failed: $(tail -n 3 "$dir/xtask.log")"

for site in "${sites[@]}"; do
    mkdir -p "$dir/$site/slots/a"
    tar -xzf "$bundles/gateway-0.1.0.tar.gz" -C "$dir/$site/slots/a"
    ln -s a "$dir/$site/slots/current"
    : >"$dir/$site/log"
done

"$bin/governor_upstream" --listen "127.0.0.1:$host_port" --setpoint 3000 --reactive 1500 \
    --duration 6000 --record "$dir/records.jsonl" >"$host_log" 2>&1 &
host_pid=$!
await "$host_log" "waiting for sites" 10 0
start_server
for site in "${sites[@]}"; do
    start_updater "$site"
done
for site in "${sites[@]}"; do
    await "$dir/$site/log" "updater started.*gateway=\"?0\.1\.0" 10 0
    await_streaming "$site" 20
done
say "both sites run 0.1.0 and stream to the host"

# --- Who may report ---

say "a report for bench-1 with bench-2's certificate"
reports_before=$(mark "$repo/reports.jsonl")
server_before=$(mark "$server_log")
# --noproxy: the server is on loopback, never behind a proxy from the
# environment.
forged='{"site":"bench-1","part":"gateway","version":"0.9.0","outcome":"confirmed"}'
status=$(curl --noproxy "*" --silent --show-error --output /dev/null --write-out '%{http_code}' \
    --cacert "$secrets/certs/ca.crt" --cert "$secrets/certs/bench-2.crt" \
    --key "$secrets/certs/bench-2.key" --data "$forged" \
    "https://127.0.0.1:$port/v1/sites/bench-1/report") ||
    fail "curl couldn't post the report: status $status"
[[ "$status" == 403 ]] || fail "a report for bench-1 with bench-2's certificate got $status, not 403"
await "$server_log" "report refused: the certificate is bench-2's, not bench-1's" 5 "$server_before"
never "$repo/reports.jsonl" '"version":"0.9.0"' "$reports_before" "the server recorded bench-2's report for bench-1"
if curl --noproxy "*" --silent --output /dev/null --cacert "$secrets/certs/ca.crt" --data "$forged" \
    "https://127.0.0.1:$port/v1/sites/bench-1/report"; then
    fail "a report with no certificate got past TLS"
fi
never "$repo/reports.jsonl" '"version":"0.9.0"' "$reports_before" "the server recorded a report with no certificate"
say "refused, and nothing recorded; with no certificate, TLS refused it"

# --- 1. A forged targets list ---

say "phase 1: a forged targets list"
cp -r "$secrets/keys" "$secrets/mixed"
cp "$secrets/rogue/targets.key" "$secrets/mixed/targets.key"
reports_before=$(mark "$repo/reports.jsonl")
declare -A log_before=()
for site in "${sites[@]}"; do
    log_before[$site]=$(mark "$dir/$site/log")
done
forged_before=$(ls "$repo/metadata")
fleet release --repo "$repo" --keys "$secrets/mixed" "$bundles/gateway-0.9.0.tar.gz" >/dev/null
fleet publish --repo "$repo" --keys "$secrets/keys" >/dev/null
for site in "${sites[@]}"; do
    refused "$site" "targets: 0 valid signatures, 1 needed" 15 "$reports_before"
    await "$dir/$site/log" "metadata refused: targets: 0 valid signatures" 5 "${log_before[$site]}"
    never "$dir/$site/log" "downloading|resuming the download" "${log_before[$site]}" "$site downloaded something from a forged list"
    [[ "$(running "$site")" == 0.1.0 ]] || fail "$site isn't running 0.1.0 after the forged list"
done
# Take the forged list and its release away, and publish again: a new
# snapshot naming the targets list the real key signed.
for file in $(ls "$repo/metadata"); do
    grep -qxF "$file" <<<"$forged_before" || [[ "$file" != *.targets.json ]] || rm "$repo/metadata/$file"
done
rm -f "$repo/targets/gateway-0.9.0.tar.gz"
fleet publish --repo "$repo" --keys "$secrets/keys" >/dev/null
say "phase 1: PASS: both sites refused targets signed by a key the root doesn't name"

# --- 2. Expired metadata ---

say "phase 2: expired metadata"
reports_before=$(mark "$repo/reports.jsonl")
for site in "${sites[@]}"; do
    log_before[$site]=$(mark "$dir/$site/log")
done
fleet publish --repo "$repo" --keys "$secrets/keys" --timestamp-life 1 >/dev/null
for site in "${sites[@]}"; do
    refused "$site" "timestamp: expired at" 15 "$reports_before"
    await "$dir/$site/log" "metadata refused: timestamp: expired at" 5 "${log_before[$site]}"
done
fleet publish --repo "$repo" --keys "$secrets/keys" >/dev/null
say "phase 2: PASS: both sites refused a timestamp past its expiry"

# --- 3. A bundle changed after it was signed ---

say "phase 3: a bundle changed on the server"
reports_before=$(mark "$repo/reports.jsonl")
fleet release --repo "$repo" --keys "$secrets/keys" "$bundles/gateway-0.1.5.tar.gz" >/dev/null
# One byte, 4 KiB in, inverted: the same length, another hash.
tampered="$repo/targets/gateway-0.1.5.tar.gz"
byte=$(od -An -tu1 -j4096 -N1 "$tampered" | tr -d ' ')
printf "\\$(printf '%03o' $((255 - byte)))" | dd of="$tampered" bs=1 seek=4096 conv=notrunc status=none
fleet stage --repo "$repo" --keys "$secrets/keys" --manifest "$manifest" --part gateway --version 0.1.5 >/dev/null
reported bench-1 0.1.5 bad 30 "$reports_before"
grep -qF "not the length and hash targets lists" <<<"$found" || fail "bench-1 reported 0.1.5 bad, but not for its hash: $found"
[[ "$(running bench-1)" == 0.1.0 ]] || fail "bench-1 isn't running 0.1.0 after the changed bundle"
grep -qF '"0.1.5"' "$dir/bench-1/state/state.json" || fail "bench-1 didn't mark 0.1.5 bad"
say "phase 3: PASS: the canary refused a bundle whose hash wasn't the one signed"

# --- 4. The canary first, and a killed download resumes ---

say "phase 4: the canary goes first, and a killed download resumes"
stop_server
start_server --rate "$rate"
reports_before=$(mark "$repo/reports.jsonl")
server_before=$(mark "$server_log")
for site in "${sites[@]}"; do
    log_before[$site]=$(mark "$dir/$site/log")
done
fleet release --repo "$repo" --keys "$secrets/keys" "$bundles/gateway-0.2.0.tar.gz" >/dev/null
fleet stage --repo "$repo" --keys "$secrets/keys" --manifest "$manifest" --part gateway --version 0.2.0 >/dev/null
await "$dir/bench-1/log" "downloading.*gateway-0\.2\.0" 15 "${log_before[bench-1]}"
sleep 1.5
gateway_pid=$(sed -nE 's/.*"pid":([0-9]+).*/\1/p' "$dir/bench-1/health.json")
kill -KILL "${updater_pid[bench-1]}"
wait "${updater_pid[bench-1]}" 2>/dev/null || true
# The kernel sends the gateway SIGTERM when its updater dies (the updater
# asks for that as it starts it). It stops within 2 s.
for _ in $(seq 50); do
    alive "$gateway_pid" || break
    sleep 0.1
done
! alive "$gateway_pid" || fail "bench-1's gateway outlived its killed updater"
have=$(stat -c %s "$dir/bench-1/state/partial" 2>/dev/null || echo 0)
length=$(stat -c %s "$repo/targets/gateway-0.2.0.tar.gz")
((have > 0 && have < length)) || fail "the kill didn't land part way through the download ($have of $length bytes)"
say "killed bench-1's updater with $have of $length bytes"
restart_before=$(mark "$dir/bench-1/log")
start_updater bench-1
await "$dir/bench-1/log" "resuming the download.*from=[1-9][0-9]*" 15 "$restart_before"
from=$(sed -nE 's/.*from=([0-9]+).*/\1/p' <<<"$found")
((from >= have)) || fail "bench-1 resumed from $from, short of the $have bytes it had"
await "$server_log" "GET.*/targets/gateway-0\.2\.0\.tar\.gz.*range=\"?bytes=$from-" 10 "$server_before"
if fleet promote --repo "$repo" --keys "$secrets/keys" --manifest "$manifest" --part gateway --version 0.2.0 >"$dir/promote-early.log" 2>&1; then
    fail "promoting 0.2.0 went through before the canary confirmed it"
fi
reported bench-1 0.2.0 confirmed 90 "$reports_before"
canary_ms=$(received "$found")
[[ "$(running bench-1)" == 0.2.0 ]] || fail "bench-1 confirmed 0.2.0 but isn't running it"
never "$dir/bench-2/log" "downloading|resuming the download" "${log_before[bench-2]}" "bench-2 downloaded before the promotion"
promote_before=$(mark "$dir/bench-2/log")
fleet promote --repo "$repo" --keys "$secrets/keys" --manifest "$manifest" --part gateway --version 0.2.0 >"$dir/promote.log" 2>&1 ||
    fail "promoting 0.2.0 was refused after the canary confirmed it: $(cat "$dir/promote.log")"
await "$dir/bench-2/log" "downloading.*gateway-0\.2\.0" 15 "$promote_before"
reported bench-2 0.2.0 confirmed 90 "$reports_before"
fleet_ms=$(received "$found")
((fleet_ms > canary_ms)) || fail "bench-2 confirmed 0.2.0 before the canary did"
[[ "$(running bench-2)" == 0.2.0 ]] || fail "bench-2 confirmed 0.2.0 but isn't running it"
await_streaming bench-1 10
await_streaming bench-2 10
stop_server
start_server
say "phase 4: PASS: the download resumed from byte $from, and the canary confirmed before the fleet ring started"

# --- 5. A failed health check rolls back ---

say "phase 5: a release that never streams rolls back"
reports_before=$(mark "$repo/reports.jsonl")
log_before[bench-1]=$(mark "$dir/bench-1/log")
fleet release --repo "$repo" --keys "$secrets/keys" "$bundles/gateway-0.3.0.tar.gz" >/dev/null
fleet stage --repo "$repo" --keys "$secrets/keys" --manifest "$manifest" --part gateway --version 0.3.0 >/dev/null
await "$dir/bench-1/log" "switching the gateway" 30 "${log_before[bench-1]}"
reported bench-1 0.3.0 rolled_back 60 "$reports_before"
[[ "$(running bench-1)" == 0.2.0 ]] || fail "bench-1 rolled 0.3.0 back but isn't running 0.2.0"
grep -qF '"0.3.0"' "$dir/bench-1/state/state.json" || fail "bench-1 didn't mark 0.3.0 bad"
await_streaming bench-1 15
after_rollback=$(mark "$dir/bench-1/log")
sleep 5
never "$dir/bench-1/log" "downloading.*gateway-0\.3\.0" "$after_rollback" "bench-1 fetched 0.3.0 again after rolling it back"
[[ "$(running bench-2)" == 0.2.0 ]] || fail "bench-2 left 0.2.0 while 0.3.0 was only the canary's"
say "phase 5: PASS: the canary rolled 0.3.0 back to 0.2.0 and marked it bad"

# --- 6. Below the security floor ---

say "phase 6: a release below the security floor"
reports_before=$(mark "$repo/reports.jsonl")
log_before[bench-1]=$(mark "$dir/bench-1/log")
fleet release --repo "$repo" --keys "$secrets/keys" "$bundles/gateway-0.4.0.tar.gz" >/dev/null
fleet stage --repo "$repo" --keys "$secrets/keys" --manifest "$manifest" --part gateway --version 0.4.0 >/dev/null
reported bench-1 0.4.0 below_floor 30 "$reports_before"
never "$dir/bench-1/log" "downloading.*gateway-0\.4\.0" "${log_before[bench-1]}" "bench-1 downloaded a release below its floor"
[[ "$(running bench-1)" == 0.2.0 ]] || fail "bench-1 left 0.2.0 for a release below its floor"
[[ "$(running bench-2)" == 0.2.0 ]] || fail "bench-2 left 0.2.0"
say "phase 6: PASS: the canary refused 0.4.0 at security version 1, below its floor of 2"

say "PASS: every case in docs/ota.md's drill"
