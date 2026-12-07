#!/usr/bin/env bash
# Notices a QEMU that a check left running, sourced by scripts/ci.sh and by
# scripts/qemu-guard-test.sh. A check that starts a guest has to stop it
# before it ends: a guest left behind can hold a port or a disk image a later
# check needs, or take the CPU a later guest under TCG needs to keep to its
# timeouts, so a later check fails for a reason that isn't its own.
#
# qemu_guard_start notes the QEMUs already running, which are someone else's
# (a guest of your own on the workstation, say) and left alone.
# qemu_guard_check NAME fails if any other QEMU is still running, naming the
# check that left it. A QEMU that has exited but not been reaped yet (a
# zombie) isn't running, and doesn't count: in a container whose first
# process never reaps, every QEMU a check stopped stays one.

# The processes whose command is qemu-system-*, one ID a line, zombies left
# out. The kernel's command name is cut to 15 characters, which still holds
# "qemu-system".
qemu_guard_pids() {
    local comm pid name stat state
    for comm in /proc/[0-9]*/comm; do
        name=$(cat "$comm" 2>/dev/null) || continue
        if [[ "$name" != qemu-system* ]]; then
            continue
        fi
        pid=${comm#/proc/}
        pid=${pid%/comm}
        stat=$(cat "/proc/$pid/stat" 2>/dev/null) || continue
        # The state is the field after the command, which is in parentheses
        # and may hold spaces itself.
        state=${stat##*) }
        state=${state%% *}
        if [[ "$state" != Z && "$state" != X ]]; then
            echo "$pid"
        fi
    done
}

qemu_guard_start() {
    qemu_guard_before=" $(qemu_guard_pids | tr '\n' ' ')"
}

# Waits up to QEMU_GUARD_GRACE seconds (default 5) for the QEMUs that weren't
# there at the start to go, since one told to stop may take a moment to
# close its files and exit, then fails if any is left. Prints each one's
# command line, cut to 300 characters.
qemu_guard_check() {
    local name=$1 grace=${QEMU_GUARD_GRACE:-5} pid left waited=0 args
    while :; do
        left=
        for pid in $(qemu_guard_pids); do
            if [[ "$qemu_guard_before" != *" $pid "* ]]; then
                left+=" $pid"
            fi
        done
        if [[ -z "$left" ]]; then
            return 0
        fi
        if ((waited >= grace * 10)); then
            break
        fi
        sleep 0.1
        waited=$((waited + 1))
    done
    echo "ci: \"$name\" left QEMU running (process$left); a check must stop the guests it starts" >&2
    for pid in $left; do
        args=$(tr '\0' ' ' <"/proc/$pid/cmdline" 2>/dev/null) || args="(gone)"
        echo "    $pid: ${args:0:300}" >&2
    done
    return 1
}
