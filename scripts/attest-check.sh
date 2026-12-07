#!/usr/bin/env bash
# Checks the node's attestation end to end in QEMU, under TCG, with swtpm as
# the TPM (docs/attestation.md):
#
#     scripts/attest-check.sh
#
# The node netboots from a TFTP root that holds slot a, as the Level 3
# host's does, and the gateway's --attest names that root's governor
# directory, where it leaves a nonce for each start. A stand-in host
# (governor_upstream) offers leases over JSON lines.
#   1. unpinned: the loader measures the kernel into PCR 12 and quotes PCRs
#      7 and 12 over the nonce; the gateway, with no pins, finds the quote
#      sound, PCR 12 the measurement of slot a's kernel (worked out here,
#      apart from the gateway), and says the key and PCR 7 aren't pinned. It
#      leaves a fresh nonce and keeps the used one with the start's boot
#      nonce. Leases are relayed, since nothing requires a verified start;
#   2. the key pinned, PCR 7 pinned to another value, and --attest-require:
#      refused, and every lease withheld;
#   3. both pinned as the node reported them: verified, from nonce.used,
#      since the start is the same; leases relayed;
#   4. the node asked to start again: it quotes over the fresh nonce, and a
#      gateway started again verifies the new start;
#   5. once more, but the nonce the gateway left is replaced after the
#      loader read it, so the quote is over a nonce the gateway doesn't
#      expect, as an old quote replayed would be: refused, leases withheld;
#   6. the attestation key worked out apart from the loader: swtpm started
#      again on the same state, tpm2_createprimary under the endorsement
#      hierarchy with the same template gives the key the node reported, and
#      tpm2_readpublic's qualified name is what the gateway checks the
#      quote's signer against;
#   7. the node started without a TPM: the loader says it found none, and
#      the gateway refuses the start and withholds its leases.
#
# Without swtpm or tpm2-tools it says SKIP and exits 0, unless
# ATTEST_CHECK_STRICT is 1, as in CI, which fails. Its files go in
# target/attest-check. ATTEST_CHECK_TPM_PORT is swtpm's TCP port for step 6
# (default 2423, its control port the next one). The TPM is simulated: the
# box's own (an SLB9665, which makes no RSA keys here) is the checkoff
# list's.

set -euo pipefail
cd "$(dirname "$0")/.."

target="${CARGO_TARGET_DIR:-target}"
esp="$target/boot/qemu/debug/esp"
kernel="$target/boot/qemu/debug/kernel.elf"
bin=$(realpath -m "$target/debug")
dir=$(realpath -m "$target/attest-check")
tpm_port="${ATTEST_CHECK_TPM_PORT:-2423}"

say() {
    printf 'attest-check: %s\n' "$*"
}

fail() {
    printf 'attest-check: FAIL: %s\n' "$*" >&2
    if [[ -f "$dir/com1.raw" ]]; then
        echo "--- COM1, the last lines:" >&2
        com1 | tail -n 15 >&2
    fi
    for log in "$dir"/gateway-*.log; do
        [[ -f "$log" ]] || continue
        echo "--- $(basename "$log"), the last lines:" >&2
        tail -n 8 "$log" >&2
    done
    printf 'attest-check: the logs are in %s\n' "$dir" >&2
    exit 1
}

for tool in swtpm tpm2_createprimary tpm2_readpublic python3; do
    if ! command -v "$tool" >/dev/null; then
        if [[ "${ATTEST_CHECK_STRICT:-0}" == 1 ]]; then
            fail "no $tool here: sudo apt install swtpm swtpm-tools tpm2-tools python3"
        fi
        say "SKIP: no $tool here (sudo apt install swtpm swtpm-tools tpm2-tools python3)"
        exit 0
    fi
done
[[ -f "$esp/EFI/BOOT/BOOTX64.EFI" && -f "$kernel" ]] ||
    fail "the check needs the QEMU image: cargo xtask build"

qemu_pid=
swtpm_pid=
host_pid=
gateway_pid=
cleanup() {
    for pid in $gateway_pid $host_pid $swtpm_pid; do
        kill -KILL "$pid" 2>/dev/null || true
        wait "$pid" 2>/dev/null || true
    done
    if [[ -n "$qemu_pid" ]]; then
        kill -KILL -- "-$qemu_pid" 2>/dev/null || true
        wait "$qemu_pid" 2>/dev/null || true
    fi
}
trap cleanup EXIT
trap 'exit 130' INT TERM

com1() { # COM1 so far, without the firmware's escapes
    sed 's/\x1b\[[0-9;?]*[a-zA-Z]//g; s/\r//g' "$dir/com1.raw" 2>/dev/null || true
}

wait_for() { # <seconds> <what> <command...>
    local seconds="$1" what="$2"
    shift 2
    for _ in $(seq "$seconds"); do
        if "$@"; then
            return 0
        fi
        sleep 1
    done
    fail "$what"
}

free_port() {
    python3 -I -c 'import socket; s = socket.socket(); s.bind(("127.0.0.1", 0)); print(s.getsockname()[1])'
}

say "building"
cargo build --quiet -p governor_gateway -p governor_upstream
rm -rf "$dir"
mkdir -p "$dir"
cargo run --quiet -p governor_node --features json --bin node-config -- --out "$dir/node.bin" >/dev/null ||
    fail "node-config refused its defaults"

# The TFTP root: the QEMU image, and its kernel signed into slot a,
# confirmed. The first nonce is left here, as the gateway's first start
# would leave it, so the node's first start has one to quote over.
tftp="$dir/tftp"
root="$tftp/governor"
cp -r "$esp" "$tftp"
mkdir -p "$root/a"
cargo xtask sign-kernel --kernel "$kernel" --version 0.9.8-a --security-version 1 \
    --slot "$root/a" >"$dir/sign.log" 2>&1 || fail "xtask couldn't sign slot a: $(tail -n 3 "$dir/sign.log")"
: >"$root/a/confirmed"
echo a >"$root/try"
python3 -I -c 'import secrets; print(secrets.token_hex(32))' >"$root/nonce"

# PCR 12 as the loader leaves it for slot a: SHA-256 of 32 zero bytes and
# the SHA-256 of the kernel's bytes, worked out here.
measured=$(python3 -I - "$root/a/kernel.elf" <<'EOF'
import hashlib, sys
inner = hashlib.sha256(open(sys.argv[1], "rb").read()).digest()
print(hashlib.sha256(bytes(32) + inner).hexdigest())
EOF
)

host_port=$(free_port)
"$bin/governor_upstream" --listen "127.0.0.1:$host_port" --duration 2000 >"$dir/host.log" 2>&1 &
host_pid=$!

start_node() { # <with tpm: yes or no>
    : >"$dir/com1.raw"
    node_port=$(free_port)
    local tpm=()
    if [[ "$1" == yes ]]; then
        mkdir -p "$dir/swtpm"
        swtpm socket --tpm2 --tpmstate "dir=$dir/swtpm" --ctrl "type=unixio,path=$dir/swtpm.sock" \
            --flags startup-clear >>"$dir/swtpm.log" 2>&1 &
        swtpm_pid=$!
        wait_for 10 "swtpm didn't open its socket" test -S "$dir/swtpm.sock"
        tpm=(-chardev "socket,id=chrtpm,path=$dir/swtpm.sock"
            -tpmdev emulator,id=tpm0,chardev=chrtpm -device tpm-tis,tpmdev=tpm0)
    fi
    QEMU_REBOOT=1 QEMU_TIMEOUT=0 setsid scripts/qemu-run.sh --tcg --netboot "$tftp" \
        -fw_cfg "name=opt/governor/node,file=$dir/node.bin" \
        -chardev null,id=com2 -device isa-serial,chardev=com2,index=1,iobase=0x2f8,irq=3 \
        -chardev "socket,id=com3,host=127.0.0.1,port=$node_port,server=on,wait=off" \
        -device isa-serial,chardev=com3,index=2,iobase=0x3e8,irq=7 \
        "${tpm[@]}" </dev/null >"$dir/com1.raw" 2>&1 &
    qemu_pid=$!
}

stop_node() {
    kill -KILL -- "-$qemu_pid" 2>/dev/null || true
    wait "$qemu_pid" 2>/dev/null || true
    qemu_pid=
    if [[ -n "$swtpm_pid" ]]; then
        kill -TERM "$swtpm_pid" 2>/dev/null || true
        wait "$swtpm_pid" 2>/dev/null || true
        swtpm_pid=
    fi
}

health=
start_gateway() { # <name> [attestation options...]
    local name=$1
    shift
    health="$dir/health-$name.json"
    "$bin/governor_gateway" --uplink json --upstream "127.0.0.1:$host_port" --site attest-check \
        --store "$dir/telemetry-$name.db" --node "tcp:127.0.0.1:$node_port" \
        --health "$health" --node-restart "$dir/restart" --attest "$root" "$@" \
        >"$dir/gateway-$name.log" 2>&1 &
    gateway_pid=$!
}

stop_gateway() {
    kill -TERM "$gateway_pid" 2>/dev/null || true
    wait "$gateway_pid" 2>/dev/null || true
    gateway_pid=
}

# A field of the health file's node part, or nothing yet.
node_field() { # <python expression on n, the node part>
    python3 -I - "$health" "$1" <<'EOF' 2>/dev/null || true
import json, sys
try:
    n = json.load(open(sys.argv[1]))["node"]
    print(eval(sys.argv[2], {"n": n}))
except Exception:
    pass
EOF
}

verdict() {
    node_field 'n["attestation"]["verdict"] + ": " + str(n["attestation"].get("reason") or n["attestation"].get("slots"))'
}

is_verdict() { # <expected verdict line>
    [[ "$(verdict)" == "$1" ]]
}

# Waits for the gateway to say the node's start is $1, within $2 seconds.
await_verdict() {
    local expected=$1 seconds=$2
    for _ in $(seq "$seconds"); do
        is_verdict "$expected" && return 0
        kill -0 "$gateway_pid" 2>/dev/null || fail "the gateway stopped, waiting for \"$expected\""
        sleep 1
    done
    fail "the health file says \"$(verdict)\", not \"$expected\", after $seconds s"
}

accepted() { grep -q "lease accepted" "$dir/gateway-$1.log"; }
withheld() { grep -q "lease withheld: the node's start isn't verified" "$dir/gateway-$1.log"; }

# Leases reach the node: one accepted within $2 seconds, and none withheld
# once the start was verified (one that comes before the gateway has read
# the quote is withheld, as it should be).
relays() {
    wait_for "$2" "the gateway relayed no lease to a start it should" accepted "$1"
    if sed -n "/the node's start is verified/,\$p" "$dir/gateway-$1.log" | grep -q "lease withheld"; then
        fail "the gateway withheld a lease from a start it had verified"
    fi
    return 0
}

# Leases withheld, and none accepted, over $2 seconds.
withholds() {
    wait_for "$2" "the gateway didn't say it withheld a lease" withheld "$1"
    sleep 4
    accepted "$1" && fail "a lease reached a start that wasn't verified"
    return 0
}

tpm_lines() { com1 | grep -c "^The TPM measured the kernel into PCR 12 and quoted PCRs 7 and 12 over the gateway's nonce$" || true; }

used() { cat "$root/nonce.used" 2>/dev/null || true; }

# Asks the node to start again, as node-restart-check.sh does, and waits for
# its next quote: COM1's quote line seen $1 times in all.
restart_node() {
    local times=$1 nonce requests=0 before
    nonce=$(node_field 'n["boot_nonce"]')
    resets() { com1 | grep -c "^The gateway asked for a restart" || true; }
    before=$(resets)
    while [[ "$(resets)" == "$before" ]]; do
        ((requests < 5)) || fail "the node never reset after 5 requests"
        requests=$((requests + 1))
        echo "$nonce" >"$dir/restart"
        for _ in $(seq 20); do
            sleep 1
            [[ "$(resets)" != "$before" ]] && break
            [[ "$(node_field 'n["restart"]["outcome"]')" == unanswered && ! -e "$dir/restart" ]] && break
        done
    done
    gateway_stopped() { ! kill -0 "$gateway_pid" 2>/dev/null; }
    wait_for 120 "the gateway didn't stop when the node started again" gateway_stopped
    wait "$gateway_pid" 2>/dev/null || true
    gateway_pid=
    quoted() { [[ "$(tpm_lines)" -ge "$times" ]]; }
    wait_for 240 "the node's next start didn't quote" quoted
    say "   the node took the request ($requests asked) and started again"
}

say "1. unpinned: the quote holds, PCR 12 is slot a's kernel, and the pins are named"
nonce0=$(tr -d '\n' <"$root/nonce")
start_node yes
start_gateway 1
await_verdict "unpinned: the attestation key and PCR 7 not pinned" 300
boot1=$(node_field 'n["boot_nonce"]')
key=$(node_field 'n["attestation"]["key"]')
pcr7=$(node_field 'n["attestation"]["pcr7"]')
pcr12=$(node_field 'n["attestation"]["pcr12"]')
[[ "$(node_field 'n["attestation"]["slots"]')" == a ]] || fail "the gateway doesn't name slot a"
[[ "$key" =~ ^[0-9a-f]{128}$ ]] || fail "the reported key is \"$key\", not 128 hex digits"
[[ "$pcr7" =~ ^[0-9a-f]{64}$ ]] || fail "the reported PCR 7 is \"$pcr7\", not 64 hex digits"
[[ "$pcr12" == "$measured" ]] || fail "PCR 12 is $pcr12, not $measured, slot a's kernel measured"
[[ "$(tpm_lines)" == 1 ]] || fail "COM1 doesn't say the TPM quoted"
com1 | grep -Fqx "PCR 7 is $pcr7, PCR 12 is $pcr12" || fail "COM1's PCR values aren't the ones the gateway read"
[[ "$(used)" == "$boot1 $nonce0" ]] || fail "nonce.used is \"$(used)\", not \"$boot1 $nonce0\""
[[ "$(tr -d '\n' <"$root/nonce")" != "$nonce0" ]] || fail "the gateway left no fresh nonce"
relays 1 30
stop_gateway
say "   start $boot1 quoted over the nonce left for it; PCR 12 $pcr12; key and PCR 7 to pin; a fresh nonce left"

say "2. PCR 7 pinned to another value, with --attest-require: refused, leases withheld"
printf '%s\n' "$key" >"$dir/ak.hex"
other7=$(python3 -I -c 'import sys; v = bytes.fromhex(sys.argv[1]); print(bytes([v[0] ^ 1]).hex() + v[1:].hex())' "$pcr7")
nonce1=$(tr -d '\n' <"$root/nonce")
start_gateway 2 --attest-key "$dir/ak.hex" --attest-pcr7 "$other7" --attest-require
await_verdict "refused: PCR 7 isn't the pinned value" 120
withholds 2 30
[[ "$(tr -d '\n' <"$root/nonce")" == "$nonce1" ]] || fail "a gateway started again during the same start left another nonce"
stop_gateway
say "   refused for PCR 7, every lease withheld, the nonce for the next start left alone"

say "3. both pinned as reported, with --attest-require: verified, leases relayed"
start_gateway 3 --attest-key "$dir/ak.hex" --attest-pcr7 "$pcr7" --attest-require
await_verdict "verified: a" 120
relays 3 30
say "   verified against nonce.used, since the start is the same"

say "4. the next start quotes over the fresh nonce, and is verified"
restart_node 2
start_gateway 4 --attest-key "$dir/ak.hex" --attest-pcr7 "$pcr7" --attest-require
await_verdict "verified: a" 240
boot2=$(node_field 'n["boot_nonce"]')
[[ "$boot2" != "$boot1" ]] || fail "the node's boot nonce didn't change"
[[ "$(used)" == "$boot2 $nonce1" ]] || fail "nonce.used is \"$(used)\", not \"$boot2 $nonce1\""
relays 4 30
say "   start $boot2, quoted over $nonce1, verified"

say "5. a quote over a nonce the gateway didn't leave for the start: refused"
restart_node 3
python3 -I -c 'import secrets; print(secrets.token_hex(32))' >"$root/nonce"
start_gateway 5 --attest-key "$dir/ak.hex" --attest-pcr7 "$pcr7" --attest-require
await_verdict "refused: the quote's nonce isn't the one left for this start" 240
withholds 5 30
stop_gateway
say "   refused as an old quote would be, every lease withheld"

say "6. the attestation key, worked out apart from the loader"
stop_node
swtpm socket --tpm2 --tpmstate "dir=$dir/swtpm" \
    --server "type=tcp,port=$tpm_port,bindaddr=127.0.0.1" \
    --ctrl "type=tcp,port=$((tpm_port + 1)),bindaddr=127.0.0.1" \
    --flags not-need-init,startup-clear >>"$dir/swtpm.log" 2>&1 &
swtpm_pid=$!
export TPM2TOOLS_TCTI="swtpm:host=127.0.0.1,port=$tpm_port"
answering() { tpm2_getcap properties-fixed >/dev/null 2>&1; }
wait_for 10 "swtpm isn't answering on 127.0.0.1:$tpm_port" answering
tpm2_createprimary -C e -g sha256 -G ecc256:ecdsa-sha256:null \
    -a "fixedtpm|fixedparent|sensitivedataorigin|userwithauth|restricted|sign" \
    -c "$dir/ak.ctx" >"$dir/createprimary.log" 2>&1 || fail "tpm2_createprimary: $(tail -n 2 "$dir/createprimary.log")"
tpm2_readpublic -c "$dir/ak.ctx" -o "$dir/ak.pub" -q "$dir/ak.qname" >"$dir/readpublic.log" 2>&1 ||
    fail "tpm2_readpublic: $(tail -n 2 "$dir/readpublic.log")"
tpm2_flushcontext -t >/dev/null 2>&1 || true
python3 -I - "$dir/ak.pub" "$dir/ak.qname" "$key" <<'EOF' || fail "the key tpm2-tools made isn't the one the node reported"
import hashlib, sys
public = open(sys.argv[1], "rb").read()
area = public[2:]  # TPM2B_PUBLIC: its size, then the TPMT_PUBLIC
assert int.from_bytes(public[:2], "big") == len(area), "TPM2B_PUBLIC's size"
# The unique field ends the area: x and y, 32 bytes each, after their sizes.
x, y = area[-66:-34], area[-32:]
assert area[-68:-66] == b"\x00\x20" and area[-34:-32] == b"\x00\x20", "a P-256 point"
point = (x + y).hex()
assert point == sys.argv[3], f"tpm2-tools made {point}"
name = b"\x00\x0b" + hashlib.sha256(area).digest()
qualified = b"\x00\x0b" + hashlib.sha256((0x4000000B).to_bytes(4, "big") + name).digest()
assert open(sys.argv[2], "rb").read() == qualified, "the qualified name"
EOF
kill -TERM "$swtpm_pid" 2>/dev/null || true
wait "$swtpm_pid" 2>/dev/null || true
swtpm_pid=
unset TPM2TOOLS_TCTI
say "   tpm2_createprimary under the endorsement hierarchy gives the same key, and its qualified name is the one the gateway checks"

say "7. no TPM: the loader says so, and the gateway refuses the start"
start_node no
start_gateway 7 --attest-key "$dir/ak.hex" --attest-pcr7 "$pcr7" --attest-require
await_verdict "refused: not quoted: the loader found no TPM" 300
com1 | grep -q "^No TPM 2.0 through the firmware: the kernel isn't measured" ||
    fail "COM1 doesn't say the loader found no TPM"
withholds 7 30
stop_gateway
say "   the loader found no TPM; refused, every lease withheld"
say "PASS"
