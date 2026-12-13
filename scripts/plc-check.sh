#!/usr/bin/env bash
# The PLC's trip: the OpenPLC project in plc/governor_plc, for the Arduino
# Opta under OpenPLC Editor 4.4.0.
#
#     scripts/plc-check.sh [compile]      the compiled program, here
#     scripts/plc-check.sh bench [ARGS]   the program on the Opta, over Modbus
#     scripts/plc-check.sh standin [ARGS] the compiled program behind Modbus
#     scripts/plc-check.sh soak ARGS      the Opta over Modbus TCP and RTU, 2.5 h
#
# compile, the default, and what scripts/ci.sh runs: runs the bench tool's
# tests against a simulated Opta (plc/test_bench.py), then checks the
# project's files and compiles the program to C++ with STruC++ the way the
# editor does (plc/compile.mjs), builds that C++ with plc/harness.cpp into
# a shared library, and drives it through every row of its state table on
# a stepped clock (plc/check_trip.py), again with the missing-pulse
# output on and with the jump trip off, then checks the PLC stand-in on
# that library (plc/check_standin.py) and the soak against it
# (plc/check_soak.py). It installs, under target/plc/ and once: STruC++
# 0.8.1 from its release, checked against the SHA-256 below, and the
# packages plc/package-lock.json pins, with npm ci, which checks each
# against the lock's hash. It needs Node.js 22 or later; without it on
# PATH, it fetches the Node.js release below, checked against its
# published SHA-256, and where it can't have Node.js 22 it says SKIP and
# why, and exits 0. Needs curl, tar, xz, g++, python3, and pymodbus in
# .venv/ (scripts/ci.sh makes it).
#
# bench: plc/bench.py against the Opta, by default at 10.98.0.10:502, unit
# 1, with ARGS passed on (--help lists them): it checks the register map
# one address at a time, writes the heartbeat to holding register 0 every
# 100 ms (Enter toggles it), prints each change it reads with the time it
# saw it, and logs to target/plc-bench/. Readings show order, not timing.
# bench --probe-coil-2 does none of that: with the field fuse open, it
# writes coil 2 (relay 3, the Opta's O3) on once, reads it back, and says
# whether the Opta refused the write, kept it, or the program cleared it.
# bench --rtu DEVICE talks Modbus RTU on the Opta's RS-485 port instead,
# through a USB adapter.
#
# defines [FILE]: after the editor has built the project for the Opta,
# compares the `//Comms Configuration` block in the defines.h it wrote
# (FILE, or the one found under plc/governor_plc/build/) with the block
# plc/compile.mjs says it should write, from the last compile here. It's
# how to see that the editor took the RTU server as this project states it.
#
# standin: plc/standin.py, the compiled program from the last compile,
# scanned on the real clock behind Modbus TCP and RTU, with a simulated
# panel, for the drills; ARGS are passed on (--help lists them).
#
# soak: plc/soak.py against the Opta, Modbus TCP at 10.98.0.10:502 and
# Modbus RTU on the device --rtu names, both at once, for 2.5 hours by
# default: the register map over each, a token in holding register 1 that
# shows one boot, the heartbeat, the error counts logged every minute, and
# a log in target/plc-soak/. ARGS are passed on (--help lists them).
set -euo pipefail
cd "$(dirname "$0")/.."

mode="${1:-compile}"
case "$mode" in
-h | --help)
    sed -n '2,52p' "$0" | sed -E 's/^# ?//'
    exit 0
    ;;
compile) ;;
bench)
    shift
    python=python3
    if [[ -x .venv/bin/python ]]; then
        python=.venv/bin/python
    fi
    exec "$python" -I plc/bench.py "$@"
    ;;
defines)
    shift
    exec bash scripts/plc-defines.sh "$@"
    ;;
soak)
    shift
    python=python3
    if [[ -x .venv/bin/python ]]; then
        python=.venv/bin/python
    fi
    exec "$python" -I plc/soak.py "$@"
    ;;
standin)
    shift
    python=python3
    if [[ -x .venv/bin/python ]]; then
        python=.venv/bin/python
    fi
    exec "$python" -I plc/standin.py --lib "${CARGO_TARGET_DIR:-target}/plc/build/libtrip.so" "$@"
    ;;
*)
    echo "plc-check: say compile, bench, defines, soak or standin, not '$1' (--help says more)" >&2
    exit 2
    ;;
esac

# STruC++, the compiler OpenPLC Editor 4.4.0 pins (binary-versions.json
# there), from its GitHub release. GPL-3.0-only; it runs here as a tool.
strucpp_version=0.8.1
strucpp_url="https://github.com/Autonomy-Logic/STruCpp/releases/download/v$strucpp_version/strucpp-$strucpp_version.tgz"
strucpp_sha256=dc964997e2b4c65f00ec0a11f079f073d52099731042646c8730815f0dc98aaf
# Node.js, when there's no 22 or later on PATH: the 22 LTS release current
# on Dec 4, 2026, checked against nodejs.org's SHASUMS256.txt for it.
node_version=22.23.5
node_sha256=cdeb8670a0c81f51b4dc4ac61919f9b1ad917b304bf8221eb939570663d240f8

target="${CARGO_TARGET_DIR:-target}"
work="$(mkdir -p "$target/plc" && cd "$target/plc" && pwd)"
build="$work/build"

for tool in curl tar xz g++ python3; do
    if ! command -v "$tool" >/dev/null; then
        echo "plc-check: needs $tool" >&2
        exit 1
    fi
done
python=python3
if [[ -x .venv/bin/python ]]; then
    python=.venv/bin/python
fi

echo "plc-check: the bench tool, against a simulated Opta"
"$python" -I -m unittest discover -s plc -p 'test_*.py'

# Fetches $1 to $2 and checks it against the SHA-256 $3, keeping it only if
# it matches.
fetch() {
    local url="$1" file="$2" sha="$3"
    if [[ -f "$file" ]] && echo "$sha  $file" | sha256sum --check --quiet 2>/dev/null; then
        return 0
    fi
    rm -f "$file" "$file.part"
    curl --proto '=https' --tlsv1.2 -sSfL --retry 5 --retry-all-errors --retry-delay 5 -o "$file.part" "$url"
    if ! echo "$sha  $file.part" | sha256sum --check --quiet; then
        echo "plc-check: $url doesn't match its pinned SHA-256" >&2
        rm -f "$file.part"
        exit 1
    fi
    mv "$file.part" "$file"
}

node_major() {
    "$1" --version 2>/dev/null | sed -nE 's/^v([0-9]+)\..*/\1/p'
}
node=node
if ! command -v node >/dev/null || (($(node_major node || echo 0) < 22)); then
    nodedir="$work/node-v$node_version-linux-x64"
    if [[ ! -x "$nodedir/bin/node" ]]; then
        if [[ "$(uname -m)" != x86_64 ]]; then
            echo "plc-check: SKIP: no Node.js 22 or later on PATH, and the pinned fallback is for x86_64"
            exit 0
        fi
        echo "plc-check: fetching Node.js $node_version"
        if ! curl --proto '=https' --tlsv1.2 -sSfIL --retry 3 --retry-delay 5 -o /dev/null \
            "https://nodejs.org/dist/v$node_version/SHASUMS256.txt"; then
            echo "plc-check: SKIP: no Node.js 22 or later on PATH, and nodejs.org can't be reached for the pinned one"
            exit 0
        fi
        fetch "https://nodejs.org/dist/v$node_version/node-v$node_version-linux-x64.tar.xz" \
            "$work/node-v$node_version.tar.xz" "$node_sha256"
        tar -xJf "$work/node-v$node_version.tar.xz" -C "$work"
    fi
    node="$nodedir/bin/node"
    export PATH="$nodedir/bin:$PATH"
fi

# STruC++ and the pinned packages, installed afresh whenever the lock changes.
modules="$work/modules"
if ! cmp -s plc/package-lock.json "$modules/package-lock.json" || [[ ! -d "$modules/node_modules/strucpp" ]]; then
    rm -rf "$modules"
    mkdir -p "$modules"
    fetch "$strucpp_url" "$work/strucpp-$strucpp_version.tgz" "$strucpp_sha256"
    cp "$work/strucpp-$strucpp_version.tgz" plc/package.json "$modules/"
    cp plc/package-lock.json "$modules/package-lock.json"
    echo "plc-check: installing STruC++ $strucpp_version and plc/package-lock.json's packages"
    (cd "$modules" && npm ci --ignore-scripts --no-audit --no-fund --loglevel=error)
fi

rm -rf "$build"
"$node" plc/compile.mjs --modules "$modules" --out "$build"

# What the editor writes into project.json by itself, which the build
# ignores: a copy of the project saved the way OpenPLC Editor 4.4.0 saved it
# with a variable watched (the debugger's watch list as debugVariables, and
# the instance's keys in another order) must compile to the same files, and
# a key the editor doesn't write must still fail.
echo "plc-check: a project file with the editor's watch list compiles the same"
edited="$work/edited"
rm -rf "$edited" "$work/edited-build" "$work/stray-build"
cp -r plc/governor_plc "$edited"
"$python" -I plc/edit_project.py watched "$edited/project.json"
"$node" plc/compile.mjs --modules "$modules" --project "$edited" --out "$work/edited-build"
if ! diff -r "$build" "$work/edited-build" >/dev/null; then
    echo "plc-check: the watch list changed what the build wrote:" >&2
    diff -r "$build" "$work/edited-build" >&2 || true
    exit 1
fi
"$python" -I plc/edit_project.py stray "$edited/project.json"
if "$node" plc/compile.mjs --modules "$modules" --project "$edited" --out "$work/stray-build" 2>"$work/stray.err"; then
    echo "plc-check: a key the editor doesn't write got past the project check" >&2
    exit 1
fi
if ! grep -q "doesn't fit what the build reads" "$work/stray.err"; then
    echo "plc-check: a stray key failed, but not at the project check:" >&2
    cat "$work/stray.err" >&2
    exit 1
fi
echo "plc-check: same output with the watch list, and a stray key still refused"

# The comms block: RTU on the Opta's RS-485 is refused with a parity the
# build would drop, or without the transceiver's driver-enable pin.
echo "plc-check: an RTU server the Opta's build can't honor is refused"
for change in parity nopin; do
    rm -rf "$edited" "$work/$change-build"
    cp -r plc/governor_plc "$edited"
    "$python" -I plc/edit_project.py "$change" "$edited"
    if "$node" plc/compile.mjs --modules "$modules" --project "$edited" --out "$work/$change-build" 2>"$work/$change.err"; then
        echo "plc-check: the $change change got past the comms check" >&2
        exit 1
    fi
    if ! grep -q "RTU" "$work/$change.err"; then
        echo "plc-check: the $change change failed, but not at the comms check:" >&2
        cat "$work/$change.err" >&2
        exit 1
    fi
done
# The block written down by hand from the editor's rules for this project,
# so a change to how compile.mjs writes it shows.
if ! diff plc/comms-defines.expected "$build/comms-defines.h" >&2; then
    echo "plc-check: compile.mjs's comms block differs from plc/comms-defines.expected (< expected)" >&2
    exit 1
fi
bash scripts/plc-defines.sh --self-test "$build/comms-defines.h"
runtime="$modules/node_modules/strucpp/src/runtime/include"
g++ -std=gnu++17 -shared -fPIC -O1 -Wall -Wextra -I "$runtime" -I "$build" -o "$build/libtrip.so" \
    plc/harness.cpp "$build"/*.cpp
echo "plc-check: built with g++ $(g++ -dumpfullversion) against STruC++ $strucpp_version's runtime"

echo "plc-check: the state table on the compiled program"
"$python" -I plc/check_trip.py --compiled "$build/libtrip.so"

# The missing-pulse output, off as shipped: a copy of the project with it
# turned on, compiled and built the same way, through the same scenarios
# and the pulse's own.
echo "plc-check: the state table again, with the missing-pulse output on"
pulsed="$work/pulsed"
rm -rf "$pulsed" "$work/pulsed-build"
cp -r plc/governor_plc "$pulsed"
sed -i 's/^    pulse_enabled : BOOL := FALSE;/    pulse_enabled : BOOL := TRUE;/' "$pulsed/pous/programs/trip.st"
if ! grep -q '^    pulse_enabled : BOOL := TRUE;' "$pulsed/pous/programs/trip.st"; then
    echo "plc-check: couldn't turn the pulse on in the copy: pulse_enabled's declaration has changed" >&2
    exit 1
fi
"$node" plc/compile.mjs --modules "$modules" --project "$pulsed" --out "$work/pulsed-build" >/dev/null
g++ -std=gnu++17 -shared -fPIC -O1 -Wall -Wextra -I "$runtime" -I "$work/pulsed-build" -o "$work/pulsed-build/libtrip.so" \
    plc/harness.cpp "$work/pulsed-build"/*.cpp
"$python" -I plc/check_trip.py --compiled "$work/pulsed-build/libtrip.so" --pulse
# The trip on a heartbeat that jumps, on as shipped: a copy of the project
# with it turned off, through the same scenarios and the three that check
# a jump changes nothing.
echo "plc-check: the state table again, with the jump trip off"
unjumped="$work/unjumped"
rm -rf "$unjumped" "$work/unjumped-build"
cp -r plc/governor_plc "$unjumped"
sed -i 's/^    jump_trip_enabled : BOOL := TRUE;/    jump_trip_enabled : BOOL := FALSE;/' "$unjumped/pous/programs/trip.st"
if ! grep -q '^    jump_trip_enabled : BOOL := FALSE;' "$unjumped/pous/programs/trip.st"; then
    echo "plc-check: couldn't turn the jump trip off in the copy: jump_trip_enabled's declaration has changed" >&2
    exit 1
fi
"$node" plc/compile.mjs --modules "$modules" --project "$unjumped" --out "$work/unjumped-build" >/dev/null
g++ -std=gnu++17 -shared -fPIC -O1 -Wall -Wextra -I "$runtime" -I "$work/unjumped-build" -o "$work/unjumped-build/libtrip.so" \
    plc/harness.cpp "$work/unjumped-build"/*.cpp
"$python" -I plc/check_trip.py --compiled "$work/unjumped-build/libtrip.so" --jump-off
# The hang test, a project of its own: it compiles and builds the same way,
# and its program closes relay 1, scans for 5 s and then never finishes a
# scan.
echo "plc-check: the hang test's project"
rm -rf "$work/hang-build"
"$node" plc/compile.mjs --modules "$modules" --project plc/hang_test --out "$work/hang-build" >/dev/null
g++ -std=gnu++17 -shared -fPIC -O1 -Wall -Wextra -I "$runtime" -I "$work/hang-build" -o "$work/hang-build/libtrip.so" \
    plc/harness.cpp "$work/hang-build"/*.cpp
"$python" -I plc/check_hang.py --compiled "$work/hang-build/libtrip.so"

echo "plc-check: the PLC stand-in on the compiled program"
"$python" -I plc/check_standin.py --compiled "$build/libtrip.so"
echo "plc-check: the acceptance soak against the stand-in"
"$python" -I plc/check_soak.py --compiled "$build/libtrip.so"
