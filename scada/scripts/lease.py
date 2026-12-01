# Ignition project library script: governor.lease
#
# The lease timer: Ignition, as the primary host, leases the site its held
# setpoints the way the stand-in host does (sim/upstream/src/main.rs). Each
# lease quotes the boot nonce from the site's latest NBIRTH and a sequence
# above the last one the site accepted, and lasts DURATION_MS. It's renewed
# every third of the duration, so one lost renewal doesn't let it lapse, and
# a change to the held setpoints (governor.steps) sends a fresh one at once.
# Nothing is sent while the site isn't online, or if the held setpoints are
# outside the ranges and the rating. Whatever stops the timer, the last lease
# runs out on its own and the site's output ramps to 0 W and 0 var: that's
# the site's fail-safe behavior, not something this script does.
#
# next_lease is plain Python, checked outside Ignition by test_scripts.py. tick
# reads and writes Ignition's tags, and runs from a gateway timer event
# script every 500 ms (docs/ignition.md).

try:
    stepping = governor.stepping  # noqa: F821, Ignition's project library
except NameError:
    import stepping

# The primary host's issuer ID, the only one a site takes leases from.
ISSUER = 1
# Each lease's duration, as the stand-in host's default.
DURATION_MS = 6000
# Lease sequence numbers are UInt32 on the wire.
LAST_SEQUENCE = 0xFFFFFFFF


def next_lease(now_ms, site, held, sent):
    """The lease due now, if any.

    now_ms is a monotonic clock in milliseconds. site is None while the site
    isn't online, and (boot nonce, last lease sequence or None) from its
    NBIRTH otherwise. held is (setpoint_w, setpoint_var, changes), where
    changes counts every change to the held setpoints. sent is None, or
    (boot nonce, sequence, at_ms, changes) for the last lease sent.

    Returns (lease, sent): the lease's six metrics by name, or None if none
    is due, and the record of the last lease sent, to pass in next time."""
    if site is None:
        return None, sent
    boot_nonce, last_accepted = site
    setpoint_w, setpoint_var, changes = held
    if stepping.check_held(setpoint_w, setpoint_var) is not None:
        return None, sent
    if sent is not None and sent[0] == boot_nonce:
        elapsed_ms = now_ms - sent[2]
        due = changes != sent[3] or elapsed_ms >= DURATION_MS // 3 or elapsed_ms < 0
        if not due:
            return None, sent
        sequence = sent[1] + 1
    else:
        # A new run of the site: its leases start over.
        sequence = 1
    if last_accepted is not None:
        sequence = max(sequence, last_accepted + 1)
    if sequence > LAST_SEQUENCE:
        # Out of sequence numbers for this run: the lease lapses, and the
        # site's next restart starts them over.
        return None, sent
    lease = {
        "Lease/issuer": ISSUER,
        "Lease/boot_nonce": boot_nonce,
        "Lease/sequence": sequence,
        "Lease/setpoint_w": setpoint_w,
        "Lease/setpoint_var": setpoint_var,
        "Lease/duration_ms": DURATION_MS,
    }
    return lease, (boot_nonce, sequence, now_ms, changes)


# Everything below runs only inside Ignition.

HELD = "[default]Governor/Held"
# The site's edge node, as MQTT Engine shows it: the group and edge node IDs
# the gateway's Sparkplug uplink uses.
SITE_NODE = "[MQTT Engine]Edge Nodes/bench/bench-1"
# The tag MQTT Engine keeps for whether the edge node is online. Check the
# name in the Designer's tag browser (docs/ignition.md).
SITE_ONLINE = SITE_NODE + "/Node Info/Online"
LEASE_ORDER = (
    "Lease/issuer",
    "Lease/boot_nonce",
    "Lease/sequence",
    "Lease/setpoint_w",
    "Lease/setpoint_var",
    "Lease/duration_ms",
)

_sent = None


def _logger():
    return system.util.getLogger("governor.lease")  # noqa: F821


def _site(online, boot_nonce, last_accepted):
    if not (online.quality.isGood() and online.value and boot_nonce.quality.isGood()):
        return None
    last = None
    if last_accepted.quality.isGood() and last_accepted.value is not None:
        last = int(last_accepted.value)
    # The gateway draws its boot nonce below 2^53 (BootNonce::from_random in
    # crates/core/src/lease.rs), so MQTT Engine's signed 64-bit tag holds it
    # unchanged and int() gives back exactly the nonce the site sent, never
    # a negative one.
    return int(boot_nonce.value), last


def tick():
    """From the gateway timer event script."""
    global _sent
    from java.lang import System

    values = system.tag.readBlocking(  # noqa: F821
        [
            SITE_ONLINE,
            SITE_NODE + "/Site/boot_nonce",
            SITE_NODE + "/Site/last_lease_sequence",
            HELD + "/setpoint_w",
            HELD + "/setpoint_var",
            HELD + "/changes",
        ]
    )
    if not all(v.quality.isGood() for v in values[3:]):
        _logger().warn("the held setpoints can't be read; no lease")
        return
    site = _site(values[0], values[1], values[2])
    held = (int(values[3].value), int(values[4].value), int(values[5].value))
    now_ms = System.nanoTime() // 1000000
    lease, sent = next_lease(now_ms, site, held, _sent)
    if lease is None:
        return
    # All six in one write, so MQTT Engine can send them as one NCMD: the
    # site applies a lease only when all six arrive together, and refuses
    # part of one. Whether Engine does send one NCMD for this write is the
    # first thing to check on the bench (docs/ignition.md).
    paths = [SITE_NODE + "/" + name for name in LEASE_ORDER]
    results = system.tag.writeBlocking(paths, [lease[name] for name in LEASE_ORDER])  # noqa: F821
    if not all(r.isGood() for r in results):
        _logger().warn("lease %d not sent: %s" % (lease["Lease/sequence"], list(results)))
        return
    _sent = sent
    _logger().debug(
        "lease %d: %d W, %d var"
        % (lease["Lease/sequence"], lease["Lease/setpoint_w"], lease["Lease/setpoint_var"])
    )
