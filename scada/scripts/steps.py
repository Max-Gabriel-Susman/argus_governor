# Ignition project library script: governor.steps
#
# The step handler: every step command reaches the held setpoints through
# here, from the four Perspective buttons and from the decoder adapter's edge
# node (argus-input). Each step goes through governor.stepping, the stand-in
# host's rules copied into Jython, and the lease timer (governor.lease) sends
# the site a fresh lease when the held setpoints change.
#
# Steps from the adapter first pass the host's check from
# crates/sparkplug/src/input.rs (Steps there, the class of the same name
# here): a step is taken only from a born node, only from the run its latest
# NBIRTH announced, and only with a sequence above the last one taken from
# that run. A repeated or older sequence, a step from another run, and a step
# from a node that isn't born change nothing. An NDEATH ends the birth only if
# it carries the birth's bdSeq. A rebirth of the same run keeps the last
# sequence taken, raised to the one the birth declares; a new run starts from
# what its birth declares.
#
# The class and its results are plain Python, checked outside Ignition by
# test_scripts.py. The functions below it call Ignition (system.tag,
# system.util) and are what the buttons and the tag change scripts call:
# docs/ignition.md says which. test_scripts.py checks those too, against a
# stand-in for Ignition's system module.

import threading

try:
    stepping = governor.stepping  # noqa: F821, Ignition's project library
except NameError:
    import stepping

TAKEN = "taken"
NOT_BORN = "not born"
OTHER_RUN = "another run"
NOT_NEW = "not new"


class Steps(object):
    """The host's check on the adapter's steps: births, deaths and steps in,
    whether to take each step out."""

    def __init__(self):
        # None before the first birth; otherwise [run nonce, bdSeq, born,
        # last sequence taken or None].
        self.run = None

    def is_born(self):
        return self.run is not None and self.run[2]

    def birth(self, bd_seq, run_nonce, last_sequence):
        """An NBIRTH with this bdSeq, run nonce and last sequence sent (None
        before the first)."""
        last = last_sequence
        if self.run is not None and self.run[0] == run_nonce:
            last = _later(self.run[3], last_sequence)
        self.run = [run_nonce, bd_seq, True, last]

    def death(self, bd_seq):
        """An NDEATH with this bdSeq. Returns whether it ended the birth."""
        if self.run is not None and self.run[2] and self.run[1] == bd_seq:
            self.run[2] = False
            return True
        return False

    def take(self, run_nonce, sequence):
        """A step from an NDATA: TAKEN if the host should act on it, once,
        and why not otherwise."""
        if not self.is_born():
            return NOT_BORN
        if run_nonce != self.run[0]:
            return OTHER_RUN
        last = self.run[3]
        if last is not None and sequence <= last:
            return NOT_NEW
        self.run[3] = sequence
        return TAKEN


def _later(a, b):
    """The later of two sequences, either of which may be None (none yet)."""
    if a is None:
        return b
    if b is None:
        return a
    return max(a, b)


# Everything below runs only inside Ignition.

# The held setpoints, as memory tags, and the count of changes to them, which
# tells the lease timer to send a fresh lease at once.
HELD = "[default]Governor/Held"
# The decoder adapter's edge node, as MQTT Engine shows it. The group is the
# one the gateway's Sparkplug uplink uses.
INPUT_NODE = "[MQTT Engine]Edge Nodes/bench/argus-input"

_steps = Steps()

# Ignition can run tag change scripts and button actions on more than one
# thread at once. _steps_lock guards _steps, and _held_lock guards each read,
# step and write of the held setpoints, so two steps can't both start from
# the same held setpoints and one of them be lost. A step from the adapter
# holds _steps_lock while it takes _held_lock, so steps are applied in the
# order they're taken. Nothing takes the two the other way round, so they
# can't deadlock. Both are made here, once, when the module loads.
_steps_lock = threading.Lock()
_held_lock = threading.Lock()


def _logger():
    return system.util.getLogger("governor.steps")  # noqa: F821


def apply_step(command, source):
    """Steps the held setpoints by command, from source (for the log).
    Returns what the stand-in host's command port would answer: the new
    held setpoints, or why the command was refused. If the write fails, it
    says so instead, since the held setpoints may then be partly changed."""
    if command not in stepping.COMMANDS:
        _logger().warn("%s: no such command %r" % (source, command))
        return "refused: no such command"
    paths = [HELD + "/setpoint_w", HELD + "/setpoint_var", HELD + "/changes"]
    with _held_lock:
        values = system.tag.readBlocking(paths)  # noqa: F821
        if not all(v.quality.isGood() for v in values):
            _logger().warn("%s: %s refused, the held setpoints can't be read" % (source, command))
            return "refused: the held setpoints can't be read"
        setpoint_w = int(values[0].value)
        setpoint_var = int(values[1].value)
        changes = int(values[2].value)
        wrong = stepping.check_held(setpoint_w, setpoint_var)
        if wrong is not None:
            _logger().warn("%s: %s refused, %s" % (source, command, wrong))
            return "refused: " + wrong
        next_w, next_var, refused = stepping.step(setpoint_w, setpoint_var, command)
        if refused is not None:
            _logger().info("%s: %s refused, %s" % (source, command, refused))
            return "refused: %s; held %d W, %d var" % (refused, setpoint_w, setpoint_var)
        results = system.tag.writeBlocking(paths, [next_w, next_var, changes + 1])  # noqa: F821
        if not all(r.isGood() for r in results):
            # Some of the three may have been written. Held setpoints the
            # step left outside the rating fail check_held, so the lease
            # timer sends nothing and the last lease runs out.
            _logger().warn(
                "%s: %s failed, the held setpoints weren't all written: %s"
                % (source, command, list(results))
            )
            return "failed: the held setpoints weren't all written; check them"
    _logger().info("%s: %s, held %d W, %d var" % (source, command, next_w, next_var))
    return "held %d W, %d var" % (next_w, next_var)


def on_button(command):
    """A Perspective step button."""
    return apply_step(command, "button")


def on_input_birth():
    """The adapter's NBIRTH, read from its tags.

    MQTT Engine updates each tag as its message arrives, and this script
    reads them afterwards, so an NDATA that came just after the NBIRTH may
    already have moved Input/sequence on. Reading the tags can't tell the
    birth's value from that one, so the gap can't be closed from here. Within
    a run the sequence only rises, though, so once the birth's own value is
    in the tag, the value read is that or a later one: the steps that came in the gap are skipped as already
    taken, and none is ever taken twice. A step that arrives late is worse
    than one that never arrives. Holding _steps_lock from the read to the
    birth at least keeps a step from being taken in between."""
    with _steps_lock:
        values = system.tag.readBlocking(  # noqa: F821
            [INPUT_NODE + "/bdSeq", INPUT_NODE + "/Input/run_nonce", INPUT_NODE + "/Input/sequence"]
        )
        if not (values[0].quality.isGood() and values[1].quality.isGood()):
            _logger().warn("argus-input: a birth without a bdSeq or a run nonce")
            return
        last = values[2].value if values[2].quality.isGood() else None
        if last is not None:
            last = int(last)
        _steps.birth(int(values[0].value), int(values[1].value), last)
    _logger().info("argus-input: born, run %d, last sequence %s" % (int(values[1].value), last))


def on_input_death(bd_seq):
    """The adapter's NDEATH, with its bdSeq."""
    with _steps_lock:
        ended = _steps.death(int(bd_seq))
    if ended:
        _logger().info("argus-input: dead")


def on_input_step(run_nonce, sequence, command):
    """One NDATA from the adapter: its three Input/ metrics."""
    with _steps_lock:
        why = _steps.take(int(run_nonce), int(sequence))
        if why == TAKEN:
            return apply_step(command, "argus-input %d" % int(sequence))
    _logger().info("argus-input: step %s ignored, %s" % (sequence, why))
    if why == NOT_BORN:
        # Sparkplug's rule for data from a node the host hasn't seen born.
        system.tag.writeBlocking([INPUT_NODE + "/Node Control/Rebirth"], [True])  # noqa: F821
    return why
