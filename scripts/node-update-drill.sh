#!/usr/bin/env bash
# The node update drill: the updater takes the node's kernel through every
# case docs/ota.md lists for it, with the node in QEMU under TCG, netbooted
# from a TFTP root that holds both slots, as the Level 3 host's does. One
# command, ending in PASS or FAIL:
#
#     scripts/node-update-drill.sh
#
# The site is bench-1, the canary ring (fleet/rollout.json): an update
# server, and a governor_updater supervising a governor_gateway that talks
# to the node over COM3 as a TCP socket. The updater's --node-root is the
# TFTP root's governor directory, so what it writes there is what the
# loader reads at the node's next start. QEMU's own TFTP server reads files
# as the loader asks for them, as the bench's dnsmasq does. The run hands
# QEMU a WDAT for q35's TCO watchdog (scripts/qemu-wdat.py), lets a reset
# reboot the guest (QEMU_REBOOT=1) and lets the TCO reset it.
#
# The node starts on kernel 0.9.0 (security version 1) in slot a,
# confirmed. The kernels are the QEMU image's own, signed under each
# version, except two built from the hardware image, which runs the node
# only from a configuration built into it: "silent", built without one,
# boots and never starts its node; "hangs", built with one and with
# GOVERNOR_STALL=tasks:5, starts its node and hangs it 5 s later. Five
# cases, each checked from the server's reports, the updater's log, the
# slots and the try file, the gateway's health file and the node's console:
#   1. good: 0.10.0 (security version 2) is installed in slot b, the try
#      file names b, and the gateway asks the node to start again. The node
#      boots b, on trial (the loader arms the watchdog for it), reports a
#      new start from b at 0.10.0 for the whole hold, and the updater marks
#      b confirmed and reports 0.10.0 confirmed.
#   2. bad signature: 0.11.0, signed by another key, is refused before it
#      reaches a slot and reported bad. The try file still names b, and the
#      node isn't asked to start again.
#   3. below the floor: 0.12.0, newer but at security version 1, after
#      0.10.0 raised the floor to 2, is reported below the floor and never
#      downloaded.
#   4. never healthy: 0.13.0, the silent kernel, installed in slot a. The
#      node boots it and never reports again. At the trial's deadline the
#      updater points the try file back at b, asks for a restart that the
#      silent kernel can't answer, and reports 0.13.0 rolled back. The
#      watchdog the loader armed for the kernel on trial resets the node,
#      and the loader boots b again, now raising its floor to 2.
#   5. hung: 0.14.0, the kernel that hangs, installed in slot a. The node
#      boots it and reports it, but it hangs before the hold is up; its own
#      watchdog resets it, the loader boots it again while the try file
#      still names it, and it hangs again. At the deadline the updater rolls
#      it back, and the next reset boots b.
# The watchdog in cases 4 and 5 is QEMU's emulation of the chipset's TCO,
# not the box's; nothing in the drill resets the node any other way.
#
# The run's files go in target/node-update-drill. The keys and certificates
# go in a temporary directory outside the repository and are deleted at the
# end. DRILL_NODE_UPDATE_PORT is the server's port (default 18892). It
# needs the QEMU image (cargo xtask build), openssl and python3; it builds
# the hardware image twice more, with and without the stall, and leaves it
# as it found it.

set -euo pipefail
cd "$(dirname "$0")/.."

target="${CARGO_TARGET_DIR:-target}"
bin="$target/debug"
dir=$(realpath -m "$target/node-update-drill")
port="${DRILL_NODE_UPDATE_PORT:-18892}"
repo="$dir/repo"
bundles="$dir/bundles"
manifest=fleet/rollout.json
site=bench-1
site_dir="$dir/$site"
tftp="$dir/tftp"
slots="$tftp/governor"
com1="$dir/com1.raw"
esp="$target/boot/qemu/debug/esp"
# The updater's timings: check every 2 s, give a node kernel 180 s from the
# switch to start and report, hold its reports for 20 s, read them every
# 2 s, ask again every 30 s while the node is on its old start.
timings=(--poll 2 --trial 180 --hold 20 --probe 2 --retry 1 --node-reask 30)

secrets=
server_pid=
updater_pid=
qemu_pid=

say() {
    printf 'node-update-drill: [%4d s] %s\n' "$SECONDS" "$*"
}

console() {
    sed 's/\x1b\[[0-9;?]*[a-zA-Z]//g; s/\r//g' "$com1" 2>/dev/null
}

fail() {
    printf 'node-update-drill: FAIL: %s\n' "$*" >&2
    echo "--- the node's console, the last lines:" >&2
    console | tail -n 15 >&2
    echo "--- the updater's log, the last lines:" >&2
    tail -n 15 "$site_dir/log" >&2 2>/dev/null || true
    printf 'node-update-drill: the logs are in %s\n' "$dir" >&2
    exit 1
}

cleanup() {
    for pid in $updater_pid $server_pid; do
        kill -KILL "$pid" 2>/dev/null || true
        wait "$pid" 2>/dev/null || true
    done
    if [[ -n "$qemu_pid" ]]; then
        kill -KILL -- "-$qemu_pid" 2>/dev/null || true
        wait "$qemu_pid" 2>/dev/null || true
    fi
    sleep 0.2
    if [[ -n "$secrets" ]]; then
        rm -rf "$secrets"
    fi
}
trap cleanup EXIT
trap 'exit 130' INT TERM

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
            fail "nothing like /$pattern/ in $(basename "$file") within $seconds s"
        fi
        sleep 0.5
    done
}

# The same on the node's console, past its first $3 lines.
await_console() {
    local pattern=$1 seconds=$2 after=$3
    local deadline=$((SECONDS + seconds))
    while :; do
        found=$(console | tail -n "+$((after + 1))" | grep -E -m1 "$pattern" || true)
        if [[ -n "$found" ]]; then
            return
        fi
        if ((SECONDS >= deadline)); then
            fail "nothing like /$pattern/ on the node's console within $seconds s"
        fi
        sleep 0.5
    done
}

console_mark() {
    console | wc -l
}

never() {
    local file=$1 pattern=$2 after=$3 why=$4
    if tail -n "+$((after + 1))" "$file" 2>/dev/null | grep -E -q "$pattern"; then
        fail "$why: $(tail -n "+$((after + 1))" "$file" | grep -E -m1 "$pattern")"
    fi
}

# A report from the site about node version $1 with outcome $2, past the
# first $4 lines, within $3 seconds.
reported() {
    local version=$1 outcome=$2 seconds=$3 after=$4
    local deadline=$((SECONDS + seconds)) line
    while :; do
        line=$(tail -n "+$((after + 1))" "$repo/reports.jsonl" 2>/dev/null |
            grep -F "\"site\":\"$site\"" | grep -F '"part":"node"' |
            grep -F "\"version\":\"$version\"" | grep -F "\"outcome\":\"$outcome\"" |
            head -n 1 || true)
        if [[ -n "$line" ]]; then
            found=$line
            return
        fi
        if ((SECONDS >= deadline)); then
            tail -n 3 "$repo/reports.jsonl" 2>/dev/null | sed 's/^/    /' >&2
            fail "$site didn't report node $version $outcome within $seconds s"
        fi
        sleep 0.5
    done
}

# A field of the health file's node part, or nothing.
node_field() {
    python3 -I - "$site_dir/health.json" "$1" <<'EOF' 2>/dev/null || true
import json, sys
try:
    n = json.load(open(sys.argv[1]))["node"]
    print(eval(sys.argv[2], {"n": n}))
except Exception:
    pass
EOF
}

# Waits up to $2 seconds for the health file to say the node runs from
# $1 ("a 0.9.0", say), with a boot nonce other than $3, and keeps the nonce
# in $nonce.
nonce=
await_node() {
    local want=$1 seconds=$2 not=${3:-} deadline=$((SECONDS + $2))
    while :; do
        nonce=$(node_field 'n["boot_nonce"]')
        if [[ "$(node_field 'n["boot"]["source"] + " " + n["boot"]["version"]')" == "$want" &&
            -n "$nonce" && "$nonce" != "$not" ]]; then
            return
        fi
        if ((SECONDS >= deadline)); then
            fail "the health file didn't say the node runs $want (a new start) within $seconds s: $(node_field 'n')"
        fi
        sleep 0.5
    done
}

try_file() {
    tr -d '\n' <"$slots/try" 2>/dev/null || echo none
}

fleet() {
    "$bin/governor_fleet" "$@"
}

# Signs kernel $4 as version $2 at security version $3 into $dir/kernels/$1
# (with the node release key in $5, if given) and packs it as a node bundle.
node_bundle() {
    local name=$1 version=$2 sv=$3 kernel=$4 key=${5:-}
    local out="$dir/kernels/$name"
    mkdir -p "$out"
    if [[ -n "$key" ]]; then
        GOVERNOR_NODE_KEY="$key" cargo xtask sign-kernel --kernel "$kernel" --version "$version" \
            --security-version "$sv" --slot "$out" >>"$dir/sign.log" 2>&1
    else
        cargo xtask sign-kernel --kernel "$kernel" --version "$version" \
            --security-version "$sv" --slot "$out" >>"$dir/sign.log" 2>&1
    fi || fail "xtask couldn't sign $name: $(tail -n 3 "$dir/sign.log")"
    fleet bundle --part node --version "$version" --security-version "$sv" \
        --out "$bundles/node-$version.tar.gz" \
        "kernel.elf=$out/kernel.elf" "kernel.sig=$out/kernel.sig" >/dev/null
}

# Releases node version $1 and stages it to the canary ring.
offer() {
    fleet release --repo "$repo" --keys "$secrets/keys" "$bundles/node-$1.tar.gz" >/dev/null
    fleet stage --repo "$repo" --keys "$secrets/keys" --manifest "$manifest" --part node --version "$1" >/dev/null
}

# --- Setup ---

[[ -f "$esp/EFI/BOOT/BOOTX64.EFI" && -f "$target/boot/qemu/debug/kernel.elf" ]] ||
    fail "the drill needs the QEMU image: cargo xtask build"
say "building"
for package in governor_gateway governor_updater governor_fleet; do
    cargo build --quiet -p "$package"
done
rm -rf "$dir"
mkdir -p "$dir" "$bundles" "$site_dir/slots/a"
: >"$site_dir/log"
secrets=$(mktemp -d)
scripts/make-certs.sh "$secrets/certs" "$site" >"$dir/certs.log" 2>&1 ||
    fail "scripts/make-certs.sh couldn't make the certificates (it needs openssl)"
fleet keys "$secrets/keys" >/dev/null
fleet init --repo "$repo" --keys "$secrets/keys" --manifest "$manifest" >/dev/null

cargo run --quiet -p governor_node --features json --bin node-config -- --out "$dir/node.bin" >/dev/null ||
    fail "node-config refused its defaults"
python3 -I scripts/qemu-wdat.py "$dir/wdat.aml"

# The kernels. The hardware image's two are built here and copied out; the
# hardware image is then built again as CI expects it.
say "building the hardware image's kernels: silent, and with the stall"
mkdir -p "$dir/kernels"
cargo xtask build >"$dir/build.log" 2>&1 || fail "cargo xtask build failed: $(tail -n 3 "$dir/build.log")"
cp "$target/boot/hardware/debug/kernel.elf" "$dir/kernels/silent.elf"
GOVERNOR_NODE_CONFIG="$dir/node.bin" GOVERNOR_STALL=tasks:5 cargo xtask build >"$dir/build.log" 2>&1 ||
    fail "the hardware image didn't build with the stall: $(tail -n 3 "$dir/build.log")"
cp "$target/boot/hardware/debug/kernel.elf" "$dir/kernels/hangs.elf"
cargo xtask build >"$dir/build.log" 2>&1 || fail "cargo xtask build failed: $(tail -n 3 "$dir/build.log")"
kernel="$target/boot/qemu/debug/kernel.elf"
key="$target/boot/dev-key/node-release.pub"
[[ -f "$key" ]] || fail "no development node key at $key"
mkdir -p "$secrets/rogue"
cargo xtask node-key "$secrets/rogue" >"$dir/rogue.log" 2>&1 || fail "xtask couldn't make the other node key: $(tail -n 3 "$dir/rogue.log")"
node_bundle good 0.10.0 2 "$kernel"
node_bundle rogue 0.11.0 2 "$kernel" "$secrets/rogue"
node_bundle low 0.12.0 1 "$kernel"
node_bundle silent 0.13.0 2 "$dir/kernels/silent.elf"
node_bundle hangs 0.14.0 2 "$dir/kernels/hangs.elf"

# The gateway, 0.1.0 in its slot a, as the update drill has it.
gateway="$bin/governor_gateway"
fleet bundle --part gateway --version 0.1.0 --security-version 1 --exec governor_gateway \
    --out "$bundles/gateway-0.1.0.tar.gz" "governor_gateway=$gateway" >/dev/null
tar -xzf "$bundles/gateway-0.1.0.tar.gz" -C "$site_dir/slots/a"
ln -s a "$site_dir/slots/current"

# The TFTP root: the QEMU image, and kernel 0.9.0 in slot a, confirmed.
cp -r "$esp" "$tftp"
mkdir -p "$slots/a"
cargo xtask sign-kernel --kernel "$kernel" --version 0.9.0 --security-version 1 --slot "$slots/a" >>"$dir/sign.log" 2>&1 ||
    fail "xtask couldn't sign slot a"
: >"$slots/a/confirmed"
echo a >"$slots/try"

say "starting the node"
node_port=$(python3 -I -c 'import socket; s = socket.socket(); s.bind(("127.0.0.1", 0)); print(s.getsockname()[1])')
QEMU_REBOOT=1 QEMU_TIMEOUT=0 setsid scripts/qemu-run.sh --tcg --netboot "$tftp" \
    -fw_cfg "name=opt/governor/node,file=$dir/node.bin" \
    -chardev null,id=com2 -device isa-serial,chardev=com2,index=1,iobase=0x2f8,irq=3 \
    -chardev "socket,id=com3,host=127.0.0.1,port=$node_port,server=on,wait=off" \
    -device isa-serial,chardev=com3,index=2,iobase=0x3e8,irq=7 \
    -acpitable "file=$dir/wdat.aml" -global ICH9-LPC.noreboot=false \
    -trace tco_timer_expired \
    </dev/null >"$com1" 2>&1 &
qemu_pid=$!

fleet serve --repo "$repo" --listen "127.0.0.1:$port" \
    --cert "$secrets/certs/broker.crt" --key "$secrets/certs/broker.key" \
    --client-ca "$secrets/certs/ca.crt" --no-refresh >>"$dir/server.log" 2>&1 &
server_pid=$!
await "$dir/server.log" "serving" 10 0

"$bin/governor_updater" --server "https://127.0.0.1:$port" --ca "$secrets/certs/ca.crt" \
    --cert "$secrets/certs/$site.crt" --key "$secrets/certs/$site.key" \
    --site "$site" --root "$repo/metadata/1.root.json" --state "$site_dir/state" \
    --slots "$site_dir/slots" --health "$site_dir/health.json" "${timings[@]}" \
    --node-root "$slots" --node-key "$key" --node-restart "$site_dir/restart" \
    --run "$site_dir/slots/current/governor_gateway" --uplink json --upstream 127.0.0.1:9 \
    --site "$site" --store "$site_dir/store" --node "tcp:127.0.0.1:$node_port" \
    --health "$site_dir/health.json" --node-restart "$site_dir/restart" >>"$site_dir/log" 2>&1 &
updater_pid=$!
await "$site_dir/log" "updater started.*node=\"?0\.9\.0" 10 0
await_node "a 0.9.0" 300
say "the node runs 0.9.0 from slot a (start $nonce), and the updater took it as confirmed"
grep -qx "a" <<<"$(try_file)" || fail "the try file names $(try_file), not a"
first=$nonce

# --- 1. Good ---

say "case 1: a good kernel, 0.10.0, goes to slot b and is confirmed"
reports_before=$(mark "$repo/reports.jsonl")
log_before=$(mark "$site_dir/log")
console_before=$(console_mark)
offer 0.10.0
await "$site_dir/log" "switching the node's kernel.*slot=\"?b" 60 "$log_before"
[[ "$(try_file)" == b ]] || fail "the try file names $(try_file) after the switch, not b"
[[ ! -e "$slots/b/confirmed" ]] || fail "slot b was confirmed before its trial"
await_console "^The kernel is on trial: the watchdog is armed for it, the firmware's \(WDAT\)" 300 "$console_before"
await_console "^This kernel is slot b: version 0\.10\.0, security version 2, security floor 1$" 60 "$console_before"
await_node "b 0.10.0" 120 "$first"
second=$nonce
reported 0.10.0 confirmed 120 "$reports_before"
[[ -e "$slots/b/confirmed" ]] || fail "0.10.0 was reported confirmed, but slot b has no confirmed mark"
[[ "$(try_file)" == b ]] || fail "the try file names $(try_file) after the confirm, not b"
grep -q '"active": *"0.10.0"' "$site_dir/state/state.json" ||
    grep -q '"active":"0.10.0"' "$site_dir/state/state.json" || fail "the updater's state doesn't have 0.10.0 active"
say "case 1: PASS: the node started b on trial (start $second), and b is confirmed"

# --- 2. Bad signature ---

say "case 2: 0.11.0, signed by another key, is refused"
reports_before=$(mark "$repo/reports.jsonl")
log_before=$(mark "$site_dir/log")
kernel_b=$(sha256sum "$slots/b/kernel.elf" | cut -d' ' -f1)
offer 0.11.0
reported 0.11.0 bad 60 "$reports_before"
grep -qF "the kernel's signature" <<<"$found" || fail "0.11.0 was reported bad, but not for its signature: $found"
never "$site_dir/log" "switching the node's kernel|asking the node to start again" "$log_before" "the updater switched or restarted the node for a refused kernel"
[[ "$(try_file)" == b ]] || fail "the try file names $(try_file) after the refusal, not b"
# The QEMU kernels are the same bytes in every bundle here: only the signature
# tells the refused one apart.
[[ ! -e "$slots/a/kernel.sig" ]] || ! cmp -s "$slots/a/kernel.sig" "$dir/kernels/rogue/kernel.sig" ||
    fail "the refused kernel reached slot a"
[[ "$(sha256sum "$slots/b/kernel.elf" | cut -d' ' -f1)" == "$kernel_b" ]] || fail "slot b changed"
[[ "$(node_field 'n["boot_nonce"]')" == "$second" ]] || fail "the node started again for a refused kernel"
say "case 2: PASS: refused before it reached a slot, and the node kept running"

# --- 3. Below the floor ---

say "case 3: 0.12.0, newer but at security version 1, below the floor of 2"
reports_before=$(mark "$repo/reports.jsonl")
log_before=$(mark "$site_dir/log")
offer 0.12.0
reported 0.12.0 below_floor 60 "$reports_before"
never "$site_dir/log" "downloading.*node-0\.12\.0" "$log_before" "the updater downloaded a kernel below its floor"
say "case 3: PASS: reported below the floor, never downloaded"

# --- 4. Never healthy ---

say "case 4: 0.13.0 boots and never starts its node"
reports_before=$(mark "$repo/reports.jsonl")
log_before=$(mark "$site_dir/log")
console_before=$(console_mark)
offer 0.13.0
await "$site_dir/log" "switching the node's kernel.*slot=\"?a" 60 "$log_before"
await_console "^This kernel is slot a: version 0\.13\.0, security version 2, security floor 1$" 300 "$console_before"
say "   the node runs the silent kernel; waiting out the trial"
reported 0.13.0 rolled_back 300 "$reports_before"
await "$site_dir/log" "rolling the node's kernel back.*slot=\"?b" 5 "$log_before"
[[ "$(try_file)" == b ]] || fail "the try file names $(try_file) after the rollback, not b"
rolled=$(console_mark)
say "   rolled back; waiting for the watchdog armed for the trial"
await "$com1" "tco_timer_expired.*timeouts_no=1 no_reboot=0/0" 240 0
await_console "^This kernel is slot b: version 0\.10\.0, security version 2, security floor 2$" 300 "$rolled"
await_node "b 0.10.0" 120 "$second"
third=$nonce
grep -qF '"0.13.0"' "$site_dir/state/state.json" || fail "the updater didn't mark 0.13.0 bad"
say "case 4: PASS: rolled back at the deadline; the trial's watchdog reset the node, and b runs again (start $third), floor 2"

# --- 5. Hung ---

say "case 5: 0.14.0 starts its node and hangs it"
reports_before=$(mark "$repo/reports.jsonl")
log_before=$(mark "$site_dir/log")
console_before=$(console_mark)
expired_before=$(grep -c tco_timer_expired "$com1" || true)
offer 0.14.0
await "$site_dir/log" "switching the node's kernel.*slot=\"?a" 60 "$log_before"
await_console "^This kernel is slot a: version 0\.14\.0, security version 2, security floor 2$" 300 "$console_before"
await_console "^Stall drill: hanging the node now" 120 "$console_before"
reported 0.14.0 rolled_back 300 "$reports_before"
[[ "$(try_file)" == b ]] || fail "the try file names $(try_file) after the rollback, not b"
[[ ! -e "$slots/a/confirmed" ]] || fail "slot a was confirmed for a kernel that hangs"
rolled=$(console_mark)
await_console "^This kernel is slot b: version 0\.10\.0, security version 2, security floor 2$" 300 "$rolled"
await_node "b 0.10.0" 120 "$third"
starts=$(console | tail -n "+$((console_before + 1))" | grep -c "^This kernel is slot a: version 0\.14\.0" || true)
expired=$(($(grep -c tco_timer_expired "$com1" || true) - expired_before))
((expired >= 2)) || fail "the TCO timed out $expired times during case 5, so no watchdog reset"
say "case 5: PASS: 0.14.0 started $starts time(s), the watchdog reset it, and it was rolled back to b (start $nonce)"

say "PASS: every node case in docs/ota.md's drill"
