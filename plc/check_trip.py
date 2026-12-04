#!/usr/bin/env python3
"""Drive the PLC's trip through every row of its state table.

The same scenarios run against either of two things:

  --compiled LIB   the program as matiec compiles it, built with
                   plc/harness.cpp into a shared library, on a clock this
                   script steps one scan at a time. No runtime, no network:
                   scripts/plc-check.sh builds the library, and scripts/ci.sh
                   runs this on every push.
  --modbus HOST:PORT --http URL
                   the program running on OpenPLC v3's runtime, over Modbus
                   TCP, on the wall clock. The runtime's web interface at URL
                   restarts the program before each scenario, so each starts
                   from a power-up. scripts/plc-check.sh runtime starts the
                   runtime in Docker and runs this against it.

Each scenario plays the node (the heartbeat), the battery simulator (the
measured current and its counter) and the panel (the reset button and the
contactor's feedback contact), all simulated, and checks the state and the
relays through the trip's output block: the state number and the relays in
input registers 0 to 3, and the relays again as coils 0 and 1. Every read
also checks that the relays are the state's one pattern. The registers are
docs/register-map.md's ("The PLC's trip").

Timings are checked in a window: on the compiled program from the nominal
value to two scans after it, and over Modbus from 40 ms before to 150 ms
after, for the wall clock, the network and the runtime's scheduling.

Needs Python 3.10 or later; --modbus also needs pymodbus, as pinned in
sim/battery/requirements.txt. Exits 0 when every scenario passes.
"""

import argparse
import ctypes
import http.cookiejar
import os
import sys
import time
import urllib.parse
import urllib.request

TRIPPED, STARTING, RUNNING, STOPPING = 0, 1, 2, 3
NAMES = {TRIPPED: "TRIPPED", STARTING: "STARTING", RUNNING: "RUNNING", STOPPING: "STOPPING"}
# Each state's one output pattern: relay 1 (the contactor), relay 2 (the enable).
PATTERN = {TRIPPED: (0, 0), STARTING: (1, 0), RUNNING: (1, 1), STOPPING: (1, 0)}

# The inputs: holding registers, and the located variables behind them.
# OpenPLC v3 serves %MWn as holding register 1024 + n.
INPUTS = {
    "heartbeat": (1024, "__MW0"),
    "current": (1032, "__MW8"),
    "current_count": (1033, "__MW9"),
    "reset": (1040, "__MW16"),
    "feedback": (1048, "__MW24"),
}
# The outputs: input registers 0 to 3 (%IW0 to %IW3) and coils 0 and 1
# (%QX0.0 and %QX0.1).
OUTPUT_REGISTERS = ("__IW0", "__IW1", "__IW2", "__IW3")
OUTPUT_COILS = ("__QX0_0", "__QX0_1")

BEAT_MS = 100  # how often the node changes the heartbeat
FEED_MS = 100  # how often the simulator writes the current


class Failure(Exception):
    pass


class Outputs:
    def __init__(self, state, relay1, relay2, feedback, coil1, coil2):
        self.state = state
        self.relay1 = relay1
        self.relay2 = relay2
        self.feedback = feedback
        self.coil1 = coil1
        self.coil2 = coil2

    def __repr__(self):
        name = NAMES.get(self.state, "unknown")
        return (
            f"state {self.state} ({name}), relay 1 {self.relay1}, relay 2 {self.relay2}, "
            f"feedback {self.feedback}, coils {self.coil1} {self.coil2}"
        )


class Compiled:
    """The compiled program on a stepped clock: a poll is one scan."""

    early_ms = 0
    late_ms = 20
    power_up_writes = True

    def __init__(self, path):
        self.lib = ctypes.CDLL(os.path.abspath(path))
        self.lib.trip_interval_ms.restype = ctypes.c_ulong
        self.interval = self.lib.trip_interval_ms()
        self.inputs = {
            name: ctypes.POINTER(ctypes.c_int16).in_dll(self.lib, symbol)
            for name, (_, symbol) in INPUTS.items()
        }
        self.registers = [ctypes.POINTER(ctypes.c_int16).in_dll(self.lib, s) for s in OUTPUT_REGISTERS]
        self.coils = [ctypes.POINTER(ctypes.c_uint8).in_dll(self.lib, s) for s in OUTPUT_COILS]
        self.scans = 0

    def power_up(self):
        self.lib.trip_power_up()
        self.scans = 0

    def now_ms(self):
        # The time of the next scan.
        return self.scans * self.interval

    def write(self, name, value):
        self.inputs[name][0] = ctypes.c_int16(value & 0xFFFF).value

    def read(self):
        r = [p[0] for p in self.registers]
        c = [p[0] for p in self.coils]
        return Outputs(r[0], r[1], r[2], r[3], c[0], c[1])

    def poll(self):
        self.lib.trip_scan()
        self.scans += 1

    def close(self):
        pass


class Runtime:
    """OpenPLC v3's runtime over Modbus TCP, on the wall clock."""

    early_ms = 40
    late_ms = 150
    power_up_writes = False
    poll_ms = 10

    def __init__(self, address, url, user, password, unit):
        from pymodbus.client import ModbusTcpClient

        host, _, port = address.rpartition(":")
        if not host:
            raise SystemExit("check_trip: --modbus wants HOST:PORT")
        self.client = ModbusTcpClient(host, port=int(port), timeout=2, retries=1)
        self.unit = unit
        self.url = url.rstrip("/")
        self.web = urllib.request.build_opener(
            urllib.request.HTTPCookieProcessor(http.cookiejar.CookieJar())
        )
        form = urllib.parse.urlencode({"username": user, "password": password}).encode()
        page = self.web.open(self.url + "/login", data=form, timeout=30).read().decode(errors="replace")
        if "Bad credentials" in page or 'name="password"' in page or "name='password'" in page:
            raise SystemExit("check_trip: the runtime's web interface refused the login")
        self.next_poll = time.monotonic()

    def power_up(self):
        # Stopping and starting the program runs it from its initial values,
        # with every located variable 0, as at a power-up.
        self.client.close()
        self.web.open(self.url + "/stop_plc", timeout=60).read()
        self.web.open(self.url + "/start_plc", timeout=60).read()
        deadline = time.monotonic() + 30
        while True:
            try:
                if self.client.connect():
                    self.read()
                    break
            except Exception:  # noqa: BLE001 - any failure here means not up yet
                pass
            if time.monotonic() > deadline:
                raise Failure("the runtime's Modbus server didn't come back within 30 s of a restart")
            time.sleep(0.2)
        self.next_poll = time.monotonic()

    def now_ms(self):
        return time.monotonic() * 1000.0

    def write(self, name, value):
        address = INPUTS[name][0]
        reply = self.client.write_register(address, value & 0xFFFF, device_id=self.unit)
        if reply.isError():
            raise Failure(f"writing {name} (holding register {address}): {reply}")

    def read(self):
        regs = self.client.read_input_registers(0, count=4, device_id=self.unit)
        coils = self.client.read_coils(0, count=2, device_id=self.unit)
        if regs.isError() or coils.isError():
            raise Failure(f"reading the trip's outputs: {regs if regs.isError() else coils}")
        r = [ctypes.c_int16(v).value for v in regs.registers]
        return Outputs(r[0], r[1], r[2], r[3], int(coils.bits[0]), int(coils.bits[1]))

    def poll(self):
        self.next_poll += self.poll_ms / 1000.0
        pause = self.next_poll - time.monotonic()
        if pause > 0:
            time.sleep(pause)
        else:
            self.next_poll = time.monotonic()

    def close(self):
        self.client.close()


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

    # The node.
    def start_beating(self):
        self.beating = True
        self.next_beat = self.plc.now_ms()
        self.due()

    def stop_beating(self):
        self.beating = False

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

    # The panel.
    def press_reset(self):
        self.plc.write("reset", 1)
        pressed = self.plc.now_ms()
        self.wait(50)
        self.plc.write("reset", 0)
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


def scenario(compiled_only=None):
    def register(fn):
        SCENARIOS.append((fn.__name__, fn, compiled_only))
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
    run.plc.write("reset", 1)
    run.wait(100)
    run.start_beating()
    run.holds(TRIPPED, 500, "the reset held while the heartbeat became healthy")
    run.plc.write("reset", 0)
    run.wait(50)
    pressed = run.press_reset()
    run.until(STARTING, 0, pressed, "the reset released and pressed again")


@scenario(compiled_only="the runtime zeroes every register before its Modbus server starts")
def a_reset_held_through_power_up_is_no_press(run):
    run.plc.write("reset", 1)
    run.start_beating()
    run.holds(TRIPPED, 500, "the reset held from power-up")


@scenario()
def a_reset_register_holding_anything_but_1_is_no_press(run):
    run.healthy()
    for value in (2, 0xFFFF, 0x0101):
        run.plc.write("reset", value)
        run.wait(50)
        run.plc.write("reset", 0)
        run.holds(TRIPPED, 100, f"the reset register written {value}")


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
def a_feedback_register_holding_anything_but_1_reads_open(run):
    run.running()
    run.plc.write("feedback", 2)
    opened = run.plc.now_ms()
    run.until(STOPPING, 100, opened, "the feedback register written 2")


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


@scenario(compiled_only="it needs two timers to end on the same scan")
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


@scenario()
def a_heartbeat_wrapping_from_65535_to_0_still_beats(run):
    run.running()
    run.stop_beating()
    for i in range(16):
        run.write_heartbeat(0xFFFF if i % 2 == 0 else 0)
        run.holds(RUNNING, BEAT_MS, "the heartbeat alternating 65535 and 0")


def main():
    parser = argparse.ArgumentParser(
        description=__doc__.split("\n\n")[0],
        epilog="The scenarios, one per line, with --list. See the module docstring for more.",
    )
    target = parser.add_mutually_exclusive_group(required=False)
    target.add_argument("--compiled", metavar="LIB", help="the shared library scripts/plc-check.sh builds")
    target.add_argument("--modbus", metavar="HOST:PORT", help="OpenPLC v3's runtime's Modbus TCP server")
    parser.add_argument("--http", metavar="URL", help="with --modbus: the runtime's web interface")
    parser.add_argument("--unit", type=int, default=1, help="with --modbus: the unit ID (default 1)")
    parser.add_argument(
        "--user",
        default=os.environ.get("OPENPLC_USER", "openplc"),
        help="with --modbus: the web interface's user (default $OPENPLC_USER, else OpenPLC's default)",
    )
    parser.add_argument("-k", metavar="WORDS", help="run only scenarios whose names contain WORDS")
    parser.add_argument("--list", action="store_true", help="list the scenarios and exit")
    args = parser.parse_args()

    chosen = [s for s in SCENARIOS if not args.k or args.k in s[0]]
    if args.list:
        for name, _, only in chosen:
            print(name + ("  (compiled only)" if only else ""))
        return 0
    if args.compiled:
        plc = Compiled(args.compiled)
    elif args.modbus:
        if not args.http:
            parser.error("--modbus needs --http, to restart the program before each scenario")
        # OpenPLC's default password, unless $OPENPLC_PASSWORD says otherwise.
        password = os.environ.get("OPENPLC_PASSWORD", "openplc")
        plc = Runtime(args.modbus, args.http, args.user, password, args.unit)
    else:
        parser.error("say --compiled LIB or --modbus HOST:PORT")

    failed = []
    skipped = 0
    try:
        for name, fn, only in chosen:
            if only and not plc.power_up_writes:
                print(f"SKIP {name}: {only}")
                skipped += 1
                continue
            plc.power_up()
            try:
                fn(Run(plc))
            except Failure as e:
                print(f"FAIL {name}: {e}")
                failed.append(name)
            else:
                print(f"ok   {name}")
    finally:
        plc.close()
    passed = len(chosen) - len(failed) - skipped
    print(f"check_trip: {passed} passed, {len(failed)} failed, {skipped} skipped")
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
