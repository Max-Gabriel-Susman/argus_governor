#!/usr/bin/env bash
# Compares the `//Comms Configuration` block in the defines.h that OpenPLC
# Editor 4.4.0 wrote when it built plc/governor_plc for the Opta with the
# block plc/compile.mjs says it should write (comms-defines.h, from the
# last `scripts/plc-check.sh compile`).
#
#     scripts/plc-check.sh defines [FILE]
#     scripts/plc-defines.sh [FILE]
#     scripts/plc-defines.sh --self-test EXPECTED
#
# FILE is the editor's defines.h; without it, the one under
# plc/governor_plc/build/ (where the editor writes its build) is used, and
# it must be the only one. The block runs from its comment line to the
# first line that isn't a #define. Prints the two blocks' differences and
# exits 1 if they differ.
#
# --self-test checks this script on EXPECTED: the block matches itself
# inside a larger file, and a block with one line changed, or one missing,
# doesn't. scripts/plc-check.sh runs it.
set -euo pipefail
cd "$(dirname "$0")/.."

expected_default="${CARGO_TARGET_DIR:-target}/plc/build/comms-defines.h"

# The comms block from defines.h on stdin, or nothing.
block() {
    awk '
        /^\/\/Comms Configuration$/ { inside = 1; print; next }
        inside && /^#define / { print; next }
        inside { exit }
    '
}

# Compares the block in $1 with $2; says which file and how they differ.
compare() {
    local built="$1" expected="$2" got
    got=$(block <"$built")
    if [[ -z "$got" ]]; then
        echo "plc-defines: $built has no //Comms Configuration block" >&2
        return 1
    fi
    if ! diff <(cat "$expected") <(printf '%s\n' "$got") >/dev/null; then
        echo "plc-defines: $built's comms block differs from $expected (< expected, > built):" >&2
        diff <(cat "$expected") <(printf '%s\n' "$got") >&2 || true
        return 1
    fi
    echo "plc-defines: $built's comms block is the one this project states ($(grep -c '^#define' "$expected") defines)"
}

if [[ "${1:-}" == "--self-test" ]]; then
    expected="${2:?--self-test needs the expected block}"
    scratch=$(mktemp -d)
    trap 'rm -rf "$scratch"' EXIT
    { echo '#define BEFORE 1'; echo; cat "$expected"; echo; echo '#define AFTER 1'; } >"$scratch/same.h"
    compare "$scratch/same.h" "$expected" >/dev/null
    sed 's/^#define MBSERIAL_BAUD .*/#define MBSERIAL_BAUD 9600/' "$scratch/same.h" >"$scratch/baud.h"
    sed '/^#define MBSERIAL_TXPIN /d' "$scratch/same.h" >"$scratch/pin.h"
    grep -v '^//Comms Configuration$' "$scratch/same.h" >"$scratch/none.h"
    for bad in baud pin none; do
        if compare "$scratch/$bad.h" "$expected" 2>/dev/null; then
            echo "plc-defines: the self-test's $bad case passed, and shouldn't have" >&2
            exit 1
        fi
    done
    echo "plc-defines: the comparison passes the same block and catches a changed, missing or absent one"
    exit 0
fi

expected="$expected_default"
if [[ ! -f "$expected" ]]; then
    echo "plc-defines: no $expected: run scripts/plc-check.sh compile first" >&2
    exit 1
fi
built="${1:-}"
if [[ -z "$built" ]]; then
    mapfile -t found < <(find plc/governor_plc/build -name defines.h 2>/dev/null | sort)
    if ((${#found[@]} != 1)); then
        echo "plc-defines: found ${#found[@]} defines.h under plc/governor_plc/build/; name the one the editor just wrote" >&2
        exit 1
    fi
    built="${found[0]}"
fi
compare "$built" "$expected"
