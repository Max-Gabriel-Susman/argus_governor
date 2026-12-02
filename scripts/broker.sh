#!/usr/bin/env bash
# Runs the Sparkplug uplink's MQTT broker as your own process, in the
# foreground, with the repository's config (scada/mosquitto/mosquitto.conf):
#
#     scripts/broker.sh CERTS [PORT]
#
# CERTS is a directory made by scripts/make-certs.sh. PORT defaults to 8883.
# The filled-in config goes in CERTS/mosquitto.conf, and a copy of the access
# list (scada/mosquitto/acl) in CERTS/acl. Stop it with Ctrl-C.
# CERTS's path can't hold '&', '|', '\' or a newline (a space is fine).
#
# Run as root (as in CI's container), mosquitto runs as the owner of CERTS,
# who can read the broker's key, rather than switching to its own mosquitto
# user, who can't. Run as anyone else, it runs as you.

set -euo pipefail

if [[ $# -lt 1 || $# -gt 2 || "$1" == -h || "$1" == --help ]]; then
    echo "usage: scripts/broker.sh CERTS [PORT]" >&2
    exit 2
fi
if [[ ! -d "$1" ]]; then
    echo "broker: $1 isn't a directory; make one with scripts/make-certs.sh $1" >&2
    exit 2
fi
# Resolved with a marker after it, so that a newline ending the path isn't
# dropped by the command substitution, and is refused below.
certs=$(cd "$1" && pwd -P && echo .)
certs=${certs%$'\n.'}
# The path goes into the config through sed, where '&' stands for the matched
# text, '|' ends the expression and '\' escapes, and the config is read a line
# at a time. Spaces are fine: mosquitto reads a file's path to the line's end.
if [[ "$certs" == *[\&\|\\$'\n']* ]]; then
    echo "broker: $certs holds '&', '|', '\' or a newline, which the config can't carry; make the certificates in another directory" >&2
    exit 2
fi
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
# A set from before make-certs.sh deleted the authority's key: the broker
# would be able to read it, and with it sign a certificate for any name.
if [[ -e "$certs/ca.key" ]]; then
    echo "broker: $certs holds the authority's key, ca.key, which the broker could read; make a fresh set with scripts/make-certs.sh, which keeps it out" >&2
    exit 2
fi
mosquitto=$(command -v mosquitto || echo /usr/sbin/mosquitto)
if [[ ! -x "$mosquitto" ]]; then
    echo "broker: needs mosquitto: sudo apt install mosquitto, then sudo systemctl disable --now mosquitto" >&2
    exit 2
fi

# The user mosquitto runs as if it's started as root: the owner of the
# certificates, since make-certs.sh leaves the keys readable by their owner
# alone. Started by anyone else, mosquitto ignores the setting.
owner=$(stat -c %U "$certs")
if [[ ! "$owner" =~ ^[A-Za-z0-9._][A-Za-z0-9._-]*$ || "$owner" == UNKNOWN ]]; then
    echo "broker: $certs belongs to a user without a name ($(stat -c %u "$certs")); mosquitto couldn't run as them" >&2
    exit 2
fi

conf="$(dirname "$0")/../scada/mosquitto"
sed -e "s|@PORT@|$((10#$port))|g" -e "s|@CERTS@|$certs|g" -e "s|@USER@|$owner|g" \
    "$conf/mosquitto.conf" >"$certs/mosquitto.conf"
# The access list goes beside it, where the config names it, owned by the
# user mosquitto runs as and their group, and readable by them alone, as
# mosquitto wants (it warns otherwise).
install -m 600 "$conf/acl" "$certs/acl"
if ((EUID == 0)); then
    chown "$owner:" "$certs/acl"
fi
exec "$mosquitto" -c "$certs/mosquitto.conf"
