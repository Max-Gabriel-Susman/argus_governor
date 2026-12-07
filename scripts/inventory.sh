#!/usr/bin/env bash
# Prints the hardware inventory from a serial console log: the lines from
# "inventory:" up to the loader's "Handing over to the kernel", or, in logs
# from before the kernel split, "Hello from an Embassy task", without the
# carriage returns and terminal escape sequences that the firmware's console
# adds.
#
#     scripts/inventory.sh console.log
#
# The log can come from picocom's --logfile on the box's COM1, or from a QEMU
# run, so the box's inventory and QEMU's can be compared with diff.
set -euo pipefail

if [[ $# -ne 1 ]]; then
    echo "usage: scripts/inventory.sh <console log>" >&2
    exit 2
fi

# Drop the escape sequences: control sequences (ESC [, parameters, a final
# byte), character set choices (ESC ( or ESC ), one more byte), the two-byte
# ones; then the carriage returns.
LC_ALL=C sed -E \
    -e $'s/\x1b\\[[0-9;?]*[ -/]*[@-~]//g' \
    -e $'s/\x1b[()][0-9A-Za-z]//g' \
    -e $'s/\x1b[=>78DEHM]//g' \
    -e 's/\r//g' "$1" |
    awk '
        /^inventory:$/ { on = 1 }
        on && /^(Handing over to the kernel|Hello from an Embassy task)/ { exit }
        on { print; found = 1 }
        END {
            if (!found) {
                print "inventory.sh: no inventory in this log" > "/dev/stderr"
                exit 1
            }
        }
    '
