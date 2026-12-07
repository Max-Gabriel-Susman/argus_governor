#!/usr/bin/env python3
"""The wire side of scripts/nic-check.sh: QEMU's two igb ports, as TCP
streams, and the kernel's port check on COM1 (docs/nic.md).

    nic-check.py <esp dir>
    sudo nic-check.py --interface IFACE [--no-launch-time]

With --interface it checks a real port instead, the box's, over a cable from
IFACE through a raw socket (so it needs root, or CAP_NET_RAW): steps 3, 2,
4 and 5 below, in that order, since the port's station address is learned
from its first report. Step 4 then expects the I210's launches, unless
--no-launch-time says the port is an 82576 or QEMU's igb. COM1 is the
box's, so it isn't read; the port's last line there should count 100
frames echoed, 5 Syncs answered and 10 frames launched.

It listens on two localhost TCP ports, starts the QEMU image under TCG with
two igb devices whose networks connect to them, and then, for each port:

  1. waits for COM1 to say the port started and its link came up;
  2. sends 100 frames of the test ethertype, 60 to 1514 bytes, at most 8
     outstanding, and checks that each comes back once, in order, with the
     payload as sent and the addresses swapped;
  3. sends 5 PTP Syncs, 200 ms apart, and checks what comes back for each:
     a report of its arrival time, a two-step Sync of the port's own and the
     Follow_Up with that Sync's departure time. Arrival times and departure
     times both rise, each departure is after its arrival, and the guest's
     clock runs at between half and twice the host's;
  4. asks for 10 frames launched 20 ms apart. QEMU's igb has no
     LaunchTime, so in QEMU the port must refuse, saying so. Over a cable
     to an I210, the 10 frames must come back in order, each carrying its
     launch time, those times exactly 20 ms apart, and their arrivals here
     20 ms apart within this machine's own timing (1 ms either way), which
     frames sent as soon as they were queued would be nowhere near;
  5. sends the stop frame and checks the port's last line on COM1;

and that the run ends with the loader's success code.

QEMU's stream network sends each frame as a 4-byte big-endian length and the
frame, with no CRC. The guest's clock is QEMU's virtual clock, which under
TCG follows the host's while the guest runs, so the rate check is loose.
"""

import os
import queue
import re
import socket
import struct
import subprocess
import sys
import threading
import time

ETHERTYPE = 0x88B5
PTP_ETHERTYPE = 0x88F7
PTP_MULTICAST = bytes.fromhex("011b19000000")
SYNC = 0x0
FOLLOW_UP = 0x8
PORTS = 2
ECHOES = 100
WINDOW = 8
SYNCS = 5
SYNC_GAP_S = 0.2
WAIT_S = 20.0
LAUNCHES = 10
LAUNCH_INTERVAL_US = 20_000
LAUNCH_SLACK_NS = 1_000_000
NO_LAUNCH_TIME = 1


def mac(text):
    return bytes(int(part, 16) for part in text.split(":"))


def guest_mac(index):
    return bytes([0x52, 0x54, 0x00, 0x12, 0x34, 0x50 + index])


def checker_mac(index):
    return bytes([0x02, 0, 0, 0, 0, 0x01 + index])


class Fail(Exception):
    pass


class Com1:
    """COM1, from QEMU's standard output, a line at a time."""

    def __init__(self, stream, log):
        self.lines = []
        self.cond = threading.Condition()
        self.closed = False
        self.log = log
        threading.Thread(target=self._read, args=(stream,), daemon=True).start()

    def _read(self, stream):
        for raw in iter(stream.readline, b""):
            self.log.write(raw)
            self.log.flush()
            line = re.sub(rb"\x1b\[[0-9;?]*[a-zA-Z]", b"", raw)
            line = line.replace(b"\r", b"").rstrip(b"\n").decode("utf-8", "replace")
            with self.cond:
                self.lines.append(line)
                self.cond.notify_all()
        with self.cond:
            self.closed = True
            self.cond.notify_all()

    def wait(self, pattern, what, timeout=WAIT_S * 6):
        """The first line matching `pattern`."""
        rx = re.compile(pattern)
        deadline = time.monotonic() + timeout
        seen = 0
        with self.cond:
            while True:
                for line in self.lines[seen:]:
                    m = rx.search(line)
                    if m:
                        return m
                seen = len(self.lines)
                left = deadline - time.monotonic()
                if self.closed or left <= 0:
                    raise Fail(f"COM1 never said {what}")
                self.cond.wait(left)


class Wire:
    """One port's network: frames to and from the guest. `ours` is the
    checker's address and `theirs` the port's, if it's known yet."""

    def __init__(self, listener, index):
        self.index = index
        self.listener = listener
        self.frames = queue.Queue()
        self.conn = None
        self.ours = checker_mac(index)
        self.theirs = guest_mac(index)

    def accept(self, timeout):
        self.listener.settimeout(timeout)
        try:
            self.conn, _ = self.listener.accept()
        except socket.timeout:
            raise Fail(f"QEMU never connected port {self.index}'s network")
        self.conn.settimeout(None)
        threading.Thread(target=self._read, daemon=True).start()

    def _exact(self, n):
        data = b""
        while len(data) < n:
            chunk = self.conn.recv(n - len(data))
            if not chunk:
                raise EOFError
            data += chunk
        return data

    def _read(self):
        try:
            while True:
                (length,) = struct.unpack(">I", self._exact(4))
                frame = self._exact(length)
                self.frames.put((frame, time.monotonic_ns()))
        except (EOFError, OSError):
            self.frames.put(None)

    def send(self, frame):
        self.conn.sendall(struct.pack(">I", len(frame)) + frame)

    def next(self, want, what, timeout=WAIT_S):
        """The next frame `want` accepts, leaving out the ones it doesn't
        (the guest sends nothing else, but a check shouldn't hang on it)."""
        return self.next_timed(want, what, timeout)[0]

    def next_timed(self, want, what, timeout=WAIT_S):
        """As next(), with when the frame arrived here, in monotonic ns."""
        deadline = time.monotonic() + timeout
        while True:
            left = deadline - time.monotonic()
            if left <= 0:
                raise Fail(f"port {self.index}: no {what} within {timeout:.0f} s")
            try:
                item = self.frames.get(timeout=left)
            except queue.Empty:
                continue
            if item is None:
                raise Fail(f"port {self.index}: the network closed while waiting for {what}")
            frame, arrived = item
            got = want(frame)
            if got is not None:
                return got, arrived


class RawWire(Wire):
    """A real port, over a cable from one of this machine's interfaces."""

    ETH_P_ALL = 0x0003
    PACKET_OUTGOING = 4

    def __init__(self, interface):
        self.index = 0
        self.frames = queue.Queue()
        self.sock = socket.socket(socket.AF_PACKET, socket.SOCK_RAW, socket.htons(self.ETH_P_ALL))
        self.sock.bind((interface, 0))
        self.ours = self.sock.getsockname()[4][:6]
        self.theirs = None
        threading.Thread(target=self._read_raw, daemon=True).start()

    def _read_raw(self):
        wanted = (struct.pack(">H", ETHERTYPE), struct.pack(">H", PTP_ETHERTYPE))
        try:
            while True:
                frame, address = self.sock.recvfrom(65536)
                # This machine's own frames come back on a packet socket too.
                if address[2] == self.PACKET_OUTGOING or frame[12:14] not in wanted:
                    continue
                if frame[6:12] == self.ours:
                    continue
                self.frames.put((frame, time.monotonic_ns()))
        except OSError:
            self.frames.put(None)

    def send(self, frame):
        self.sock.send(frame)


def payload(index, number, size):
    """Frame `number`'s payload: its number, then a pattern, `size` bytes in
    all with the Ethernet header."""
    body = struct.pack(">HH", index, number)
    fill = bytes((number * 7 + i) & 0xFF for i in range(size - 14 - len(body)))
    return body + fill


def echo_check(wire):
    i = wire.index
    ours, theirs = wire.ours, wire.theirs
    sizes = [60 + (1514 - 60) * n // (ECHOES - 1) for n in range(ECHOES)]
    frames = [theirs + ours + struct.pack(">H", ETHERTYPE) + payload(i, n, size)
              for n, size in enumerate(sizes)]

    def echo(frame):
        if frame[12:14] != struct.pack(">H", ETHERTYPE) or frame[14:18] == b"rxts":
            return None
        return frame

    sent = 0
    for n in range(ECHOES):
        while sent < ECHOES and sent < n + WINDOW:
            wire.send(frames[sent])
            sent += 1
        got = wire.next(echo, f"echo of frame {n}")
        want = ours + theirs + frames[n][12:]
        if got != want:
            number = struct.unpack(">H", got[16:18])[0] if len(got) >= 18 else None
            raise Fail(
                f"port {i}: echo {n} came back wrong ({len(got)} bytes, frame number {number}, "
                f"{len(want)} expected)")
    print(f"nic-check: port {i}: {ECHOES} frames from 60 to 1514 bytes came back in order")


def ptp_header(message_type, length, source, sequence, control):
    header = bytearray(34)
    header[0] = message_type
    header[1] = 2
    header[2:4] = struct.pack(">H", length)
    header[6] = 0x02 if message_type == SYNC else 0
    header[20:28] = source[:3] + b"\xff\xfe" + source[3:]
    header[28:30] = struct.pack(">H", 1)
    header[30:32] = struct.pack(">H", sequence)
    header[32] = control
    return bytes(header)


def timestamp(body):
    seconds = int.from_bytes(body[0:6], "big")
    nanoseconds = int.from_bytes(body[6:10], "big")
    if nanoseconds >= 1_000_000_000:
        raise Fail(f"a Follow_Up's nanoseconds field is {nanoseconds}")
    return seconds * 1_000_000_000 + nanoseconds


def ptp_check(wire):
    i = wire.index
    ours = wire.ours
    arrivals, departures, sent_at = [], [], []
    guest_sequences = []

    def report(frame):
        if frame[12:14] == struct.pack(">H", ETHERTYPE) and frame[14:18] == b"rxts":
            if wire.theirs is None:
                wire.theirs = frame[6:12]
                print(f"nic-check: port {i}'s address is {wire.theirs.hex(':')}, from its first report")
            theirs = wire.theirs
            if frame[0:6] != ours or frame[6:12] != theirs:
                raise Fail(f"port {i}: a report went to {frame[0:6].hex(':')} from {frame[6:12].hex(':')}")
            return struct.unpack(">HQ", frame[18:28])
        return None

    def ptp(message_type):
        def want(frame):
            if frame[12:14] != struct.pack(">H", PTP_ETHERTYPE):
                return None
            message = frame[14:]
            if message[0] & 0x0F != message_type:
                return None
            if frame[0:6] != PTP_MULTICAST or frame[6:12] != wire.theirs:
                raise Fail(f"port {i}: a PTP message went to {frame[0:6].hex(':')} from {frame[6:12].hex(':')}")
            if message[1] & 0x0F != 2 or struct.unpack(">H", message[2:4])[0] != 44:
                raise Fail(f"port {i}: a PTP message isn't version 2 with length 44")
            return message
        return want

    for n in range(SYNCS):
        sequence = 1000 + n
        sync = (PTP_MULTICAST + ours + struct.pack(">H", PTP_ETHERTYPE)
                + ptp_header(SYNC, 44, ours, sequence, 0) + bytes(10))
        sent_at.append(time.monotonic_ns())
        wire.send(sync)
        got_sequence, arrived = wire.next(report, f"report of Sync {sequence}")
        if got_sequence != sequence:
            raise Fail(f"port {i}: the report names Sync {got_sequence}, not {sequence}")
        theirs_sync = wire.next(ptp(SYNC), f"Sync of its own after Sync {sequence}")
        if not theirs_sync[6] & 0x02:
            raise Fail(f"port {i}: its Sync isn't marked two-step")
        guest_sequence = struct.unpack(">H", theirs_sync[30:32])[0]
        follow_up = wire.next(ptp(FOLLOW_UP), f"Follow_Up after Sync {sequence}")
        if struct.unpack(">H", follow_up[30:32])[0] != guest_sequence:
            raise Fail(f"port {i}: the Follow_Up's sequence number isn't its Sync's")
        departed = timestamp(follow_up[34:44])
        if departed <= arrived:
            raise Fail(f"port {i}: Sync {sequence} arrived at {arrived} ns but its answer left at {departed} ns")
        arrivals.append(arrived)
        departures.append(departed)
        guest_sequences.append(guest_sequence)
        time.sleep(SYNC_GAP_S)

    for name, values in (("arrival", arrivals), ("departure", departures)):
        if any(b <= a for a, b in zip(values, values[1:])):
            raise Fail(f"port {i}: {name} times don't rise: {values}")
    if any(b != (a + 1) & 0xFFFF for a, b in zip(guest_sequences, guest_sequences[1:])):
        raise Fail(f"port {i}: its Syncs' sequence numbers don't count up: {guest_sequences}")
    rate = (arrivals[-1] - arrivals[0]) / (sent_at[-1] - sent_at[0])
    if not 0.5 <= rate <= 2.0:
        raise Fail(f"port {i}: the port's clock ran at {rate:.2f} times the host's")
    print(f"nic-check: port {i}: {SYNCS} Syncs answered with both timestamps; "
          f"its clock ran at {rate:.2f} times the host's")


def launch_check(wire, launch_time):
    """Step 4: launches from an I210, or a refusal from a part without
    LaunchTime."""
    i = wire.index
    request = (wire.theirs + wire.ours + struct.pack(">H", ETHERTYPE) + b"lnch"
               + struct.pack(">BI", LAUNCHES, LAUNCH_INTERVAL_US))
    request += bytes(max(0, 60 - len(request)))

    def answer(frame):
        if frame[12:14] != struct.pack(">H", ETHERTYPE) or frame[0:6] != wire.ours:
            return None
        if frame[14:18] == b"lnno":
            return ("refused", frame[18])
        if frame[14:18] == b"lnat":
            return ("launched", frame[18], struct.unpack(">Q", frame[19:27])[0])
        return None

    wire.send(request)
    if not launch_time:
        got = wire.next(answer, "the answer to a launch request")
        if got != ("refused", NO_LAUNCH_TIME):
            raise Fail(f"port {i}: a part without LaunchTime answered a launch request with {got}, "
                       f"not a refusal saying it has none")
        print(f"nic-check: port {i}: refused launches, having no LaunchTime")
        return
    launched = []
    for n in range(LAUNCHES):
        got, arrived = wire.next_timed(answer, f"launched frame {n}")
        if got[0] == "refused":
            raise Fail(f"port {i}: launches refused with reason {got[1]}")
        if got[1] != n:
            raise Fail(f"port {i}: launched frame {got[1]} came where {n} should")
        launched.append((got[2], arrived))
    interval_ns = LAUNCH_INTERVAL_US * 1000
    for (at_a, seen_a), (at_b, seen_b) in zip(launched, launched[1:]):
        if at_b - at_a != interval_ns:
            raise Fail(f"port {i}: launches set {at_b - at_a} ns apart, not {interval_ns}")
        if abs((seen_b - seen_a) - interval_ns) > LAUNCH_SLACK_NS:
            raise Fail(f"port {i}: launched frames arrived {seen_b - seen_a} ns apart, "
                       f"not {interval_ns} within {LAUNCH_SLACK_NS}")
    gaps = [b[1] - a[1] for a, b in zip(launched, launched[1:])]
    print(f"nic-check: port {i}: {LAUNCHES} frames launched {LAUNCH_INTERVAL_US // 1000} ms apart; "
          f"arrival gaps here from {min(gaps)} to {max(gaps)} ns")


def stop_frame(wire):
    return wire.theirs + wire.ours + struct.pack(">H", ETHERTYPE) + b"stop" + bytes(42)


def over_cable(interface, launch_time):
    try:
        wire = RawWire(interface)
    except (OSError, PermissionError) as problem:
        print(f"nic-check: can't open a raw socket on {interface}: {problem} (it needs root)", file=sys.stderr)
        return 2
    try:
        ptp_check(wire)
        echo_check(wire)
        launch_check(wire, launch_time)
        wire.send(stop_frame(wire))
    except Fail as problem:
        print(f"nic-check: FAIL: {problem}", file=sys.stderr)
        return 1
    launched = LAUNCHES if launch_time else 0
    print("nic-check: PASS over the cable; COM1's last line for the port should count "
          f"{ECHOES} frames echoed, {SYNCS} Syncs answered and {launched} launched")
    return 0


def main():
    if len(sys.argv) in (3, 4) and sys.argv[1] == "--interface":
        if len(sys.argv) == 4 and sys.argv[3] != "--no-launch-time":
            print(f"nic-check: {sys.argv[3]}: the only option after the interface is --no-launch-time",
                  file=sys.stderr)
            return 2
        return over_cable(sys.argv[2], launch_time=len(sys.argv) == 3)
    if len(sys.argv) != 2 or sys.argv[1].startswith("--"):
        print("usage: nic-check.py <esp dir> | --interface IFACE [--no-launch-time]", file=sys.stderr)
        return 2
    esp = sys.argv[1]
    here = os.path.dirname(os.path.abspath(__file__))
    work = os.environ.get("NIC_CHECK_WORK", ".")

    listeners = []
    for _ in range(PORTS):
        s = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        s.bind(("127.0.0.1", 0))
        s.listen(1)
        listeners.append(s)
    wires = [Wire(s, i) for i, s in enumerate(listeners)]

    args = ["-fw_cfg", "name=opt/governor/nic,string=reflect"]
    for i, s in enumerate(listeners):
        port = s.getsockname()[1]
        args += [
            "-device", f"pcie-root-port,id=rp{i},chassis={i + 1},slot={i + 1}",
            "-netdev", f"stream,id=n{i},server=off,addr.type=inet,addr.host=127.0.0.1,addr.port={port}",
            "-device", f"igb,netdev=n{i},mac={guest_mac(i).hex(':')},bus=rp{i},romfile=",
        ]
    env = dict(os.environ, QEMU_TIMEOUT=os.environ.get("QEMU_TIMEOUT", "300"))
    qemu = subprocess.Popen(
        [os.path.join(here, "qemu-run.sh"), "--tcg", esp, *args],
        stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, env=env)
    log = open(os.path.join(work, "com1.raw"), "wb")
    com1 = Com1(qemu.stdout, log)

    try:
        for wire in wires:
            wire.accept(WAIT_S)
        for i in range(PORTS):
            m = com1.wait(rf"^Port {i}: (.*) at ([0-9a-f:.]+), address ([0-9a-f:]+), (\d+) queues",
                          f"port {i} started")
            if mac(m.group(3)) != guest_mac(i):
                raise Fail(f"port {i} has address {m.group(3)}, not {guest_mac(i).hex(':')}")
            print(f"nic-check: port {i}: {m.group(1)} at {m.group(2)}, address {m.group(3)}")
        for i in range(PORTS):
            com1.wait(rf"^Port {i}: link up at 1000 Mb/s", f"port {i}'s link came up")
        for wire in wires:
            echo_check(wire)
            ptp_check(wire)
            launch_check(wire, launch_time=False)
        for wire in wires:
            i = wire.index
            wire.send(stop_frame(wire))
            m = com1.wait(
                rf"^Port {i} stopped: echoed (\d+) frames, answered (\d+) PTP Syncs with both timestamps, dropped (\d+), launched (\d+)",
                f"port {i} stopped")
            counts = tuple(int(g) for g in m.groups())
            if counts != (ECHOES, SYNCS, 0, 0):
                raise Fail(f"port {i}'s last line counts {counts}, not ({ECHOES}, {SYNCS}, 0, 0)")
        status = qemu.wait(timeout=WAIT_S * 3)
        if status != 0:
            raise Fail(f"qemu-run.sh ended with status {status}")
    except Fail as problem:
        print(f"nic-check: FAIL: {problem}", file=sys.stderr)
        print("--- COM1, the last lines:", file=sys.stderr)
        for line in com1.lines[-20:]:
            print(line, file=sys.stderr)
        return 1
    except subprocess.TimeoutExpired:
        print("nic-check: FAIL: the run didn't end after the ports stopped", file=sys.stderr)
        return 1
    finally:
        if qemu.poll() is None:
            qemu.kill()
            qemu.wait()
    print("nic-check: PASS")
    return 0


if __name__ == "__main__":
    sys.exit(main())
