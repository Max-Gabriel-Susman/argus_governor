#!/usr/bin/env bash
# Builds the core's Python bindings (crates/core-py) and puts the module
# where Python can import it as governor_core, then prints that directory.
# The simulated node in sim/battery/node_site.py looks there, or where
# GOVERNOR_CORE_PY says:
#
#     scripts/core-py.sh
#     GOVERNOR_CORE_PY=$(scripts/core-py.sh) .venv/bin/python sim/battery/node_site.py
#
# It's built with the stable ABI for CPython 3.10 and later, so one file
# serves Ubuntu 22.04's Python and newer ones.

set -euo pipefail
cd "$(dirname "$0")/.."

target="${CARGO_TARGET_DIR:-target}"
dir="$target/python"

cargo build --quiet -p governor_core_py
mkdir -p "$dir"
# A copy, not a link: the next build may replace the library while a Python
# that loaded this one is still running.
cp "$target/debug/libgovernor_core_py.so" "$dir/governor_core.abi3.so.new"
mv "$dir/governor_core.abi3.so.new" "$dir/governor_core.abi3.so"
cd "$dir" && pwd
