#!/usr/bin/env bash
# Sets up the bench's netboot server on one dedicated USB Ethernet adapter
# (docs/netboot.md):
#
#     deploy/netboot/netboot.sh print <adapter>          the files it would install
#     deploy/netboot/netboot.sh check <adapter>          whether the adapter is safe to serve on
#     sudo deploy/netboot/netboot.sh install <adapter>   install them and start the server
#     sudo deploy/netboot/netboot.sh remove <adapter>    stop it and take them away again
#
# install writes:
#   /etc/governor/netboot-<adapter>.conf             dnsmasq.conf for that adapter
#   /etc/NetworkManager/conf.d/governor-netboot-<adapter>.conf
#                                                    NetworkManager leaves it alone
#   /usr/local/lib/governor/netboot.sh               this script, for the unit's check
#   /etc/systemd/system/governor-netboot@.service    the unit
#   /srv/governor/esp                                the TFTP root, owned by you
# and enables governor-netboot@<adapter>.service, which gives the adapter
# 10.99.0.1/24 and runs dnsmasq on it while it is plugged in.
#
# check, which the unit runs before every start, refuses an adapter that
# could put DHCP on a network that isn't the bench's own cable:
#   - the Arty's adapter, enx00e04c685e7e;
#   - one that doesn't exist, or isn't Ethernet (loopback, wireless);
#   - one that carries a default route;
#   - one with any IPv4 address but 10.99.0.1/24, such as one the home LAN
#     handed out;
#   - one NetworkManager manages, when NetworkManager is running.

set -euo pipefail

ARTY_ADAPTER=enx00e04c685e7e
ADDRESS=10.99.0.1/24
TFTP_ROOT=/srv/governor/esp
here=$(cd "$(dirname "$0")" && pwd)

usage() {
    sed -n '4,7p' "$0" | sed 's/^# //' >&2
    exit 2
}

refuse() {
    printf 'netboot: %s\n' "$*" >&2
    exit 1
}

# Linux interface names: at most 15 bytes, no slash or space. Narrower here,
# so the name is safe in paths, sed and unit names.
valid_name() {
    [[ "$1" =~ ^[A-Za-z0-9_.-]{1,15}$ && "$1" != . && "$1" != .. ]]
}

check() {
    local adapter=$1
    valid_name "$adapter" || refuse "$adapter isn't an interface name"
    [[ "$adapter" != "$ARTY_ADAPTER" ]] ||
        refuse "$adapter is the Arty's adapter. Never serve DHCP there: use the dedicated one"
    [[ -e "/sys/class/net/$adapter" ]] || refuse "there is no interface $adapter (ip link lists them)"
    # ARPHRD_ETHER is 1; loopback is 772.
    [[ "$(cat "/sys/class/net/$adapter/type")" == 1 ]] || refuse "$adapter isn't Ethernet"
    [[ ! -e "/sys/class/net/$adapter/wireless" && ! -e "/sys/class/net/$adapter/phy80211" ]] ||
        refuse "$adapter is wireless, which is the home LAN, not the bench's cable"
    local routes
    routes=$( (ip -4 route show default; ip -6 route show default) 2>/dev/null)
    if grep -qE "(^| )dev $adapter( |$)" <<<"$routes"; then
        refuse "$adapter carries a default route, so it is on a real network"
    fi
    local addresses other
    addresses=$(ip -4 -o address show dev "$adapter" | awk '{print $4}')
    other=$(grep -vxF "$ADDRESS" <<<"$addresses" || true)
    [[ -z "$other" ]] ||
        refuse "$adapter has $(tr '\n' ' ' <<<"$other")besides $ADDRESS, so it is on another network"
    if command -v nmcli >/dev/null && nmcli -t general status >/dev/null 2>&1; then
        local state
        state=$(nmcli -t -f DEVICE,STATE device status | awk -F: -v d="$adapter" '$1 == d {print $2}')
        [[ -z "$state" || "$state" == unmanaged ]] ||
            refuse "NetworkManager manages $adapter ($state). Leave it unmanaged: netboot.sh install does"
    fi
    echo "netboot: $adapter can serve the bench: Ethernet, no default route, no other address"
}

conf() {
    sed "s|@INTERFACE@|$1|" "$here/dnsmasq.conf"
}

nm_conf() {
    cat <<EOF
# Written by netboot.sh: the netboot adapter stays out of NetworkManager's
# hands, so it never asks the bench's cable for DHCP, and
# governor-netboot@$1.service gives it $ADDRESS.
[keyfile]
unmanaged-devices=interface-name:$1
EOF
}

print() {
    local adapter=$1
    valid_name "$adapter" || refuse "$adapter isn't an interface name"
    [[ "$adapter" != "$ARTY_ADAPTER" ]] ||
        refuse "$adapter is the Arty's adapter. Never serve DHCP there: use the dedicated one"
    echo "# /etc/governor/netboot-$adapter.conf"
    conf "$adapter"
    echo
    echo "# /etc/NetworkManager/conf.d/governor-netboot-$adapter.conf"
    nm_conf "$adapter"
    echo
    echo "# enabled: governor-netboot@$adapter.service, from $here/governor-netboot@.service"
}

install_files() {
    local adapter=$1
    [[ $EUID == 0 ]] || refuse "install needs root: sudo $0 install $adapter"
    command -v dnsmasq >/dev/null || refuse "no dnsmasq here: sudo apt install dnsmasq-base"
    # NetworkManager takes the last unmanaged-devices= it reads, not the sum,
    # so another file setting it would undo this one, or this one it.
    local others
    others=$(grep -lE '^[[:space:]]*unmanaged-devices[[:space:]]*=' \
        /etc/NetworkManager/NetworkManager.conf /etc/NetworkManager/conf.d/*.conf 2>/dev/null |
        grep -vxF "/etc/NetworkManager/conf.d/governor-netboot-$adapter.conf" || true)
    [[ -z "$others" ]] ||
        refuse "unmanaged-devices= is already set in: $others. Add interface-name:$adapter to that list by hand (separated by ;), then run install again"

    install -d -m 755 /etc/governor /usr/local/lib/governor
    conf "$adapter" >"/etc/governor/netboot-$adapter.conf"
    chmod 644 "/etc/governor/netboot-$adapter.conf"
    dnsmasq --test --conf-file="/etc/governor/netboot-$adapter.conf" ||
        refuse "dnsmasq doesn't accept /etc/governor/netboot-$adapter.conf"
    install -m 755 "$here/netboot.sh" /usr/local/lib/governor/netboot.sh
    install -m 644 "$here/dnsmasq.conf" /usr/local/lib/governor/dnsmasq.conf
    install -m 644 "$here/governor-netboot@.service" /etc/systemd/system/governor-netboot@.service
    owner=${SUDO_USER:-root}
    install -d -m 755 -o "$owner" "$TFTP_ROOT"
    if [[ -d /etc/NetworkManager/conf.d ]]; then
        nm_conf "$adapter" >"/etc/NetworkManager/conf.d/governor-netboot-$adapter.conf"
        chmod 644 "/etc/NetworkManager/conf.d/governor-netboot-$adapter.conf"
        if systemctl is-active --quiet NetworkManager; then
            systemctl reload NetworkManager
            sleep 2
        fi
    fi
    check "$adapter"
    systemctl daemon-reload
    systemctl enable --now "governor-netboot@$adapter.service"
    echo "netboot: serving on $adapter at $ADDRESS. Stage an image with:"
    echo "  cargo xtask netboot --root $TFTP_ROOT"
}

remove_files() {
    local adapter=$1
    [[ $EUID == 0 ]] || refuse "remove needs root: sudo $0 remove $adapter"
    systemctl disable --now "governor-netboot@$adapter.service" || true
    rm -f "/etc/governor/netboot-$adapter.conf" \
        "/etc/NetworkManager/conf.d/governor-netboot-$adapter.conf"
    if systemctl is-active --quiet NetworkManager; then
        systemctl reload NetworkManager
    fi
    echo "netboot: stopped on $adapter. The unit and $TFTP_ROOT stay, for another adapter."
}

[[ $# == 2 ]] || usage
valid_name "$2" || refuse "$2 isn't an interface name"
case "$1" in
    print) print "$2" ;;
    check) check "$2" ;;
    install) install_files "$2" ;;
    remove) remove_files "$2" ;;
    *) usage ;;
esac
