# Ignition project library script: governor.stepping
#
# The stand-in host's stepping rules (sim/upstream/src/setpoints.rs), copied
# line for line into Jython for Ignition, so Ignition steps the setpoints it
# holds exactly the way the stand-in host does:
#
#   real-up        +500 W, to 5000 W discharging
#   real-down      -500 W, to 5000 W charging
#   reactive-up    +550 var, to 2200 var injecting
#   reactive-down  -550 var, to 2200 var absorbing
#
# within the inverter's 5000 VA rating, real power first: a real step cuts the
# held reactive setpoint back to what the rating leaves beside the new real
# one, and a reactive step stops at what it leaves. A step a limit cuts short
# goes as far as the limit; a command a limit stops entirely is refused and
# changes nothing.
#
# Everything here is plain Python that runs on Jython 2.7 and on Python 3,
# with no Ignition calls, so it can be checked outside Ignition. step-cases.txt
# beside it is the table of cases that the Rust rules and their model agree
# with (a test in governor_upstream reads it). check_cases runs this copy
# against the same table: in Ignition's Script Console,
#
#   print governor.stepping.check_cases(
#       system.file.readFileAsString("/governor/scripts/step-cases.txt"))
#
# prints [] when every case agrees, and the cases that don't otherwise.

REAL_STEP_W = 500
REAL_LIMIT_W = 5000
REACTIVE_STEP_VAR = 550
REACTIVE_LIMIT_VAR = 2200
RATING_VA = 5000

COMMANDS = ("real-up", "real-down", "reactive-up", "reactive-down")


def isqrt(n):
    """The square root of a whole number n >= 0, rounded down."""
    if n <= 0:
        return 0
    x = n
    y = (x + 1) // 2
    while y < x:
        x = y
        y = (x + n // x) // 2
    return x


def clamp(value, low, high):
    return max(low, min(value, high))


def reactive_room_var(setpoint_w):
    """The most reactive power either way beside setpoint_w: the range, or
    what the rating leaves if that's less, in whole vars rounded down."""
    left = max(RATING_VA * RATING_VA - setpoint_w * setpoint_w, 0)
    return min(isqrt(left), REACTIVE_LIMIT_VAR)


def check_held(setpoint_w, setpoint_var):
    """None if the setpoints are within the ranges and the rating, and why
    not otherwise."""
    if not -REAL_LIMIT_W <= setpoint_w <= REAL_LIMIT_W:
        return "%d W is outside the range, %d W either way" % (setpoint_w, REAL_LIMIT_W)
    if not -REACTIVE_LIMIT_VAR <= setpoint_var <= REACTIVE_LIMIT_VAR:
        return "%d var is outside the range, %d var either way" % (
            setpoint_var,
            REACTIVE_LIMIT_VAR,
        )
    room = reactive_room_var(setpoint_w)
    if abs(setpoint_var) > room:
        return "%d W and %d var exceed the %d VA rating, which leaves %d var beside %d W" % (
            setpoint_w,
            setpoint_var,
            RATING_VA,
            room,
            setpoint_w,
        )
    return None


def step(setpoint_w, setpoint_var, command):
    """The setpoints after command, as (setpoint_w, setpoint_var, None), or
    the setpoints unchanged and why, as (setpoint_w, setpoint_var, reason).

    The held setpoints must already be within the ranges and the rating
    (check_held), and command must be one of COMMANDS: anything else raises
    ValueError, so a bad name can never step anything."""
    if command in ("real-up", "real-down"):
        if command == "real-up":
            step_w, limit = REAL_STEP_W, REAL_LIMIT_W
        else:
            step_w, limit = -REAL_STEP_W, -REAL_LIMIT_W
        next_w = clamp(setpoint_w + step_w, -REAL_LIMIT_W, REAL_LIMIT_W)
        if next_w == setpoint_w:
            if limit > 0:
                reason = "real power is at its limit, %d W" % limit
            else:
                reason = "real power is at its limit, %d W, charging" % limit
            return setpoint_w, setpoint_var, reason
        # Real power first: reactive power keeps its sign and gives up
        # whatever the rating no longer leaves it.
        room = reactive_room_var(next_w)
        return next_w, clamp(setpoint_var, -room, room), None
    if command in ("reactive-up", "reactive-down"):
        room = reactive_room_var(setpoint_w)
        if command == "reactive-up":
            step_var = REACTIVE_STEP_VAR
        else:
            step_var = -REACTIVE_STEP_VAR
        next_var = clamp(setpoint_var + step_var, -room, room)
        if next_var == setpoint_var:
            if room < REACTIVE_LIMIT_VAR:
                reason = "the %d VA rating leaves no more reactive power beside %d W" % (
                    RATING_VA,
                    setpoint_w,
                )
            else:
                limit = REACTIVE_LIMIT_VAR if step_var > 0 else -REACTIVE_LIMIT_VAR
                reason = "reactive power is at its limit, %d var" % limit
            return setpoint_w, setpoint_var, reason
        return setpoint_w, next_var, None
    raise ValueError("no such command: %r" % (command,))


def parse_cases(text):
    """The cases in step-cases.txt's format: one a line, six fields split by
    ';' (setpoint_w, setpoint_var, command, next_w, next_var, and the
    refusal, empty if the command is carried out). Blank lines and lines
    starting with '#' are skipped. Returns a list of (line number, case)."""
    cases = []
    number = 0
    for line in text.splitlines():
        number += 1
        line = line.strip()
        if not line or line.startswith("#"):
            continue
        fields = line.split(";")
        if len(fields) != 6:
            raise ValueError("line %d: %d fields, not 6" % (number, len(fields)))
        refused = fields[5].strip() or None
        case = (
            int(fields[0]),
            int(fields[1]),
            fields[2].strip(),
            int(fields[3]),
            int(fields[4]),
            refused,
        )
        cases.append((number, case))
    return cases


def check_cases(text):
    """Runs step on every case in text. Returns the cases it disagrees with,
    as strings, so [] means every case agrees."""
    wrong = []
    for number, case in parse_cases(text):
        setpoint_w, setpoint_var, command, next_w, next_var, refused = case
        got = step(setpoint_w, setpoint_var, command)
        if got != (next_w, next_var, refused):
            wrong.append("line %d: %s from %d W, %d var gave %r, the table says %r" % (
                number,
                command,
                setpoint_w,
                setpoint_var,
                got,
                (next_w, next_var, refused),
            ))
    return wrong
