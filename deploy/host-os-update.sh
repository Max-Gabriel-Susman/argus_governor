#!/usr/bin/env bash
# The updater's --host-os-command: given a host OS bundle's snapshot time,
# starts governor-apt-snapshot@STAMP.service and waits for it, exiting with
# its result. A unit of its own runs apt, with the network apt needs, so the
# updater's unit can keep its own network closed.
#
#     deploy/host-os-update.sh 20261201T000000Z

set -euo pipefail

(($# == 1)) && [[ "$1" =~ ^[0-9]{8}T[0-9]{6}Z$ ]] || {
    echo "usage: deploy/host-os-update.sh STAMP (such as 20261201T000000Z)" >&2
    exit 2
}
exec systemctl start "governor-apt-snapshot@$1.service"
