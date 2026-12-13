#!/usr/bin/env python3
"""The Opta's soak: Modbus TCP and Modbus RTU at the same time, for 2.5
hours within one boot, with the Modbus error counters logged.

    .venv/bin/python plc/soak.py --rtu /dev/serial/by-id/... [--host 10.98.0.10] [--duration 9000]

scripts/plc-check.sh soak runs it. It talks Modbus TCP to the Opta on the
field network (--host, --port) and Modbus RTU on its RS-485 port through
the workstation's USB adapter (--rtu DEVICE; --rtu-tcp HOST:PORT talks RTU
framed on a TCP stream instead, which is how plc/standin.py serves it).
In order:

1. Checks the register map over each, with plc/bench.py's map check, the
   one that passes on the stand-in.
2. Writes a token to holding register 1, a word no variable uses, which
   keeps what is written until the program restarts (docs/register-map.md).
   Every reading on either transport checks it, so the token still there
   at the end shows the whole run was one boot.
3. For --duration seconds (9000, 2.5 hours, by default), in two threads:
   over TCP, writes the heartbeat to holding register 0 with function 16
   and reads holding registers 0 to 19 every 100 ms (the count passes
   32767, which the program's INT reads as -32768 next, about 55 minutes
   in, and wraps from 65535 to 0 at about 1 hour 49 minutes, so a full run
   rides through both); over RTU, reads them every --rtu-period
   seconds (0.2 by default). Each transport counts its requests, answers,
   exceptions and requests with no answer, and the longest it went without
   an answer. Every minute it logs those counts and, over RTU, the
   server's own counters (function 8, diagnostics, sub-functions 11 to 18)
   if it keeps them. It logs each change it reads to the state, the relays
   and the feedback, and counts the relays' changes. If the board answers
   coil 3 (relay 4, the Opta's O4, the missing-pulse output), it reads it
   once a second and counts its changes too.
4. Reads the token over each once more (the heartbeat has stopped, so the
   trip will stop too, and only the token counts now), checks the register
   map over each again, and prints a summary.

It fails the run, and exits 1, for any of these: a map check that doesn't
match; the token gone or changed on either transport; either transport
without an answer for more than 5 s; the trip leaving RUNNING once it got
there (the heartbeat is the only thing that should keep it there, so this
says the heartbeat didn't arrive); or a run cut short. Everything printed
also goes to a log under target/plc-soak/.

It doesn't press the USER button: get the trip to RUNNING before or during
the run (docs/opta.md, "The acceptance test"). It never cycles the trip's
relays itself; with the missing-pulse output built in, relay 4 cycles
every 10 s for the whole run. Readings show order, not timing, as for
plc/bench.py. Needs pymodbus, and pyserial for --rtu, as pinned in
sim/battery/requirements.txt.
"""

import argparse
import datetime
import logging
import os
import random
import sys
import threading
import time

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
import bench  # noqa: E402

TOKEN = 1  # holding register 1, %MW1, which no variable uses
STATE, RELAY1, RELAY2, FEEDBACK = 16, 17, 18, 19
WATCHED = (STATE, RELAY1, RELAY2, FEEDBACK)
RUNNING = 2
PULSE_COIL = 3  # %QX0.3, relay 4, the Opta's O4
ACCEPTANCE_S = 9000
SILENCE_S = 5.0
REPORT_S = 60.0
TCP_PERIOD_S = 0.1
COIL_PERIOD_S = 1.0
# Function 8's counters, by sub-function, as the Modbus serial line
# specification names them.
DIAG = (('bus messages', 'diag_read_bus_message_count'),
        ('bus communication errors', 'diag_read_bus_comm_error_count'),
        ('exception responses', 'diag_read_bus_exception_error_count'),
        ('server messages', 'diag_read_device_message_count'),
        ('server no responses', 'diag_read_device_no_response_count'),
        ('server NAKs', 'diag_read_device_nak_count'),
        ('server busy', 'diag_read_device_busy_count'),
        ('character overruns', 'diag_read_bus_char_overrun_count'))


class Link:
    """One transport's client and its counts. Not thread-safe by itself:
    each link is used by one thread, and the counts are read under the
    soak's lock."""

    def __init__(self, name, client, unit, clock=time.monotonic):
        self.name = name
        self.client = client
        self.unit = unit
        self.clock = clock
        self.requests = self.answered = self.exceptions = self.no_answer = 0
        self.last_answer = clock()
        self.longest_silence = 0.0
        self.silent_since = None

    def call(self, method, *args, **kwargs):
        """One request: the response, or None when none came. Counts it."""
        from pymodbus.exceptions import ModbusException

        self.requests += 1
        try:
            r = getattr(self.client, method)(*args, device_id=self.unit, **kwargs)
        except ModbusException:
            self.no_answer += 1
            self.silence()
            return None
        now = self.clock()
        self.longest_silence = max(self.longest_silence, now - self.last_answer)
        self.last_answer = now
        self.silent_since = None
        self.answered += 1
        if r.isError():
            self.exceptions += 1
        return r

    def silence(self):
        now = self.clock()
        self.longest_silence = max(self.longest_silence, now - self.last_answer)
        if self.silent_since is None:
            self.silent_since = self.last_answer

    def read_block(self):
        r = self.call('read_holding_registers', 0, count=bench.HOLDING_COUNT)
        if r is None or r.isError():
            return None
        return list(r.registers)

    def counts(self):
        return (f'{self.name}: requests {self.requests}, answered {self.answered}, exceptions {self.exceptions}, '
                f'no answer {self.no_answer}, longest without an answer {self.longest_silence:.1f} s')


class Soak:
    """What both threads see: the token, the readings and the problems."""

    def __init__(self, out, token, clock=time.monotonic):
        self.out = out
        self.token = token
        self.clock = clock
        self.lock = threading.Lock()
        self.problems = []
        self.last = {}
        self.token_lost = set()
        self.reached_running = False
        self.left_running = 0
        self.changes = {RELAY1: 0, RELAY2: 0}
        self.pulse = None  # coil 3 as last read, when the board answers it
        self.pulse_changes = 0
        self.silent_reported = {}

    def problem(self, text):
        self.problems.append(text)
        self.out(f'soak: PROBLEM: {text}')

    def seen(self, link, values):
        """One reading of holding registers 0 to 19 on `link`."""
        self.check_token(link, values)
        with self.lock:
            last = self.last.get(link.name)
            if last is None:
                self.out(f'{link.name}: first reading: '
                         + ', '.join(bench.describe(a, values[a]) for a in WATCHED))
            else:
                for a in WATCHED:
                    if values[a] != last[a]:
                        self.out(f'{link.name}: {bench.describe(a, last[a])} -> {bench.describe(a, values[a])}')
                if link.name == 'tcp':
                    for a in self.changes:
                        if values[a] != last[a]:
                            self.changes[a] += 1
                    if last[STATE] == RUNNING and values[STATE] != RUNNING and self.reached_running:
                        self.left_running += 1
                        self.problem(f'the trip left RUNNING for {bench.STATES.get(values[STATE], values[STATE])}, '
                                     'read over tcp: the heartbeat didn\'t keep it there')
            if link.name == 'tcp' and values[STATE] == RUNNING and not self.reached_running:
                self.reached_running = True
                self.out('soak: the trip is RUNNING; leaving it from now on is a problem')
            self.last[link.name] = values

    def check_token(self, link, values):
        """The token alone, for the readings after the heartbeat stops."""
        with self.lock:
            if values[TOKEN] != self.token and link.name not in self.token_lost:
                self.token_lost.add(link.name)
                self.problem(f'holding register 1 read {values[TOKEN]} over {link.name}, not the token {self.token}: '
                             'the program restarted, or something wrote it')

    def check_silence(self, link):
        """A problem, once per gap, when `link` has gone SILENCE_S without an answer."""
        with self.lock:
            since = link.silent_since
            if since is None:
                self.silent_reported.pop(link.name, None)
                return
            gap = self.clock() - since
            if gap > SILENCE_S and self.silent_reported.get(link.name) != since:
                self.silent_reported[link.name] = since
                self.problem(f'no answer over {link.name} for more than {SILENCE_S:.0f} s')

    def coil(self, bit):
        with self.lock:
            if self.pulse is not None and bit != self.pulse:
                self.pulse_changes += 1
            self.pulse = bit

    def cycles(self):
        text = f'relay 1 changed {times(self.changes[RELAY1])}, relay 2 {times(self.changes[RELAY2])}'
        if self.pulse is not None:
            text += f', relay 4 {times(self.pulse_changes)}'
        return text


def ask_coil(link):
    from pymodbus.exceptions import ModbusException

    try:
        return link.client.read_coils(PULSE_COIL, count=1, device_id=link.unit)
    except ModbusException:
        return None


def times(n):
    return 'once' if n == 1 else f'{n} times'


def read_diag(link):
    """Function 8's counters over `link`, as text, or None if the server keeps none."""
    parts = []
    for name, method in DIAG:
        r = link.call(method)
        if r is None or r.isError():
            return None
        parts.append(f'{name} {r.message}')
    return ', '.join(parts)


def tcp_loop(soak, link, end, stop, sleep=time.sleep):
    """The node's part: the heartbeat and the poll every 100 ms, and coil 3
    once a second if it answered."""
    beat = 0
    nxt = soak.clock()
    next_coil = nxt
    while soak.clock() < end and not stop.is_set():
        beat = (beat + 1) % 65536
        link.call('write_registers', bench.HEARTBEAT, [beat])
        values = link.read_block()
        if values is not None:
            soak.seen(link, values)
        if soak.pulse is not None and soak.clock() >= next_coil:
            next_coil += COIL_PERIOD_S
            r = link.call('read_coils', PULSE_COIL, count=1)
            if r is not None and not r.isError():
                soak.coil(bool(r.bits[0]))
        soak.check_silence(link)
        nxt += TCP_PERIOD_S
        wait = nxt - soak.clock()
        if wait > 0:
            sleep(wait)


def rtu_loop(soak, link, end, stop, period, diag, sleep=time.sleep):
    """The RTU poll, and function 8's counters every minute when the
    server keeps them: this thread owns the RTU link, so it asks."""
    nxt = soak.clock()
    next_diag = nxt + REPORT_S
    while soak.clock() < end and not stop.is_set():
        values = link.read_block()
        if values is not None:
            soak.seen(link, values)
        if diag and soak.clock() >= next_diag:
            next_diag += REPORT_S
            soak.out(f'counts: rtu server: {read_diag(link)}')
        soak.check_silence(link)
        nxt += period
        wait = nxt - soak.clock()
        if wait > 0:
            sleep(wait)


def run(soak, tcp, rtu, duration, rtu_period, diag, stop=None):
    """Steps 3 of the docstring: both loops for `duration` seconds, with a
    report every minute. Returns the seconds it ran."""
    stop = stop or threading.Event()
    start = soak.clock()
    end = start + duration
    threads = [threading.Thread(target=tcp_loop, args=(soak, tcp, end, stop), daemon=True),
               threading.Thread(target=rtu_loop, args=(soak, rtu, end, stop, rtu_period, diag), daemon=True)]
    for t in threads:
        t.start()
    next_report = start + REPORT_S
    try:
        while any(t.is_alive() for t in threads):
            for t in threads:
                t.join(min(1.0, max(0.0, next_report - soak.clock())))
            if soak.clock() >= next_report and any(t.is_alive() for t in threads):
                next_report += REPORT_S
                report(soak, tcp, rtu)
    except KeyboardInterrupt:
        stop.set()
        for t in threads:
            t.join(5)
        soak.out('soak: stopped with Ctrl-C')
    return soak.clock() - start


def report(soak, tcp, rtu):
    with soak.lock:
        lines = [tcp.counts(), rtu.counts(), soak.cycles()]
    for line in lines:
        soak.out(f'counts: {line}')


def parse_args(argv):
    p = argparse.ArgumentParser(
        description='Soak the Opta over Modbus TCP and RTU at once, within one boot.',
        epilog='See the module docstring for what it checks and when it fails.')
    bench.add_transport_args(p)
    p.add_argument('--duration', type=float, default=ACCEPTANCE_S,
                   help=f'seconds to run (default {ACCEPTANCE_S}, the acceptance test\'s 2.5 hours)')
    p.add_argument('--rtu-period', type=float, default=0.2, help='seconds between RTU polls (default 0.2)')
    p.add_argument('--token', type=int, help='the token for holding register 1 (default: random, 1 to 65535)')
    p.add_argument('--log-dir', default=os.path.join(bench.ROOT, 'target', 'plc-soak'),
                   help='where the log goes (default target/plc-soak/)')
    args = p.parse_args(argv)
    if bool(args.rtu) == bool(args.rtu_tcp):
        p.error('say where RTU is: --rtu DEVICE or --rtu-tcp HOST:PORT, one of them')
    if args.token is not None and not 0 < args.token < 65536:
        p.error('--token is 1 to 65535')
    if args.duration <= 0 or args.rtu_period <= 0:
        p.error('--duration and --rtu-period are seconds, more than 0')
    return args


def main(argv=None):
    args = parse_args(argv)
    logging.getLogger('pymodbus').setLevel(logging.CRITICAL)

    tcp_args = argparse.Namespace(**{**vars(args), 'rtu': None, 'rtu_tcp': None})
    token = args.token or random.randint(1, 65535)
    os.makedirs(args.log_dir, exist_ok=True)
    path = os.path.join(args.log_dir, datetime.datetime.now().strftime('soak-%Y%m%d-%H%M%S.log'))
    with open(path, 'a', encoding='utf-8') as log:
        out = bench.Out(log)
        out(f'soak: tcp is {bench.describe_transport(tcp_args)}; rtu is {bench.describe_transport(args)}')
        out(f'soak: {args.duration:.0f} s; logging to {path}')
        out(f'soak: {bench.NOTE}')
        if args.duration < ACCEPTANCE_S:
            out(f'soak: shorter than the acceptance test\'s {ACCEPTANCE_S} s, so it can\'t pass it')
        clients = {'tcp': bench.make_client(tcp_args), 'rtu': bench.make_client(args)}
        for name, client in clients.items():
            if not client.connect():
                out(f'soak: no connection over {name} to {bench.endpoint(tcp_args if name == "tcp" else args)}')
                for c in clients.values():
                    c.close()
                return 1
        try:
            return soak_with(out, Link('tcp', clients['tcp'], args.unit), Link('rtu', clients['rtu'], args.unit),
                             token, args.duration, args.rtu_period)
        finally:
            for c in clients.values():
                c.close()


def soak_with(out, tcp, rtu, token, duration, rtu_period):
    """Steps 1 to 4 on two connected links; returns the exit status."""
    soak = Soak(out, token)
    for link in (tcp, rtu):
        out(f'soak: the map over {link.name}')
        if bench.check_map(link.client, link.unit, out):
            soak.problem(f'the map check over {link.name} didn\'t match')
    w = tcp.call('write_registers', TOKEN, [token])
    if w is None or w.isError():
        soak.problem('the token\'s write to holding register 1 got no answer or an exception')
    else:
        out(f'soak: token {token} in holding register 1')
    # Asked on the client itself, so a board that refuses it doesn't count
    # an exception against the link.
    r = ask_coil(tcp)
    if r is not None and not r.isError():
        soak.pulse = bool(r.bits[0])
        out('soak: coil 3 (relay 4, O4) answers, so its changes are counted')
    else:
        out('soak: coil 3 (relay 4, O4) doesn\'t answer, so relay 4\'s changes are counted on the board, not here')
    diag = read_diag(rtu)
    out(f'soak: rtu server counters at the start: {diag}' if diag
        else 'soak: the rtu server keeps no function 8 counters, or doesn\'t answer for them')
    ran = run(soak, tcp, rtu, duration, rtu_period, diag)
    # The heartbeat has stopped, so the trip will stop too: from here only
    # the token counts.
    for link in (tcp, rtu):
        values = link.read_block()
        if values is None:
            soak.problem(f'no last reading over {link.name}')
        else:
            soak.check_token(link, values)
    report(soak, tcp, rtu)
    if diag:
        out(f'soak: rtu server counters at the end: {read_diag(rtu)}')
    for link in (tcp, rtu):
        out(f'soak: the map over {link.name}, again')
        if bench.check_map(link.client, link.unit, out):
            soak.problem(f'the map check over {link.name} at the end didn\'t match')
    if ran < duration - 1:
        soak.problem(f'it ran {ran:.0f} s of {duration:.0f}')
    if not soak.reached_running:
        out('soak: the trip never reached RUNNING, so the heartbeat\'s delivery wasn\'t tested')
    if soak.problems:
        out(f'soak: FAIL after {ran:.0f} s, {len(soak.problems)} problem(s): ' + '; '.join(soak.problems))
        return 1
    short = '' if duration >= ACCEPTANCE_S else f', but shorter than the acceptance test\'s {ACCEPTANCE_S} s'
    out(f'soak: passed: {ran:.0f} s within one boot (token {token} held on both), '
        f'{soak.cycles()}, both maps matched{short}')
    return 0


if __name__ == '__main__':
    sys.exit(main())
