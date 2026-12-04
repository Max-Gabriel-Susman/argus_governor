#!/usr/bin/env bash
# Builds the PLC's trip (plc/trip.st) with OpenPLC's toolchain and drives it
# through every row of its state table (plc/check_trip.py).
#
#     scripts/plc-check.sh [compile]   the compiled program, here
#     scripts/plc-check.sh runtime     the same, then OpenPLC's runtime
#
# compile, the default, and what scripts/ci.sh runs: fetches OpenPLC v3 at
# the commit pinned below (its matiec compiler and its library, nothing
# else), builds matiec once into target/plc/, compiles the program with the
# flags OpenPLC's runtime uses, builds it with plc/harness.cpp into a shared
# library, and runs the table on it on a stepped clock. About 30 s the first
# time, a few after. Needs git, g++, make, autoconf, automake, bison, flex
# and python3.
#
# runtime: compile, then builds OpenPLC v3's Docker image from its own
# Dockerfile at the same commit (once; it's tagged with the commit), starts
# it with its web interface and Modbus server on loopback ports only
# (PLC_HTTP_PORT, default 18080, and PLC_MODBUS_PORT, default 15020),
# uploads and compiles the program through the web interface, and runs the
# table over Modbus TCP on the wall clock, restarting the program before
# each scenario. The container is removed at the end. Needs Docker (DOCKER
# names the command, default docker) and the venv .venv/ with pymodbus, as
# scripts/ci.sh makes it. It logs in as OpenPLC's default user, which a
# fresh container has; OPENPLC_USER and OPENPLC_PASSWORD override it.
set -euo pipefail
cd "$(dirname "$0")/.."

case "${1:-compile}" in
-h | --help)
    sed -n '2,25p' "$0" | sed -E 's/^# ?//'
    exit 0
    ;;
compile | runtime) mode="${1:-compile}" ;;
*)
    echo "plc-check: say compile or runtime, not '$1' (--help says more)" >&2
    exit 2
    ;;
esac

# OpenPLC v3, archived Apr 4, 2026 at this commit, its last. Its runtime
# compiles Structured Text with the matiec it carries in utils/matiec_src.
openplc_url=https://github.com/thiagoralves/OpenPLC_v3.git
openplc_commit=b5d41356dab4aeadca0dd7ca64ba542f870b595d
short="${openplc_commit:0:7}"
root="$PWD"
target="${CARGO_TARGET_DIR:-target}"
work="$(mkdir -p "$target/plc" && cd "$target/plc" && pwd)"
source="$work/openplc-v3-$short"
build="$work/build"

for tool in git g++ make autoreconf bison flex python3; do
    if ! command -v "$tool" >/dev/null; then
        echo "plc-check: needs $tool (on Debian or Ubuntu: apt install git g++ make autoconf automake bison flex python3)" >&2
        exit 1
    fi
done

# OpenPLC's matiec, and the library its runtime compiles programs with.
# Only those paths are checked out.
if [[ ! -x "$source/utils/matiec_src/iec2c" ]]; then
    rm -rf "$source"
    for try in 1 2 3; do
        if git clone --quiet --filter=blob:none --no-checkout --sparse "$openplc_url" "$source"; then
            break
        fi
        rm -rf "$source"
        if ((try == 3)); then
            echo "plc-check: couldn't fetch $openplc_url" >&2
            exit 1
        fi
        sleep 5
    done
    git -C "$source" sparse-checkout set --no-cone \
        /utils/matiec_src/ /webserver/lib/ /webserver/core/lib/ /webserver/core/c_blocks.h
    git -C "$source" checkout --quiet "$openplc_commit"
    echo "plc-check: building matiec from OpenPLC v3 at $short"
    (
        cd "$source/utils/matiec_src"
        autoreconf -i >../matiec-build.log 2>&1
        ./configure >>../matiec-build.log 2>&1
        make -j"$(nproc)" >>../matiec-build.log 2>&1
    ) || {
        echo "plc-check: matiec didn't build; its log:" >&2
        cat "$source/utils/matiec-build.log" >&2
        exit 1
    }
fi
iec2c="$source/utils/matiec_src/iec2c"

# The program to C, as OpenPLC's runtime does it (scripts/compile_program.sh
# there: the same flags, its library), then the C into a shared library with
# the harness, built as C++ with OpenPLC's headers, as the runtime builds it.
rm -rf "$build"
mkdir -p "$build"
(cd "$build" && "$iec2c" -f -l -p -r -R -a -I "$source/webserver/lib" "$root/plc/trip.st" >iec2c.log 2>&1) || {
    echo "plc-check: matiec refused plc/trip.st:" >&2
    cat "$build/iec2c.log" >&2
    exit 1
}
g++ -shared -fPIC -O1 -w -I "$build" -I "$source/webserver/core/lib" -o "$build/libtrip.so" \
    -x c++ "$build/Config0.c" "$build/Res0.c" plc/harness.cpp
echo "plc-check: plc/trip.st compiled with matiec at OpenPLC v3 $short"

python=python3
if [[ -x .venv/bin/python ]]; then
    python=.venv/bin/python
fi
echo "plc-check: the state table on the compiled program"
"$python" -I plc/check_trip.py --compiled "$build/libtrip.so"

if [[ "$mode" == compile ]]; then
    exit 0
fi

# The runtime, in Docker.
docker="${DOCKER:-docker}"
http_port="${PLC_HTTP_PORT:-18080}"
modbus_port="${PLC_MODBUS_PORT:-15020}"
url="http://127.0.0.1:$http_port"
image="argus-openplc-v3:$short"
name="argus-plc-check-$$"
if ! "$python" -I -c 'import pymodbus' 2>/dev/null; then
    echo "plc-check: runtime needs pymodbus in .venv/ (scripts/ci.sh makes it)" >&2
    exit 1
fi
scratch="$(mktemp -d)"
cleanup() {
    "$docker" stop "$name" >/dev/null 2>&1 || true
    rm -rf "$scratch"
}
trap cleanup EXIT

if ! "$docker" image inspect "$image" >/dev/null 2>&1; then
    echo "plc-check: building $image from OpenPLC v3's Dockerfile at $short (several minutes, once)"
    git clone --quiet "$openplc_url" "$scratch/openplc"
    git -C "$scratch/openplc" checkout --quiet "$openplc_commit"
    "$docker" build --tag "$image" "$scratch/openplc"
fi

echo "plc-check: starting $image as $name on 127.0.0.1:$http_port (web) and :$modbus_port (Modbus)"
"$docker" run --detach --rm --name "$name" \
    --publish "127.0.0.1:$http_port:8080" --publish "127.0.0.1:$modbus_port:502" "$image" >/dev/null
for _ in $(seq 120); do
    if curl --silent --fail --output /dev/null "$url/login"; then
        break
    fi
    sleep 1
done

jar="$scratch/cookies"
web() {
    curl --silent --show-error --fail --cookie "$jar" --cookie-jar "$jar" "$@"
}
web --output /dev/null --data-urlencode "username=${OPENPLC_USER:-openplc}" \
    --data-urlencode "password=${OPENPLC_PASSWORD:-openplc}" "$url/login"

# Upload: the runtime saves the file under a random name, then a second form
# records it and sends us on to compile it.
page="$(web --form "file=@plc/trip.st;filename=trip.st" "$url/upload-program")"
file="$(sed -n "s/.*value='\([0-9]*\.st\)' id='prog_file'.*/\1/p" <<<"$page")"
epoch="$(sed -n "s/.*value='\([0-9]*\)' id='epoch_time'.*/\1/p" <<<"$page")"
if [[ -z "$file" || -z "$epoch" ]]; then
    echo "plc-check: the runtime didn't take the upload (not logged in?)" >&2
    exit 1
fi
web --output /dev/null --data-urlencode "prog_name=argus_governor trip" \
    --data-urlencode "prog_descr=plc/trip.st, from scripts/plc-check.sh" \
    --data-urlencode "prog_file=$file" --data-urlencode "epoch_time=$epoch" \
    "$url/upload-program-action"
web --output /dev/null "$url/compile-program?file=$file"
echo "plc-check: the runtime is compiling the program"
logs=""
for _ in $(seq 600); do
    logs="$(web "$url/compilation-logs")"
    if grep -q "Compilation finished successfully" <<<"$logs"; then
        break
    fi
    if grep -q "Compilation finished with errors" <<<"$logs"; then
        echo "plc-check: the runtime couldn't compile plc/trip.st:" >&2
        echo "$logs" >&2
        exit 1
    fi
    sleep 1
done
if ! grep -q "Compilation finished successfully" <<<"$logs"; then
    echo "plc-check: the runtime was still compiling after 10 minutes" >&2
    exit 1
fi

echo "plc-check: the state table on OpenPLC v3's runtime, over Modbus TCP"
"$python" -I plc/check_trip.py --modbus "127.0.0.1:$modbus_port" --http "$url"
