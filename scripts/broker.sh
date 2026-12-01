#!/usr/bin/env bash
# Runs the Sparkplug uplink's MQTT broker as your own process, in the
# foreground, with the repository's config (scada/mosquitto/mosquitto.conf):
#
#     scripts/broker.sh CERTS [PORT]
#
# CERTS is a directory made by scripts/make-certs.sh. PORT defaults to 8883.
# The filled-in config goes in CERTS/mosquitto.conf. Stop it with Ctrl-C.

set -euo pipefail

if [[ $# -lt 1 || $# -gt 2 || "$1" == -h || "$1" == --help ]]; then
    echo "usage: scripts/broker.sh CERTS [PORT]" >&2
    exit 2
fi
if [[ ! -d "$1" ]]; then
    echo "broker: $1 isn't a directory; make one with scripts/make-certs.sh $1" >&2
    exit 2
fi
certs=$(cd "$1" && pwd -P)
port=${2:-8883}
if [[ ! "$port" =~ ^[0-9]{1,5}$ ]] || ((10#$port < 1 || 10#$port > 65535)); then
    echo "broker: $port isn't a port" >&2
    exit 2
fi
for file in ca.crt broker.crt broker.key; do
    if [[ ! -f "$certs/$file" ]]; then
        echo "broker: no $file in $certs; make it with scripts/make-certs.sh $certs" >&2
        exit 2
    fi
done
mosquitto=$(command -v mosquitto || echo /usr/sbin/mosquitto)
if [[ ! -x "$mosquitto" ]]; then
    echo "broker: needs mosquitto: sudo apt install mosquitto, then sudo systemctl disable --now mosquitto" >&2
    exit 2
fi

template="$(dirname "$0")/../scada/mosquitto/mosquitto.conf"
sed -e "s|@PORT@|$((10#$port))|g" -e "s|@CERTS@|$certs|g" "$template" >"$certs/mosquitto.conf"
exec "$mosquitto" -c "$certs/mosquitto.conf"
