#!/usr/bin/env bash
# The QEMU guard (scripts/qemu-guard.sh) against stand-ins: copies of sleep
# named qemu-system-x86_64, so no guest boots. It must pass with nothing
# running, leave alone a QEMU that was running before it started, fail on
# one a check left running and name that check, give one that's stopping a
# moment to go, ignore one that has exited but not been reaped, and ignore
# other programs. scripts/ci.sh runs it; it takes a few seconds.
#
#     scripts/qemu-guard-test.sh
set -euo pipefail
cd "$(dirname "$0")/.."

case "${1:-}" in
-h | --help)
    sed -n '2,9p' "$0" | sed -E 's/^# ?//'
    exit 0
    ;;
"") ;;
*)
    echo "usage: scripts/qemu-guard-test.sh" >&2
    exit 2
    ;;
esac

source scripts/qemu-guard.sh

tmp=$(mktemp -d)
pids=()
cleanup() {
    local pid
    {
        for pid in "${pids[@]}"; do
            kill -KILL "$pid" || true
        done
        wait || true
    } 2>/dev/null
    rm -rf "$tmp"
}
trap cleanup EXIT

fake="$tmp/qemu-system-x86_64"
cp "$(command -v sleep)" "$fake"
cp "$(command -v sleep)" "$tmp/not-qemu"
ran=0
failed=0

# A case passed: the check's exit status and what it printed are as wanted.
# $3 is the status wanted, $4 a pattern its stderr must match (empty for
# none).
expect() {
    local name=$1 status=$2 pattern=$3 got=0
    shift 3
    ran=$((ran + 1))
    "$@" 2>"$tmp/err" || got=$?
    if [[ "$got" != "$status" ]]; then
        echo "qemu-guard-test: $name: wanted status $status, got $got: $(cat "$tmp/err")"
        failed=$((failed + 1))
    elif [[ -n "$pattern" ]] && ! grep -Eq "$pattern" "$tmp/err"; then
        echo "qemu-guard-test: $name: stderr didn't match /$pattern/: $(cat "$tmp/err")"
        failed=$((failed + 1))
    fi
}

# Starts a stand-in for $1 seconds and notes its ID in $started.
start() {
    "$fake" "$1" &
    started=$!
    pids+=("$started")
    # Until it has exec'd, its command name is still the shell's.
    for _ in $(seq 50); do
        if [[ "$(cat "/proc/$started/comm" 2>/dev/null)" == qemu-system* ]]; then
            return 0
        fi
        sleep 0.02
    done
    echo "qemu-guard-test: the stand-in never started" >&2
    exit 1
}

export QEMU_GUARD_GRACE=0

qemu_guard_start
expect "nothing running" 0 "" qemu_guard_check "a check"

start 60
before=$started
qemu_guard_start
expect "a QEMU running before the start" 0 "" qemu_guard_check "a check"

start 60
left=$started
expect "a QEMU a check left running" 1 "^ci: \"Boot the image\" left QEMU running \(process $left\)" \
    qemu_guard_check "Boot the image"
expect "its command line" 1 "^    $left: .*qemu-system-x86_64 60" qemu_guard_check "Boot the image"
expect "only the one left, not the one before" 1 "\(process $left\);" qemu_guard_check "Boot the image"
kill -KILL "$left"
wait "$left" 2>/dev/null || true
expect "the QEMU stopped and reaped" 0 "" qemu_guard_check "a check"

start 1
expect "a QEMU that goes within the grace" 0 "" env QEMU_GUARD_GRACE=5 bash -c \
    'source scripts/qemu-guard.sh; qemu_guard_before="$1"; qemu_guard_check "a check"' _ "$qemu_guard_before"
start 30
expect "a QEMU that outlasts the grace" 1 "left QEMU running" env QEMU_GUARD_GRACE=1 bash -c \
    'source scripts/qemu-guard.sh; qemu_guard_before="$1"; qemu_guard_check "a check"' _ "$qemu_guard_before"
kill -KILL "$started"
wait "$started" 2>/dev/null || true

# A zombie: a stand-in whose parent, a sleep that never waits, outlives it.
bash -c '"$1" 60 & echo $! >"$2"; exec sleep 30' _ "$fake" "$tmp/zombie" &
pids+=("$!")
for _ in $(seq 50); do
    [[ -s "$tmp/zombie" ]] && break
    sleep 0.02
done
zombie=$(cat "$tmp/zombie")
pids+=("$zombie")
kill -KILL "$zombie"
for _ in $(seq 50); do
    stat=$(cat "/proc/$zombie/stat" 2>/dev/null) || break
    state=${stat##*) }
    [[ "${state%% *}" == Z ]] && break
    sleep 0.02
done
if [[ "${state%% *}" != Z ]]; then
    echo "qemu-guard-test: the stand-in didn't become a zombie" >&2
    exit 1
fi
expect "an exited QEMU not yet reaped" 0 "" qemu_guard_check "a check"

"$tmp/not-qemu" 60 &
pids+=("$!")
expect "another program" 0 "" qemu_guard_check "a check"

kill -KILL "$before"
wait "$before" 2>/dev/null || true

if ((failed > 0)); then
    echo "qemu-guard-test: $failed of $ran cases failed"
    exit 1
fi
echo "qemu-guard-test: all $ran cases passed"
