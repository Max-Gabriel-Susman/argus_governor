"""An independent DNP3 master against the gateway's outstation, for
scripts/dnp3-check.sh: opendnp3's master, through the yadnp3 package's
Python bindings, which share no code with the outstation in crates/dnp3.

It connects to the gateway (--connect PORT, for the gateway's listener),
waits for the gateway to connect (--listen PORT, for --dnp3 dial:), or
makes a serial line of two pseudo-terminals joined here and writes the
gateway's end's path to a file (--serial FILE, for --dnp3 DEVICE), then
waits for FILE.open, which says the gateway has its end open, lets
opendnp3 do what a master does on its own (an integrity poll, enabling
unsolicited responses, clearing the restart indication, confirming every
response that asks for it), and after --seconds checks what it got against
the point map in crates/gateway/src/dnp3.rs:

    analog inputs 0 output (W), 1 output (var), 2 state of charge
    (permille), 3 and 4 the lease's setpoints (offline with no lease),
    5 the store's backlog; binary input 0 the lease in force; counter 0
    the samples lost

The gateway runs its own simulated node with no lease, so the lease is
never in force here.

    .venv/bin/python -I scripts/dnp3-master.py --connect 20000 --seconds 12
"""

import argparse
import os
import select
import sys
import threading
import time
import tty

import opendnp3 as dnp3

# The flag bits of DNP3's point flags.
ONLINE = 0x01
RESTART = 0x02


def flags_of(value):
    """The flags octet of a measurement, whatever the bindings call it."""
    flags = value.flags
    return int(flags.value if hasattr(flags, "value") else flags)


class Collector(dnp3.ISOEHandler):
    """Every measurement the master reports, by kind, and whether each
    fragment was unsolicited."""

    def __init__(self):
        super().__init__()
        self.lock = threading.Lock()
        self.static = {}
        self.events = []
        self.unsolicited_with_events = 0
        self._unsolicited = False
        self._events_in_fragment = 0

    def BeginFragment(self, info):
        self._unsolicited = info.unsolicited
        self._events_in_fragment = 0

    def EndFragment(self, info):
        if self._unsolicited and self._events_in_fragment > 0:
            with self.lock:
                self.unsolicited_with_events += 1

    def Process(self, info, values):
        kind = type(values[0]).__name__ if len(values) else None
        with self.lock:
            for item in values:
                value = item.value
                entry = (
                    kind,
                    int(item.index),
                    value.value,
                    flags_of(value),
                    int(value.time.value),
                )
                if info.isEventVariation:
                    self.events.append(entry)
                    self._events_in_fragment += 1
                else:
                    self.static[(kind, int(item.index))] = entry


class Application(dnp3.IMasterApplication):
    """Keeps the last internal indications the outstation sent."""

    def __init__(self):
        super().__init__()
        self.restart = None
        self.overflow = None
        self.seen = 0

    def OnReceiveIIN(self, iin):
        self.restart = iin.IsSet(dnp3.IINBit.DEVICE_RESTART)
        self.overflow = iin.IsSet(dnp3.IINBit.EVENT_BUFFER_OVERFLOW)
        self.seen += 1

    def AssignClassDuringStartup(self):
        return False

    def OnTaskStart(self, task_type, task_id):
        pass

    def OnTaskComplete(self, info):
        pass

    def OnOpen(self):
        pass

    def OnClose(self):
        pass


class Listener(dnp3.IChannelListener):
    def __init__(self):
        super().__init__()

    def OnStateChange(self, state):
        print(f"dnp3-master: channel {state}", flush=True)


def serial_line(path_file):
    """Two pseudo-terminals joined into one serial line: the path of the
    gateway's end goes in `path_file`, and the master's end's path comes
    back. A thread copies octets between them for as long as the process
    runs; both ends stay open here, so neither hangs up while the gateway
    and the master open and reopen theirs."""
    ends = []
    for _ in range(2):
        control, device = os.openpty()
        tty.setraw(device)
        ends.append((control, device, os.ttyname(device)))
    (a, _, gateway_path), (b, _, master_path) = ends

    def relay():
        while True:
            ready, _, _ = select.select([a, b], [], [])
            for fd in ready:
                try:
                    data = os.read(fd, 4096)
                except OSError:
                    # Nobody has the other end open yet.
                    time.sleep(0.05)
                    continue
                os.write(b if fd == a else a, data)

    threading.Thread(target=relay, daemon=True).start()
    with open(path_file, "w", encoding="ascii") as f:
        f.write(gateway_path + "\n")
    # The gateway throws away whatever is waiting when it opens its end,
    # as it should, so a request sent before that would be lost and the
    # check would spend its time on the master's retry.
    while not os.path.exists(path_file + ".open"):
        time.sleep(0.1)
    return master_path


def check(collector, application, seconds):
    """What went wrong, as lines: none if everything checked out."""
    problems = []
    with collector.lock:
        static = dict(collector.static)
        events = list(collector.events)
        unsolicited = collector.unsolicited_with_events

    for index in range(6):
        if ("IndexedAnalog", index) not in static:
            problems.append(f"no current value for analog input {index}")
    for kind in ("IndexedBinary", "IndexedCounter"):
        if (kind, 0) not in static:
            problems.append(f"no current value for {kind} 0")

    analog = [e for e in events if e[0] == "IndexedAnalog"]
    by_index = {i: [e for e in analog if e[1] == i] for i in range(6)}
    # The simulated battery's state of charge, once it has been read: the
    # first sample, taken before that, says 0.
    if by_index[2] and by_index[2][-1][2] != 500.0:
        problems.append(f"state of charge {by_index[2][-1][2]}, not the simulated 500 permille")
    records = len(by_index[0])
    # A sample a second; allow for the time it takes to connect and for
    # the last records to be in flight when the time is up.
    if records < seconds - 6:
        problems.append(f"{records} records' events in {seconds} s, expected at least {seconds - 6}")
    for index in range(1, 5):
        if len(by_index[index]) != records:
            problems.append(
                f"analog input {index} has {len(by_index[index])} events and output {records}: records went out in part"
            )
    if by_index[5]:
        problems.append("the backlog made events: it should be a current value only")
    times = [e[4] for e in by_index[0]]
    if any(b <= a for a, b in zip(times, times[1:])):
        problems.append("the records' times aren't strictly increasing: a record came twice or out of order")
    now_ms = time.time() * 1000
    if times and not all(abs(now_ms - t) < 120_000 + seconds * 1000 for t in times):
        problems.append("a record's time is more than two minutes from the clock")
    for e in by_index[0] + by_index[1] + by_index[2]:
        if not e[3] & ONLINE:
            problems.append(f"analog input {e[1]} is offline in an event")
            break
    for e in by_index[3] + by_index[4]:
        if e[3] & ONLINE:
            problems.append("a lease setpoint is online, with no lease in force")
            break
    lease = [e for e in events if e[0] == "IndexedBinary"]
    if any(e[2] for e in lease):
        problems.append("the lease went into force, with no lease sent")
    # A second's hold for class 2 makes one every second or two.
    if unsolicited < 3:
        problems.append(f"{unsolicited} unsolicited responses carried events, expected at least 3")
    if application.seen == 0:
        problems.append("no response at all")
    elif application.restart:
        problems.append("the restart indication is still set: the master's clear didn't take")
    if application.overflow:
        problems.append("the event buffer overflowed")

    print(
        f"dnp3-master: {records} records, {len(events)} events, "
        f"{unsolicited} unsolicited responses with events, "
        f"{len(static)} current values, restart cleared: {application.restart is False}",
        flush=True,
    )
    return problems


def main():
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    where = parser.add_mutually_exclusive_group(required=True)
    where.add_argument("--connect", type=int, metavar="PORT", help="connect to the gateway on 127.0.0.1")
    where.add_argument("--listen", type=int, metavar="PORT", help="wait for the gateway on 127.0.0.1")
    where.add_argument("--serial", metavar="FILE", help="make a serial line, its gateway end's path in FILE")
    parser.add_argument("--seconds", type=int, default=12)
    parser.add_argument("--outstation", type=int, default=1024, help="the outstation's link address")
    parser.add_argument("--master", type=int, default=1, help="this master's link address")
    args = parser.parse_args()

    manager = dnp3.DNP3Manager(1)
    levels = dnp3.LogLevels(0)
    if args.connect is not None:
        channel = manager.AddTCPClient(
            "client",
            levels,
            dnp3.ChannelRetry.Default(),
            [dnp3.IPEndpoint("127.0.0.1", args.connect)],
            "0.0.0.0",
            Listener(),
        )
    elif args.serial is not None:
        settings = dnp3.SerialSettings()
        settings.deviceName = serial_line(args.serial)
        settings.baud = 19200
        settings.dataBits = 8
        settings.stopBits = dnp3.StopBits.One
        settings.parity = getattr(dnp3.Parity, "None")
        settings.flowType = getattr(dnp3.FlowControl, "None")
        channel = manager.AddSerial("serial", levels, dnp3.ChannelRetry.Default(), settings, Listener())
    else:
        channel = manager.AddTCPServer(
            "server",
            levels,
            dnp3.ServerAcceptMode.CloseExisting,
            dnp3.IPEndpoint("127.0.0.1", args.listen),
            Listener(),
        )
    config = dnp3.MasterStackConfig()
    config.link.LocalAddr = args.master
    config.link.RemoteAddr = args.outstation
    collector = Collector()
    application = Application()
    master = channel.AddMaster("master", collector, application, config)
    master.Enable()
    time.sleep(args.seconds)
    problems = check(collector, application, args.seconds)
    manager.Shutdown()
    for problem in problems:
        print(f"dnp3-master: {problem}", file=sys.stderr, flush=True)
    return 1 if problems else 0


if __name__ == "__main__":
    sys.exit(main())
