#!/usr/bin/env bash
# Checks the site's TPM-held key (deploy/tpm-site-key.sh) against swtpm, a
# software TPM 2.0, so nothing touches a real TPM:
#
#     scripts/tpm-check.sh
#
#   1. The key is made under the default selection (sha256:0,7) and is ECC
#      P-256, as is the storage key above it: nothing asks the TPM for RSA.
#   2. Something it signs verifies with openssl against its public key.
#   3. The updater's TLS handshakes are signed by it: a certificate for its
#      public key (scripts/make-certs.sh NAME=FILE), the update server
#      asking for a client certificate, and the updater given
#      --key-command, fetching the metadata.
#   4. Once PCR 7 changes (extended, as enrolling Secure Boot keys would
#      change it), the TPM refuses to sign, the updater's handshakes fail,
#      and the server serves it nothing more.
#   5. The script leaves no object loaded in the TPM.
#
# Without swtpm or tpm2-tools it says SKIP and exits 0, unless
# TPM_CHECK_STRICT is 1, as in CI, which fails. Its files go in
# target/tpm-check; the certificates and the fleet's keys go in a temporary
# directory outside the repository. TPM_CHECK_PORT is swtpm's port (default
# 2421, its control port the next one) and TPM_CHECK_SERVER_PORT the update
# server's (default 18893).

set -euo pipefail
cd "$(dirname "$0")/.."

target="${CARGO_TARGET_DIR:-target}"
bin=$(realpath -m "$target/debug")
dir=$(realpath -m "$target/tpm-check")
tpm_port="${TPM_CHECK_PORT:-2421}"
port="${TPM_CHECK_SERVER_PORT:-18893}"

say() {
    printf 'tpm-check: %s\n' "$*"
}

fail() {
    printf 'tpm-check: FAIL: %s\n' "$*" >&2
    printf 'tpm-check: the logs are in %s\n' "$dir" >&2
    exit 1
}

for tool in swtpm tpm2_createprimary openssl; do
    if ! command -v "$tool" >/dev/null; then
        if [[ "${TPM_CHECK_STRICT:-0}" == 1 ]]; then
            fail "no $tool here: sudo apt install swtpm swtpm-tools tpm2-tools openssl"
        fi
        say "SKIP: no $tool here (sudo apt install swtpm swtpm-tools tpm2-tools openssl)"
        exit 0
    fi
done

secrets=
swtpm_pid=
server_pid=
updater_pid=
cleanup() {
    for pid in $updater_pid $server_pid $swtpm_pid; do
        kill -KILL "$pid" 2>/dev/null || true
        wait "$pid" 2>/dev/null || true
    done
    if [[ -n "$secrets" ]]; then
        rm -rf "$secrets"
    fi
}
trap cleanup EXIT
trap 'exit 130' INT TERM

# Waits up to $3 seconds for a line of file $1, past its first $4 lines,
# matching the extended regular expression $2.
await() {
    local file=$1 pattern=$2 seconds=$3 after=$4
    local deadline=$((SECONDS + seconds))
    until tail -n "+$((after + 1))" "$file" 2>/dev/null | grep -E -q "$pattern"; do
        if ((SECONDS >= deadline)); then
            tail -n 5 "$file" 2>/dev/null | sed 's/^/    /' >&2
            fail "nothing like /$pattern/ in $(basename "$file") within $seconds s"
        fi
        sleep 0.2
    done
}

mark() {
    if [[ -f "$1" ]]; then
        wc -l <"$1"
    else
        echo 0
    fi
}

say "building"
for package in governor_updater governor_fleet; do
    cargo build --quiet -p "$package"
done
rm -rf "$dir"
mkdir -p "$dir/swtpm"
secrets=$(mktemp -d)

swtpm socket --tpm2 --tpmstate "dir=$dir/swtpm" \
    --server "type=tcp,port=$tpm_port,bindaddr=127.0.0.1" \
    --ctrl "type=tcp,port=$((tpm_port + 1)),bindaddr=127.0.0.1" \
    --flags not-need-init,startup-clear >"$dir/swtpm.log" 2>&1 &
swtpm_pid=$!
export TPM2TOOLS_TCTI="swtpm:host=127.0.0.1,port=$tpm_port"
for _ in $(seq 50); do
    tpm2_getcap properties-fixed >/dev/null 2>&1 && break
    kill -0 "$swtpm_pid" 2>/dev/null || fail "swtpm stopped: $(tail -n 2 "$dir/swtpm.log")"
    sleep 0.1
done
tpm2_getcap properties-fixed >/dev/null 2>&1 || fail "swtpm isn't answering on 127.0.0.1:$tpm_port"

# 1. The key, and what kind it is.
key="$dir/key"
deploy/tpm-site-key.sh create "$key" >"$dir/create.log" 2>&1 || fail "making the key failed: $(cat "$dir/create.log")"
[[ "$(cat "$key/pcrs")" == sha256:0,7 ]] || fail "the key isn't bound to sha256:0,7: $(cat "$key/pcrs")"
openssl pkey -pubin -in "$key/key.pem" -text -noout >"$dir/public.txt"
grep -q "ASN1 OID: prime256v1" "$dir/public.txt" || fail "the key isn't ECC P-256: $(head -n 3 "$dir/public.txt")"
tpm2_print -t TPM2B_PUBLIC "$key/key.pub" >"$dir/key.pub.txt"
grep -Eq "^ *value: (ecc|TPM2_ALG_ECC)" "$dir/key.pub.txt" || grep -q "type:" "$dir/key.pub.txt" ||
    fail "tpm2_print couldn't read the key's public area"
grep -qi "rsa" "$dir/key.pub.txt" && fail "the key's public area mentions RSA: $(grep -i rsa "$dir/key.pub.txt")"
grep -q "userwithauth" "$dir/key.pub.txt" && fail "the key can be used with a password, around its PCR policy"
grep -q "sign" "$dir/key.pub.txt" || fail "the key isn't a signing key"
grep -v '^[[:space:]]*#' deploy/tpm-site-key.sh | grep -qi rsa && fail "deploy/tpm-site-key.sh names RSA outside its comments"
say "1: PASS: an ECC P-256 signing key, usable only under its PCR policy (sha256:0,7)"

# 2. A signature openssl accepts.
printf 'governor update drill\n' >"$dir/message"
deploy/tpm-site-key.sh sign "$key" <"$dir/message" >"$dir/signature" || fail "the TPM didn't sign"
openssl dgst -sha256 -verify "$key/key.pem" -signature "$dir/signature" "$dir/message" >/dev/null ||
    fail "openssl doesn't accept the TPM's signature"
say "2: PASS: openssl verifies what the TPM signed"

# 3. The updater's handshakes, signed by the TPM.
scripts/make-certs.sh "$secrets/certs" "tpm-site=$key/key.pem" >"$dir/certs.log" 2>&1 ||
    fail "scripts/make-certs.sh couldn't make the certificates: $(tail -n 2 "$dir/certs.log")"
"$bin/governor_fleet" keys "$secrets/keys" >/dev/null
"$bin/governor_fleet" init --repo "$dir/repo" --keys "$secrets/keys" --manifest fleet/rollout.json >/dev/null
"$bin/governor_fleet" serve --repo "$dir/repo" --listen "127.0.0.1:$port" \
    --cert "$secrets/certs/broker.crt" --key "$secrets/certs/broker.key" \
    --client-ca "$secrets/certs/ca.crt" --no-refresh >"$dir/server.log" 2>&1 &
server_pid=$!
await "$dir/server.log" "serving" 10 0
mkdir -p "$dir/slots"
"$bin/governor_updater" --server "https://127.0.0.1:$port" --ca "$secrets/certs/ca.crt" \
    --cert "$secrets/certs/tpm-site.crt" --key-command "$(pwd)/deploy/tpm-site-key.sh sign $key" \
    --site tpm-site --root "$dir/repo/metadata/1.root.json" --state "$dir/state" \
    --slots "$dir/slots" --health "$dir/health.json" --poll 1 \
    --run /bin/true >"$dir/updater.log" 2>&1 &
updater_pid=$!
await "$dir/server.log" "GET.*path=/metadata/timestamp\.json.*status=200" 20 0
grep -q "metadata refused" "$dir/updater.log" && fail "the updater refused the metadata: $(grep -m1 "metadata refused" "$dir/updater.log")"
say "3: PASS: the update server took the updater's TPM-signed handshake and served it the metadata"

# 4. A changed PCR 7: no signature, no handshake, nothing served. swtpm
# has no resource manager, so two programs using it at once can flush each
# other's objects (the kernel's /dev/tpmrm0 keeps them apart on a real
# host): the updater is stopped before the script signs on its own.
tpm2_pcrextend "7:sha256=$(printf '%064d' 1)"
updater_before=$(mark "$dir/updater.log")
await "$dir/updater.log" "metadata refused: .*(TLS|handshake|didn't sign)" 20 "$updater_before"
served=$(grep -c "status=200" "$dir/server.log")
sleep 3
(($(grep -c "status=200" "$dir/server.log") == served)) ||
    fail "the server kept serving the updater after PCR 7 changed: $(grep "status=200" "$dir/server.log" | tail -n 1)"
grep -q "refused to sign" "$dir/updater.log" || fail "the updater's log doesn't say the TPM refused to sign"
kill -TERM "$updater_pid" 2>/dev/null || true
wait "$updater_pid" 2>/dev/null || true
updater_pid=
tpm2_flushcontext -t >/dev/null 2>&1 || true
tpm2_flushcontext -l >/dev/null 2>&1 || true
tpm2_flushcontext -s >/dev/null 2>&1 || true
if deploy/tpm-site-key.sh sign "$key" <"$dir/message" >/dev/null 2>"$dir/refused.log"; then
    fail "the TPM still signs after PCR 7 changed"
fi
grep -q "refused to sign" "$dir/refused.log" || fail "the refusal didn't say why: $(cat "$dir/refused.log")"
say "4: PASS: with PCR 7 changed, the TPM refused to sign and the server served nothing more"

# 5. Nothing left behind in the TPM by the refused signature just above, or
# by one more.
printf 'x' | deploy/tpm-site-key.sh sign "$key" >/dev/null 2>&1 || true
left=$(tpm2_getcap handles-transient)
[[ -z "$left" ]] || fail "objects left loaded in the TPM after a refused signature: $left"
left=$(tpm2_getcap handles-loaded-session)
[[ -z "$left" ]] || fail "sessions left loaded in the TPM: $left"
say "5: PASS: the script leaves nothing loaded in the TPM"

say "PASS"
