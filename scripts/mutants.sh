#!/usr/bin/env bash
# Mutation testing with cargo-mutants: each crate's code is changed one small
# way at a time (a condition flipped, an operator swapped, a function's body
# replaced with a default), and its own tests are run against each change. A
# change the tests still pass is "missed": either a test is missing, or the
# change makes no difference (an equivalent mutant). It's slow, so
# scripts/ci.sh doesn't run it.
#
#     scripts/mutants.sh [CRATE...]
#
# With no crate, it runs on governor_core, governor_sparkplug, governor_mqtt,
# governor_modbus and governor_intent (the decoder input's filter), in that
# order, each with its own tests only; governor_mqtt with every feature, so
# the connection task and TLS are mutated and tested too (its tests start
# mosquitto on free loopback ports, so it needs mosquitto and openssl). Each
# crate's results go in target/mutants/CRATE: mutants.out/caught.txt,
# missed.txt, timeout.txt and unviable.txt, one mutant per line. It ends with
# a line of counts per crate. MUTANTS_JOBS sets how many mutants build and
# run at once (default 2). Needs cargo-mutants 27.1.0:
#
#     cargo install --locked --version 27.1.0 cargo-mutants
set -euo pipefail
cd "$(dirname "$0")/.."

case "${1:-}" in
-h | --help)
    sed -n '2,21p' "$0" | sed -E 's/^# ?//'
    exit 0
    ;;
esac

version=27.1.0
if ! cargo mutants --version 2>/dev/null | grep -qx "cargo-mutants $version"; then
    echo "mutants: needs cargo-mutants $version: cargo install --locked --version $version cargo-mutants" >&2
    exit 2
fi

crates=("$@")
if ((${#crates[@]} == 0)); then
    crates=(governor_core governor_sparkplug governor_mqtt governor_modbus governor_intent)
fi
target="${CARGO_TARGET_DIR:-target}"
jobs="${MUTANTS_JOBS:-2}"
summary=()
for crate in "${crates[@]}"; do
    flags=()
    if [[ "$crate" == governor_mqtt ]]; then
        flags=(--all-features)
    fi
    out="$target/mutants/$crate"
    mkdir -p "$out"
    echo "mutants: $crate"
    # cargo-mutants exits 2 when it missed a mutant and 3 when one timed
    # out; both are results to read, not failures of the run.
    status=0
    cargo mutants --package "$crate" --test-package "$crate" "${flags[@]}" \
        --jobs "$jobs" --no-shuffle --output "$out" || status=$?
    if ((status != 0 && status != 2 && status != 3)); then
        echo "mutants: cargo mutants failed on $crate (exit $status)" >&2
        exit 1
    fi
    count() {
        if [[ -f "$out/mutants.out/$1.txt" ]]; then
            grep -c . "$out/mutants.out/$1.txt" || true
        else
            echo 0
        fi
    }
    summary+=("$crate: $(count caught) caught, $(count missed) missed, $(count timeout) timed out, $(count unviable) unviable")
done
printf 'mutants: %s\n' "${summary[@]}"
