#!/usr/bin/env bash
# Fuzzes the decoders with cargo-fuzz: arbitrary bytes into the Modbus TCP
# and RTU frame decoders, the Sparkplug B payload codec and the MQTT packet
# decoder, checking that none panics and that what each reads encodes back
# (see fuzz/fuzz_targets/). Slow and on nightly, so scripts/ci.sh doesn't
# run it; .github/workflows/fuzz.yml does, weekly.
#
#     scripts/fuzz.sh [SECONDS] [TARGET...]
#
# Runs each target, or the ones named, for SECONDS (default 600), one after
# another, starting from the seeds in fuzz/seeds/TARGET; what it finds goes
# in target/fuzz-corpus/TARGET, which is kept between runs. A crash stops it
# with the input saved in fuzz/artifacts/TARGET/: turn that into a unit test
# in the decoder's own crate, then fix the decoder. Targets: modbus_tcp,
# modbus_rtu, sparkplug_payload, mqtt_packet. Needs the pinned nightly and
# cargo-fuzz 0.13.2, used for nothing else:
#
#     rustup toolchain install nightly-2026-12-02 --profile minimal
#     cargo install --locked --version 0.13.2 cargo-fuzz
set -euo pipefail
cd "$(dirname "$0")/.."

case "${1:-}" in
-h | --help)
    sed -n '2,20p' "$0" | sed -E 's/^# ?//'
    exit 0
    ;;
esac

toolchain=nightly-2026-12-02
version=0.13.2
seconds=${1:-600}
if ! [[ "$seconds" =~ ^[0-9]+$ ]] || ((seconds == 0)); then
    echo "fuzz: SECONDS must be a whole number above 0, not '$seconds'" >&2
    exit 2
fi
shift || true
targets=("$@")
if ((${#targets[@]} == 0)); then
    targets=(modbus_tcp modbus_rtu sparkplug_payload mqtt_packet)
fi
if ! rustup run "$toolchain" rustc --version >/dev/null 2>&1; then
    echo "fuzz: needs $toolchain: rustup toolchain install $toolchain --profile minimal" >&2
    exit 2
fi
if ! cargo "+$toolchain" fuzz --version 2>/dev/null | grep -qx "cargo-fuzz $version"; then
    echo "fuzz: needs cargo-fuzz $version: cargo install --locked --version $version cargo-fuzz" >&2
    exit 2
fi

for target in "${targets[@]}"; do
    if [[ ! -d "fuzz/seeds/$target" ]]; then
        echo "fuzz: no target $target (no fuzz/seeds/$target)" >&2
        exit 2
    fi
    corpus="target/fuzz-corpus/$target"
    mkdir -p "$corpus"
    echo "fuzz: $target for $seconds s"
    # New inputs go in the first directory; the seeds are only read.
    cargo "+$toolchain" fuzz run "$target" "$corpus" "fuzz/seeds/$target" -- \
        -max_total_time="$seconds" -print_final_stats=1
done
echo "fuzz: every target ran for $seconds s without a crash"
