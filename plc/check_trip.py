#!/usr/bin/env python3
"""Drive the PLC's trip through every row of its state table.

The program as STruC++ compiles it from the editor project in
plc/governor_plc, built with plc/harness.cpp into a shared library, on a
clock this script steps one scan at a time. No board, no network:
scripts/plc-check.sh builds the library, and scripts/ci.sh runs this on
every push.

Each scenario plays the node (the heartbeat), the battery simulator (the
measured current and its counter) and the panel (the reset button and the
contactor's feedback contact), all simulated. It writes the heartbeat and
the current into %MW0, %MW8 and %MW9, where Modbus writes them on the
Opta, and the button and the feedback into %IX0.0 and %IX0.1, where the
board's inputs put them, and checks the state and the relays through the
trip's output block: the state number and the readbacks in %MW16 to
%MW19, and the relays themselves, %QX0.0 and %QX0.1. Every read also
checks that the relays are the state's one pattern and that the board's
unused outputs, %QX0.2 to %QX0.7, are off. The registers are
docs/register-map.md's ("The PLC's trip").

The button's bit is TRUE at rest and FALSE while held, as the Opta's USER
button reads. Each scenario starts with it written released before the
first scan, as the board reads its inputs before every scan, the first
included; left as the power-up leaves it, FALSE, it would read held.

Timings are checked in a window, from the nominal value to two scans
after it.

With --pulse, the library is built from a copy of the project with the
missing-pulse output turned on (pulse_enabled TRUE), and relay 4, %QX0.3,
is the pulse rather than held off: every scenario runs as before, and the
pulse's own scenarios check that it changes every 10 s whatever the state.
Without it, the pulse's scenarios are skipped and one checks that relay 4
stays off for longer than the pulse's period.

With --jump-off, the library is built from a copy with the trip on a
heartbeat that jumps turned off (jump_trip_enabled FALSE): every scenario
runs as before, the jump scenarios are skipped, and three check that
jumps, two counters writing in turn, and a heartbeat alternating 65535
and 0 change nothing. Without it, the jump scenarios run: a change of 1
to 16 modulo 65536 is a beat and 17 a jump, the counter wraps at 32767
and at 65535 as beats, a step back stops it from RUNNING and trips it
from STARTING, a node restarting from 1000 (a step back) and from 40000
(a step forward of 25537) stops it, two counters writing in turn stop it,
the same value written over and over is a stale heartbeat, a reset after
a jump and before the next beat starts nothing and one after it does, and
a node already counting at power-up reaches RUNNING.

Needs Python 3.10 or later. Exits 0 when every scenario passes.
"""

import argparse
import ctypes
import os
import sys

TRIPPED, STARTING, RUNNING, STOPPING = 0, 1, 2, 3
NAMES = {TRIPPED: "TRIPPED", STARTING: "STARTING", RUNNING: "RUNNING", STOPPING: "STOPPING"}
# Each state's one output pattern: relay 1 (the contactor), relay 2 (the enable).
PATTERN = {TRIPPED: (0, 0), STARTING: (1, 0), RUNNING: (1, 1), STOPPING: (1, 0)}

# The located variables the scenarios write, and those they read.
INPUTS = {
    "heartbeat": "%MW0",
    "current": "%MW8",
    "current_count": "%MW9",
    "reset": "%IX0.0",
    "feedback": "%IX0.1",
}
OUTPUT_WORDS = ("%MW16", "%MW17", "%MW18", "%MW19")
OUTPUT_RELAYS = ("%QX0.0", "%QX0.1")
# The board's outputs the trip doesn't use, which it holds off every scan.
OUTPUTS_HELD = {"%QX0.2": "relay 3", "%QX0.3": "relay 4", "%QX0.4": "LED 1",
                "%QX0.5": "LED 2", "%QX0.6": "LED 3", "%QX0.7": "LED 4"}
# Relay 4, the missing-pulse output when it's turned on, and its period.
PULSE_OUTPUT = "%QX0.3"
PULSE_MS = 10000

# The Opta's USER button, %IX0.0, reads TRUE at rest and FALSE while held
# (checked on the board in the editor's debugger), and the program inverts
# it; the panel here writes it the same way.
RELEASED, HELD = 1, 0

# The project's one task, as docs/register-map.md gives it.
SCAN_MS = 10

BEAT_MS = 100  # how often the node changes the heartbeat
FEED_MS = 100  # how often the simulator writes the current

AREAS = {0: "I", 1: "Q", 2: "M"}
SIZES = {0: "X", 1: "B", 2: "W", 3: "D", 4: "L"}


class Failure(Exception):
    pass


class Outputs:
    def __init__(self, state, relay1, relay2, feedback, coil1, coil2, held=()):
        self.held = held
        self.state = state
        self.relay1 = relay1
        self.relay2 = relay2
        self.feedback = feedback
        self.coil1 = coil1
        self.coil2 = coil2

    def __repr__(self):
        name = NAMES.get(self.state, "unknown")
        return (
            f"state {self.state} ({name}), readbacks: relay 1 {self.relay1}, relay 2 {self.relay2}, "
            f"feedback {self.feedback}; relays {self.coil1} {self.coil2}"
        )


class Compiled:
    """The compiled program on a stepped clock: a poll is one scan."""

    early_ms = 0
    late_ms = 20

    def __init__(self, path, pulse=False):
        self.pulse = pulse
        self.held = {a: n for a, n in OUTPUTS_HELD.items() if not (pulse and a == PULSE_OUTPUT)}
        self.pulse_changes = []
        self.lib = ctypes.CDLL(os.path.abspath(path))
        self.lib.trip_interval_ms.restype = ctypes.c_ulong
        self.lib.trip_located_count.restype = ctypes.c_uint
        self.lib.trip_located_read.restype = ctypes.c_int
        self.lib.trip_located_read.argtypes = [ctypes.c_uint]
        self.lib.trip_located_write.argtypes = [ctypes.c_uint, ctypes.c_int]
        self.lib.trip_power_up()
        self.interval = self.lib.trip_interval_ms()
        if self.interval != SCAN_MS:
            raise SystemExit(f"check_trip: the program's task runs every {self.interval} ms, not {SCAN_MS}")
        self.index = self.located()
        wanted = list(INPUTS.values()) + list(OUTPUT_WORDS) + list(OUTPUT_RELAYS) + list(OUTPUTS_HELD)
        missing = [a for a in wanted if a not in self.index]
        if missing:
            raise SystemExit(f"check_trip: the program has no located variable at {', '.join(missing)}")
        self.scans = 0

    def located(self):
        """Each located variable's index in the program's table, by address."""
        index = {}
        area, size, byte, bit = (ctypes.c_uint() for _ in range(4))
        for i in range(self.lib.trip_located_count()):
            if not self.lib.trip_located_address(
                i, ctypes.byref(area), ctypes.byref(size), ctypes.byref(byte), ctypes.byref(bit)
            ):
                continue
            address = f"%{AREAS[area.value]}{SIZES[size.value]}{byte.value}"
            if size.value == 0:
                address += f".{bit.value}"
            index[address] = i
        return index

    def power_up(self):
        self.lib.trip_power_up()
        self.scans = 0

    def now_ms(self):
        # The time of the next scan.
        return self.scans * self.interval

    def write(self, name, value):
        address = INPUTS[name]
        if address.startswith("%IX"):
            value = 1 if value else 0
        else:
            value = ctypes.c_int16(value & 0xFFFF).value
        self.lib.trip_located_write(self.index[address], value)

    def get(self, address):
        return self.lib.trip_located_read(self.index[address])

    def read(self):
        w = [self.get(a) for a in OUTPUT_WORDS]
        r = [self.get(a) for a in OUTPUT_RELAYS]
        on = tuple(name for a, name in self.held.items() if self.get(a))
        out = Outputs(w[0], w[1], w[2], w[3], r[0], r[1], on)
        out.pulse = self.get(PULSE_OUTPUT)
        return out

    def force(self, address):
        """Turns an output on between scans, as a Modbus write to its coil
        would."""
        self.lib.trip_located_write(self.index[address], 1)

    def poll(self):
        self.lib.trip_scan()
        self.scans += 1

    def close(self):
        pass


class Run:
    """One scenario's world: the PLC, and the node, the simulator and the
    panel around it, which write on their own schedules as time passes."""

    def __init__(self, plc):
        self.plc = plc
        self.beating = False
        self.beat = 0
        self.next_beat = 0.0
        self.last_beat = None
        self.feeding = False
        self.amps = 0
        self.count = 0
        self.next_feed = 0.0
        self.toggle = None  # (input, [(value, ms), ...], index, until)
        self.release_reset()

    # The node.
    def start_beating(self):
        self.beating = True
        self.next_beat = self.plc.now_ms()
        self.due()

    def stop_beating(self):
        self.beating = False

    def step_back(self, by):
        """The node's counter goes back `by`, modulo 65536, and is written
        at once; it carries on from there if it's beating."""
        self.beat = (self.beat - by) & 0xFFFF
        self.write_heartbeat(self.beat)

    def jump(self, by):
        """The node's counter moves `by` forward, modulo 65536, and is
        written at once; it carries on from there if it's beating."""
        self.beat = (self.beat + by) & 0xFFFF
        self.write_heartbeat(self.beat)

    def write_heartbeat(self, value):
        self.plc.write("heartbeat", value)
        self.last_beat = self.plc.now_ms()

    # The battery simulator: a reading now, then one every FEED_MS.
    def feed_current(self, tenths_of_an_amp):
        self.feeding = True
        self.amps = tenths_of_an_amp
        self.next_feed = self.plc.now_ms()
        self.due()

    def stop_feeding(self):
        self.feeding = False

    # The panel. The button's bit is HELD (FALSE) while it's pressed.
    def hold_reset(self):
        self.plc.write("reset", HELD)

    def release_reset(self):
        self.plc.write("reset", RELEASED)

    def press_reset(self):
        self.hold_reset()
        pressed = self.plc.now_ms()
        self.wait(50)
        self.release_reset()
        return pressed

    def set_feedback(self, closed):
        self.toggle = None
        self.plc.write("feedback", 1 if closed else 0)
        return self.plc.now_ms()

    def bounce_feedback(self, pattern):
        """Writes the feedback through pattern, a list of (value, ms), over
        and over until set_feedback."""
        self.toggle = [pattern, 0, self.plc.now_ms()]
        self.plc.write("feedback", pattern[0][0])

    def due(self):
        now = self.plc.now_ms()
        if self.beating and now >= self.next_beat:
            self.beat = (self.beat + 1) & 0xFFFF
            self.write_heartbeat(self.beat)
            self.next_beat += BEAT_MS
        if self.feeding and now >= self.next_feed:
            self.plc.write("current", self.amps)
            self.count = (self.count + 1) & 0xFFFF
            self.plc.write("current_count", self.count)
            self.next_feed += FEED_MS
        if self.toggle is not None:
            pattern, index, since = self.toggle
            if now - since >= pattern[index][1]:
                index = (index + 1) % len(pattern)
                self.plc.write("feedback", pattern[index][0])
                self.toggle = [pattern, index, now]

    def step(self):
        self.due()
        self.plc.poll()
        out = self.plc.read()
        if out.state not in PATTERN:
            raise Failure(f"no such state: {out}")
        if (out.relay1, out.relay2) != PATTERN[out.state] or (out.coil1, out.coil2) != PATTERN[out.state]:
            raise Failure(f"the relays aren't {NAMES[out.state]}'s pattern: {out}")
        if out.held:
            raise Failure(f"{', '.join(out.held)} on after a scan, in {NAMES[out.state]}")
        if self.plc.pulse:
            changes = self.plc.pulse_changes
            if out.pulse != (changes[-1][1] if changes else 0):
                changes.append((self.plc.now_ms(), out.pulse))
        return out

    def wait(self, ms):
        end = self.plc.now_ms() + ms
        out = None
        while self.plc.now_ms() < end:
            out = self.step()
        return out

    def expect(self, state, what):
        out = self.step()
        if out.state != state:
            raise Failure(f"{what}: expected {NAMES[state]}, read {out}")
        return out

    def holds(self, state, ms, what):
        end = self.plc.now_ms() + ms
        while self.plc.now_ms() < end:
            out = self.step()
            if out.state != state:
                raise Failure(f"{what}: expected {NAMES[state]} throughout {ms} ms, read {out}")

    def until(self, state, at_ms, since, what):
        """Steps until the state reads `state`, which must happen at_ms after
        `since`, within the backend's window. Returns the time it was read."""
        early = at_ms - self.plc.early_ms
        late = at_ms + self.plc.late_ms
        while True:
            out = self.step()
            elapsed = self.plc.now_ms() - since
            if out.state == state:
                if elapsed < early:
                    raise Failure(f"{what}: {NAMES[state]} after {elapsed:.0f} ms, before {early:.0f} ms")
                return self.plc.now_ms()
            if elapsed > late:
                raise Failure(f"{what}: not {NAMES[state]} {late:.0f} ms on, read {out}")

    # Common starts.
    def healthy(self):
        self.start_beating()
        self.wait(300)

    def starting(self):
        self.healthy()
        pressed = self.press_reset()
        return pressed

    def running(self):
        self.starting()
        self.expect(STARTING, "a reset with a healthy heartbeat")
        closed = self.set_feedback(True)
        self.until(RUNNING, 200, closed, "the feedback closed for 200 ms")

    def stopping(self):
        """RUNNING, then the node goes quiet: STOPPING, read at the time returned."""
        self.running()
        self.stop_beating()
        return self.until(STOPPING, 1000, self.last_beat, "a stale heartbeat while running")


SCENARIOS = []


def scenario(mode=None):
    """Registers a scenario: for every build, or, with mode "pulse" or
    "plain", only with the missing-pulse output on or only with it off,
    and with "jump" or "nojump", only with the trip on a heartbeat that
    jumps on or only with it off."""

    def register(fn):
        SCENARIOS.append((fn.__name__, fn, mode))
        return fn

    return register


@scenario()
def it_powers_up_tripped_with_both_relays_open(run):
    run.holds(TRIPPED, 300, "after power-up")


@scenario()
def a_reset_before_any_heartbeat_starts_nothing(run):
    # Past the first scan, so the press is an edge, and well inside the
    # first second, while a quiet timer alone would still read healthy.
    run.wait(300)
    run.press_reset()
    run.holds(TRIPPED, 300, "a reset with no heartbeat since power-up")


@scenario()
def a_reset_with_a_healthy_heartbeat_and_the_feedback_open_starts_it(run):
    pressed = run.starting()
    run.until(STARTING, 0, pressed, "a reset with a healthy heartbeat")


@scenario()
def a_reset_with_the_feedback_closed_starts_nothing(run):
    run.healthy()
    run.set_feedback(True)
    run.press_reset()
    run.holds(TRIPPED, 300, "a reset with the feedback already closed")


@scenario()
def a_reset_with_a_stale_heartbeat_starts_nothing(run):
    run.healthy()
    run.stop_beating()
    run.wait(1200)
    run.press_reset()
    run.holds(TRIPPED, 300, "a reset 1.2 s after the last beat")


@scenario()
def a_held_reset_starts_nothing_until_it_is_released_and_pressed_again(run):
    run.hold_reset()
    run.wait(100)
    run.start_beating()
    run.holds(TRIPPED, 500, "the reset held while the heartbeat became healthy")
    run.release_reset()
    run.wait(50)
    pressed = run.press_reset()
    run.until(STARTING, 0, pressed, "the reset released and pressed again")


@scenario()
def a_reset_held_through_power_up_is_no_press_and_letting_go_is_none_either(run):
    run.hold_reset()
    run.start_beating()
    run.holds(TRIPPED, 500, "the reset held from power-up")
    # Letting go takes the input from FALSE to TRUE, which mustn't count.
    run.release_reset()
    run.holds(TRIPPED, 300, "the reset let go after being held from power-up")
    pressed = run.press_reset()
    run.until(STARTING, 0, pressed, "the reset pressed after it was let go")


@scenario()
def the_feedback_closed_for_200_ms_unbroken_reaches_running(run):
    run.starting()
    closed = run.set_feedback(True)
    run.until(RUNNING, 200, closed, "the feedback closed for 200 ms")


@scenario()
def the_200_ms_start_over_whenever_the_feedback_opens(run):
    run.starting()
    run.set_feedback(True)
    run.holds(STARTING, 150, "the feedback closed for 150 ms")
    run.set_feedback(False)
    run.holds(STARTING, 30, "the feedback opened")
    closed = run.set_feedback(True)
    run.until(RUNNING, 200, closed, "the feedback closed again for 200 ms")


@scenario()
def no_feedback_within_500_ms_trips_it(run):
    pressed = run.starting()
    run.until(TRIPPED, 500, pressed, "the feedback still open")


@scenario()
def a_feedback_that_keeps_bouncing_trips_it_1_s_after_starting(run):
    pressed = run.starting()
    run.bounce_feedback([(1, 150), (0, 30)])
    run.until(TRIPPED, 1000, pressed, "the feedback closed 150 ms, open 30 ms, over and over")


@scenario()
def a_stale_heartbeat_while_starting_trips_it(run):
    run.healthy()
    run.stop_beating()
    run.wait(800)
    run.press_reset()
    run.until(TRIPPED, 1000, run.last_beat, "the heartbeat going stale in STARTING")


@scenario()
def running_closes_both_relays(run):
    run.running()
    run.holds(RUNNING, 500, "the heartbeat healthy and the feedback closed")


@scenario()
def a_stale_heartbeat_while_running_drops_the_enable_and_stops(run):
    run.running()
    run.stop_beating()
    run.until(STOPPING, 1000, run.last_beat, "a stale heartbeat while running")


@scenario()
def the_feedback_open_for_100_ms_while_running_stops_it(run):
    run.running()
    opened = run.set_feedback(False)
    run.until(STOPPING, 100, opened, "the feedback open while running")


@scenario()
def the_feedback_open_for_less_than_100_ms_changes_nothing(run):
    run.running()
    run.set_feedback(False)
    run.wait(50)
    run.set_feedback(True)
    run.holds(RUNNING, 300, "the feedback open for 50 ms")


@scenario()
def a_reset_while_running_changes_nothing(run):
    run.running()
    run.press_reset()
    run.holds(RUNNING, 300, "a reset while running")


@scenario()
def a_fresh_low_current_while_stopping_opens_the_contactor(run):
    run.feed_current(100)
    run.stopping()
    run.holds(STOPPING, 200, "a fresh 10 A reading")
    fell = run.plc.now_ms()
    run.feed_current(0)
    run.until(TRIPPED, 0, fell, "a fresh 0 A reading")


@scenario()
def a_high_current_holds_stopping_for_the_full_2_s(run):
    run.feed_current(100)
    entered = run.stopping()
    run.until(TRIPPED, 2000, entered, "a fresh 10 A reading throughout")


@scenario()
def a_stale_low_current_reading_waits_the_full_2_s(run):
    # The simulator stops 200 to 400 ms after the node does, so its last
    # reading is 600 to 800 ms old when STOPPING begins: stale, though not
    # by much.
    run.feed_current(0)
    run.running()
    run.stop_beating()
    run.wait(300)
    run.stop_feeding()
    entered = run.until(STOPPING, 1000, run.last_beat, "a stale heartbeat while running")
    run.until(TRIPPED, 2000, entered, "a 0 A reading over 500 ms old")


@scenario()
def a_stale_heartbeat_on_the_scan_the_settle_ends_still_trips_it(run):
    # The heartbeat goes stale 1010 ms after the last beat; the settle ends
    # 200 ms after the feedback closes. Closing it 810 ms after the last
    # beat puts both on one scan, where tripping comes first.
    run.healthy()
    run.stop_beating()
    run.wait(400)
    run.press_reset()
    run.expect(STARTING, "a reset with a healthy heartbeat")
    while run.plc.now_ms() < run.last_beat + 810:
        run.step()
    run.set_feedback(True)
    run.until(TRIPPED, 200, run.plc.now_ms(), "the heartbeat stale as the settle ends")


@scenario()
def a_current_never_written_since_power_up_waits_the_full_2_s(run):
    entered = run.stopping()
    run.until(TRIPPED, 2000, entered, "a current register still 0 from power-up")


@scenario()
def the_low_threshold_is_under_half_an_amp_either_way(run):
    run.feed_current(100)
    run.stopping()
    for tenths in (5, -5, -32768, 32767):
        run.feed_current(tenths)
        run.holds(STOPPING, 200, f"a fresh reading of {tenths} tenths of an amp")
    fell = run.plc.now_ms()
    run.feed_current(4)
    run.until(TRIPPED, 0, fell, "a fresh reading of 4 tenths of an amp")


@scenario()
def a_low_reading_while_charging_counts_too(run):
    run.feed_current(-100)
    run.stopping()
    fell = run.plc.now_ms()
    run.feed_current(-4)
    run.until(TRIPPED, 0, fell, "a fresh reading of -4 tenths of an amp")


@scenario()
def a_trip_stays_latched_with_a_healthy_heartbeat_until_a_reset(run):
    run.feed_current(100)
    run.stopping()
    run.feed_current(0)
    run.set_feedback(False)
    run.wait(50)
    run.start_beating()
    run.holds(TRIPPED, 1500, "the heartbeat healthy again after a trip")
    pressed = run.press_reset()
    run.until(STARTING, 0, pressed, "a reset after the trip")


@scenario("nojump")
def a_heartbeat_wrapping_from_65535_to_0_still_beats(run):
    run.running()
    run.stop_beating()
    for i in range(16):
        run.write_heartbeat(0xFFFF if i % 2 == 0 else 0)
        run.holds(RUNNING, BEAT_MS, "the heartbeat alternating 65535 and 0")


@scenario()
def a_write_to_any_output_lasts_no_more_than_a_scan(run):
    # Every read already checks that the unused outputs are off; here each
    # output is turned on between scans, as a Modbus write to its coil
    # would, and the next scan has to put it back, tripped and running.
    for address in list(run.plc.held) + list(OUTPUT_RELAYS):
        run.plc.force(address)
        run.expect(TRIPPED, f"{address} turned on between scans while tripped")
    run.running()
    for address in run.plc.held:
        run.plc.force(address)
        run.expect(RUNNING, f"{address} turned on between scans while running")


@scenario()
def a_heartbeat_counting_up_through_65535_to_0_keeps_it_running(run):
    run.beat = 65500
    run.running()
    run.holds(RUNNING, 6000, "the heartbeat counting up through 65535 and 0")
    if run.beat > 1000:
        raise Failure(f"the heartbeat didn't wrap: it reached {run.beat}")


@scenario()
def a_first_heartbeat_anywhere_after_power_up_is_healthy(run):
    # The first change has nothing to step from: the heartbeat register is
    # 0 at power-up, and 50000 is 15536 back from it.
    run.beat = 49999
    pressed = run.starting()
    run.until(STARTING, 0, pressed, "a reset after a first heartbeat of 50000")


MAX_STEP = 16  # trip.st's heartbeat_max_step


@scenario("jump")
def a_change_of_16_is_a_beat_and_17_a_jump(run):
    # From 32760, so the 16 also crosses 32767 to -32768 as the INT reads it.
    run.beat = 32760 - 6
    run.running()
    run.stop_beating()
    for _ in range(3):
        run.jump(MAX_STEP)
        run.holds(RUNNING, 300, f"the heartbeat {MAX_STEP} ahead")
    run.jump(MAX_STEP + 1)
    run.until(STOPPING, 0, run.plc.now_ms(), f"the heartbeat {MAX_STEP + 1} ahead")


@scenario("jump")
def a_heartbeat_counting_up_through_32767_keeps_it_running(run):
    run.beat = 32740
    run.running()
    run.holds(RUNNING, 4000, "the heartbeat counting up through 32767 and -32768")
    if not 32768 <= run.beat < 40000:
        raise Failure(f"the heartbeat didn't pass 32767: it reached {run.beat}")


@scenario("jump")
def a_heartbeat_going_back_1_while_running_drops_the_enable_and_stops(run):
    run.running()
    run.step_back(1)
    run.until(STOPPING, 0, run.plc.now_ms(), "the heartbeat 1 back while running")


@scenario("jump")
def a_heartbeat_going_back_while_starting_trips_it(run):
    run.starting()
    run.expect(STARTING, "a reset with a healthy heartbeat")
    run.step_back(1)
    run.until(TRIPPED, 0, run.plc.now_ms(), "the heartbeat 1 back while starting")


@scenario("jump")
def a_node_restarting_from_1000_stops_it(run):
    run.beat = 990
    run.running()
    run.stop_beating()
    run.beat = 0
    run.jump(1)
    run.until(STOPPING, 0, run.plc.now_ms(), "the node restarting from 1000, its first write 1")


@scenario("jump")
def a_node_restarting_from_40000_stops_it_though_the_count_moves_forward(run):
    run.beat = 39990
    run.running()
    run.stop_beating()
    before = run.beat
    run.beat = 0
    run.jump(1)
    if (1 - before) % 65536 <= MAX_STEP:
        raise Failure(f"the restart from {before} isn't a jump forward")
    run.until(STOPPING, 0, run.plc.now_ms(), f"the node restarting from {before}, a step of {(1 - before) % 65536}")


@scenario("jump")
def two_counters_writing_in_turn_stop_it(run):
    # A second master behind the first, both writing every 100 ms, 50 ms
    # apart: every other change is a jump, however close the two are.
    for behind in (300, 5):
        run.running()
        run.stop_beating()
        first, second = run.beat, (run.beat - behind) & 0xFFFF
        start = run.plc.now_ms()
        while True:
            first = (first + 1) & 0xFFFF
            run.write_heartbeat(first)
            out = run.wait(50)
            if out.state != RUNNING:
                break
            second = (second + 1) & 0xFFFF
            run.write_heartbeat(second)
            out = run.wait(50)
            if out.state != RUNNING:
                break
            if run.plc.now_ms() - start > 1000:
                raise Failure(f"two counters {behind} apart wrote in turn for 1 s and it's still RUNNING: {out}")
        if out.state != STOPPING:
            raise Failure(f"two counters {behind} apart: expected STOPPING, read {out}")
        if run.plc.now_ms() - start > 50 + 2 * SCAN_MS + 50:
            raise Failure(f"two counters {behind} apart: STOPPING only {run.plc.now_ms() - start:.0f} ms on")
        run.set_feedback(False)
        run.wait(2500)
        run.expect(TRIPPED, f"two counters {behind} apart, 2.5 s after STOPPING")
        run.beat = first


@scenario("jump")
def the_same_value_written_over_and_over_is_a_stale_heartbeat(run):
    run.running()
    run.stop_beating()
    last = run.plc.now_ms()
    while run.plc.now_ms() < last + 1000 + 2 * SCAN_MS:
        run.write_heartbeat(run.beat)
        out = run.wait(BEAT_MS)
        if out.state != RUNNING:
            break
    if out.state != STOPPING:
        raise Failure(f"the same value written for 1 s: expected STOPPING, read {out}")


@scenario("jump")
def a_reset_after_a_jump_and_before_the_next_beat_starts_nothing(run):
    run.healthy()
    run.stop_beating()
    run.step_back(5)
    run.wait(20)
    run.press_reset()
    run.holds(TRIPPED, 300, "a reset after a jump, with no beat since")
    run.start_beating()
    run.wait(50)
    pressed = run.press_reset()
    run.until(STARTING, 0, pressed, "a reset after the beat that followed the jump")


@scenario("jump")
def a_node_already_counting_at_power_up_reaches_running(run):
    # The register is 0 at power-up, and 40000 is 25536 ahead of it: the
    # first change has nothing to step from.
    run.beat = 40000
    run.running()
    run.holds(RUNNING, 1000, "a node already counting at 40000 at power-up")


@scenario("nojump")
def a_jump_changes_nothing_with_the_jump_trip_off(run):
    run.running()
    for by in (-5, -1, MAX_STEP + 1, 1000, 25537):
        run.jump(by)
        run.holds(RUNNING, 200, f"the heartbeat {by} ahead, the jump trip off")


@scenario("nojump")
def two_counters_writing_in_turn_change_nothing_with_the_jump_trip_off(run):
    run.running()
    run.stop_beating()
    first, second = run.beat, (run.beat - 300) & 0xFFFF
    for _ in range(15):
        first = (first + 1) & 0xFFFF
        run.write_heartbeat(first)
        run.holds(RUNNING, 50, "two counters writing in turn, the jump trip off")
        second = (second + 1) & 0xFFFF
        run.write_heartbeat(second)
        run.holds(RUNNING, 50, "two counters writing in turn, the jump trip off")


def check_pulse(changes, since, what):
    """The pulse changed every PULSE_MS, within the window, starting
    PULSE_MS after since, and went 1, 0, 1 and so on."""
    late = PULSE_MS + 2 * SCAN_MS
    if not changes:
        raise Failure(f"{what}: relay 4 never changed")
    previous = since
    for n, (at, value) in enumerate(changes):
        gap = at - previous
        if not PULSE_MS <= gap <= late:
            raise Failure(f"{what}: relay 4's change {n + 1} came {gap:.0f} ms after the last, outside {PULSE_MS} to {late} ms")
        if value != (1 if n % 2 == 0 else 0):
            raise Failure(f"{what}: relay 4's change {n + 1} went to {value}")
        previous = at


@scenario("pulse")
def the_pulse_changes_relay_4_every_10_s_whatever_the_state(run):
    run.holds(TRIPPED, 3 * PULSE_MS + 500, "tripped, with the pulse on")
    run.running()
    run.holds(RUNNING, 2 * PULSE_MS + 500, "running, with the pulse on")
    run.stop_beating()
    run.wait(3500)  # stopping, then tripped on STOPPING's 2 s
    run.holds(TRIPPED, 2 * PULSE_MS, "tripped again, with the pulse on")
    if len(run.plc.pulse_changes) < 7:
        raise Failure(f"relay 4 changed {len(run.plc.pulse_changes)} times in {run.plc.now_ms():.0f} ms")
    check_pulse(run.plc.pulse_changes, 0, "from power-up")


@scenario("pulse")
def a_write_to_relay_4_with_the_pulse_on_lasts_a_scan(run):
    run.wait(PULSE_MS // 2)
    run.plc.force(PULSE_OUTPUT)
    out = run.expect(TRIPPED, "relay 4 turned on between scans, the pulse off")
    if out.pulse:
        raise Failure("relay 4 still on a scan after a write, with the pulse's level off")
    run.wait(PULSE_MS)
    check_pulse(run.plc.pulse_changes, 0, "after the write")


@scenario("plain")
def relay_4_stays_off_past_the_pulses_period_with_the_pulse_off(run):
    # Every read checks it's off; this lasts longer than the period.
    run.holds(TRIPPED, PULSE_MS + 500, "tripped, the pulse off")
    run.running()
    run.holds(RUNNING, PULSE_MS + 500, "running, the pulse off")


def main():
    parser = argparse.ArgumentParser(
        description=__doc__.split("\n\n")[0],
        epilog="The scenarios, one per line, with --list. See the module docstring for more.",
    )
    parser.add_argument("--compiled", metavar="LIB", help="the shared library scripts/plc-check.sh builds")
    parser.add_argument("-k", metavar="WORDS", help="run only scenarios whose names contain WORDS")
    parser.add_argument("--list", action="store_true", help="list the scenarios and exit")
    parser.add_argument("--pulse", action="store_true",
                        help="the library was built with the missing-pulse output on: relay 4 is the pulse")
    parser.add_argument("--jump-off", action="store_true",
                        help="the library was built with the trip on a heartbeat that jumps off")
    args = parser.parse_args()

    modes = (None, "pulse" if args.pulse else "plain", "nojump" if args.jump_off else "jump")
    chosen = [(name, fn) for name, fn, only in SCENARIOS if only in modes and (not args.k or args.k in name)]
    if args.list:
        for name, _ in chosen:
            print(name)
        return 0
    if not args.compiled:
        parser.error("say --compiled LIB")
    plc = Compiled(args.compiled, pulse=args.pulse)

    failed = []
    try:
        for name, fn in chosen:
            plc.power_up()
            plc.pulse_changes = []
            try:
                fn(Run(plc))
            except Failure as e:
                print(f"FAIL {name}: {e}")
                failed.append(name)
            else:
                print(f"ok   {name}")
    finally:
        plc.close()
    passed = len(chosen) - len(failed)
    print(f"check_trip: {passed} passed, {len(failed)} failed")
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
