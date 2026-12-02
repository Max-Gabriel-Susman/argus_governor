#!/usr/bin/env bash
# Makes a local certificate authority and the certificates the Sparkplug
# uplink needs, in a directory of your choosing:
#
#     scripts/make-certs.sh DIR [CLIENT...]
#
# DIR gets:
#   ca.crt                  the authority, which the broker and every client trust
#   broker.crt, broker.key  the broker's, for 127.0.0.1 and localhost
#   CLIENT.crt, CLIENT.key  one per client, its name as the common name, which
#                           the broker takes as the client's user name
#
# The clients default to bench-1 (the gateway's default site) and host (the
# stand-in host). Keys are EC P-256, readable only by you, and everything is
# valid for 30 days. DIR must not be inside the repository, so no key is ever
# committed, and it must not hold an authority already: make a fresh
# directory for each set.
#
# The authority's key never goes in DIR, which the broker reads and compose
# mounts: it's made in a directory of its own, signs the certificates, and
# is deleted. Nothing more can be signed for the set, so a new client means
# a new set, made with every client named.

set -euo pipefail

usage() {
    echo "usage: scripts/make-certs.sh DIR [CLIENT...]" >&2
    exit 2
}

case "${1:-}" in
    "" | -h | --help) usage ;;
esac
dir=$1
shift
clients=("$@")
if ((${#clients[@]} == 0)); then
    clients=(bench-1 host)
fi

command -v openssl >/dev/null || {
    echo "make-certs: needs openssl: sudo apt install openssl" >&2
    exit 2
}

# Checked before anything is made, so a refused directory isn't left behind.
repo=$(cd "$(dirname "$0")/.." && pwd -P)
dir=$(realpath -m "$dir")
if [[ "$dir/" == "$repo/"* ]]; then
    echo "make-certs: $dir is inside the repository; keys never go there" >&2
    exit 2
fi
if [[ -e "$dir/ca.crt" ]]; then
    echo "make-certs: $dir already holds an authority; use a fresh directory" >&2
    exit 2
fi
for client in "${clients[@]}"; do
    if [[ ! "$client" =~ ^[A-Za-z0-9._-]+$ || "$client" == broker || "$client" == ca ]]; then
        echo "make-certs: $client can't be a client's name (letters, digits, '.', '_' and '-' only, and not broker or ca)" >&2
        exit 2
    fi
done
mkdir -p "$dir"

days=30
umask 077
authority=$(mktemp -d)
trap 'rm -rf "$authority"' EXIT

# A key, and a certificate for it signed by the authority. $1 is the file
# name, $2 the subject, $3 the extensions.
issue() {
    local name=$1 subject=$2 extensions=$3
    openssl req -new -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes \
        -keyout "$dir/$name.key" -subj "$subject" -out "$dir/$name.csr" 2>/dev/null
    printf '%s\n' "$extensions" >"$dir/$name.ext"
    openssl x509 -req -in "$dir/$name.csr" -CA "$dir/ca.crt" -CAkey "$authority/ca.key" \
        -CAcreateserial -days "$days" -sha256 -extfile "$dir/$name.ext" \
        -out "$dir/$name.crt" 2>/dev/null
    rm -f "$dir/$name.csr" "$dir/$name.ext"
}

openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes \
    -keyout "$authority/ca.key" -subj "/CN=argus_governor bench CA" -days "$days" -sha256 \
    -addext "basicConstraints=critical,CA:TRUE" \
    -addext "keyUsage=critical,keyCertSign,cRLSign" \
    -out "$dir/ca.crt" 2>/dev/null

issue broker "/CN=broker" "basicConstraints=critical,CA:FALSE
keyUsage=critical,digitalSignature
extendedKeyUsage=serverAuth
subjectAltName=IP:127.0.0.1,DNS:localhost"

for client in "${clients[@]}"; do
    issue "$client" "/CN=$client" "basicConstraints=critical,CA:FALSE
keyUsage=critical,digitalSignature
extendedKeyUsage=clientAuth"
done
rm -f "$dir/ca.srl"
# The certificates are public; only the keys stay private.
chmod 644 "$dir"/*.crt

echo "make-certs: an authority (its key deleted once it had signed), the broker and ${clients[*]} in $dir"
