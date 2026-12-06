#!/usr/bin/env bash
# Moves the host to one dated snapshot of the Ubuntu archive:
#
#     deploy/apt-snapshot.sh STAMP          as root, from governor-apt-snapshot@.service
#     deploy/apt-snapshot.sh --print STAMP  prints the sources file and changes nothing
#
# STAMP is the snapshot's time as snapshot.ubuntu.com names it, such as
# 20261201T000000Z: the same 16 characters a host OS bundle's snapshot.txt
# holds. The script writes /etc/apt/sources.list.d/ubuntu-snapshot.sources
# from deploy/apt/ubuntu-snapshot.sources.in, refreshes the package lists and
# upgrades to what that date had, keeping every configuration file as it is.
# If the lists can't be refreshed, the sources go back to the date before, so
# a bad date leaves apt as it was.
#
# It upgrades with --with-new-pkgs, which installs new dependencies (a new
# kernel's packages) and never removes a package. It doesn't reboot: when an
# upgrade needs one, it says so and leaves it.
#
# The host's other sources must be gone, so apt sees only the snapshot: on
# Ubuntu 22.04, /etc/apt/sources.list with no deb lines left. The script
# refuses to run otherwise. apt still checks the archive's own signatures.
# The archive's Release files carry no Valid-Until, so apt doesn't judge
# their age: freshness comes from the update server's signed timestamp,
# which the updater checks before it starts this.

set -euo pipefail

here=$(cd "$(dirname "$0")" && pwd)
template="$here/apt/ubuntu-snapshot.sources.in"
sources=/etc/apt/sources.list.d/ubuntu-snapshot.sources
stamp_file=/etc/governor/apt-snapshot

usage() {
    echo "usage: deploy/apt-snapshot.sh [--print] STAMP (such as 20261201T000000Z)" >&2
    exit 2
}

print=false
if [[ "${1:-}" == --print ]]; then
    print=true
    shift
fi
(($# == 1)) || usage
stamp=$1
[[ "$stamp" =~ ^[0-9]{8}T[0-9]{6}Z$ ]] || {
    echo "apt-snapshot: $stamp isn't a snapshot time like 20261201T000000Z" >&2
    exit 2
}

render() {
    echo "# Written by deploy/apt-snapshot.sh: the Ubuntu archive as it was at $stamp."
    sed -e '/^#/d' -e "s/@STAMP@/$stamp/g" "$template"
}

if [[ "$print" == true ]]; then
    render
    exit 0
fi

[[ $(id -u) == 0 ]] || {
    echo "apt-snapshot: run as root" >&2
    exit 1
}
if [[ -f /etc/apt/sources.list ]] && grep -Eq '^[[:space:]]*deb(-src)?[[:space:]]' /etc/apt/sources.list; then
    echo "apt-snapshot: /etc/apt/sources.list still has deb lines; comment them out so apt sees only the snapshot" >&2
    exit 1
fi

previous=
if [[ -f "$sources" ]]; then
    previous=$(cat "$sources")
fi
render >"$sources.next"
mv "$sources.next" "$sources"

export DEBIAN_FRONTEND=noninteractive
if ! apt-get update; then
    echo "apt-snapshot: the package lists for $stamp couldn't be refreshed; going back to the sources before" >&2
    if [[ -n "$previous" ]]; then
        printf '%s\n' "$previous" >"$sources"
    else
        rm -f "$sources"
    fi
    apt-get update || true
    exit 1
fi
apt-get -y -o Dpkg::Options::=--force-confold -o Dpkg::Options::=--force-confdef \
    upgrade --with-new-pkgs
mkdir -p "$(dirname "$stamp_file")"
echo "$stamp" >"$stamp_file"
echo "apt-snapshot: the host is on the archive as it was at $stamp"
if [[ -f /var/run/reboot-required ]]; then
    echo "apt-snapshot: the upgrade needs a reboot, which this script leaves for the site's maintenance window"
fi
