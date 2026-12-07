#!/usr/bin/env python3
"""A simulated PLC on Modbus TCP, for scripts/field-net-check.sh.

It answers only what the node asks of the PLC in a cycle (docs/register-map.md,
"The PLC's trip"): a write of the heartbeat, holding register 0, and a read
of the state block, holding registers 16 to 19, which it gives as RUNNING
with relay 1, relay 2 and the feedback all on. Anything else gets exception
1 or 2. There is no trip program behind it: it is simulated, and only shows
that the node's requests reach the PLC's address on the field network and
its replies come back. plc/standin.py is the stand-in with the real program,
for the drills that need one.

    python3 -I scripts/field-net-plc.py --listen 127.0.0.1:1502 --unit 1

Once every --status-ms (1000 by default) it prints

    plc_sim t_ms=3000 connects=1 requests=58 beats=29 beat_age_ms=40

(one line): the connections taken in all, the requests answered, the
heartbeat writes that changed the register, and how long since the last
one, or none before the first. It needs only Python's standard library,
listens only on a loopback address, and runs until stopped.
"""

import argparse
import asyncio
import ipaddress
import struct
import sys
import time

STATE_BLOCK = 16
# RUNNING (2), relay 1, relay 2 and the contactor's feedback.
STATE = (2, 1, 1, 1)


class Plc:
    def __init__(self, unit):
        self.unit = unit
        self.registers = [0] * 20
        self.registers[STATE_BLOCK:STATE_BLOCK + len(STATE)] = STATE
        self.started = time.monotonic()
        self.connects = 0
        self.requests = 0
        self.beats = 0
        self.beat_at = None

    def write(self, address, values):
        if address != 0 or len(values) != 1:
            return False
        if values[0] != self.registers[0]:
            self.beats += 1
            self.beat_at = time.monotonic()
        self.registers[0] = values[0]
        return True

    def answer(self, unit, pdu):
        """The reply PDU to request `pdu`, or None to stay silent."""
        if unit != self.unit or not pdu:
            return None
        function = pdu[0]

        def exception(code):
            return bytes((function | 0x80, code))

        if function == 3 and len(pdu) == 5:
            address, count = struct.unpack('>HH', pdu[1:])
            if count < 1 or count > 125 or address + count > len(self.registers):
                return exception(2)
            words = self.registers[address:address + count]
            return bytes((3, 2 * count)) + struct.pack(f'>{count}H', *words)
        if function == 6 and len(pdu) == 5:
            address, value = struct.unpack('>HH', pdu[1:])
            return pdu if self.write(address, [value]) else exception(2)
        if function == 16 and len(pdu) >= 6:
            address, count, length = struct.unpack('>HHB', pdu[1:6])
            if length != 2 * count or len(pdu) != 6 + length:
                return exception(3)
            values = list(struct.unpack(f'>{count}H', pdu[6:]))
            return pdu[:5] if self.write(address, values) else exception(2)
        return exception(1)

    async def serve(self, reader, writer):
        self.connects += 1
        try:
            while True:
                header = await reader.readexactly(7)
                transaction, protocol, length, unit = struct.unpack('>HHHB', header)
                if protocol != 0 or length < 2 or length > 254:
                    break
                pdu = await reader.readexactly(length - 1)
                reply = self.answer(unit, pdu)
                if reply is None:
                    continue
                self.requests += 1
                writer.write(struct.pack('>HHHB', transaction, 0, len(reply) + 1, unit) + reply)
                await writer.drain()
        except (asyncio.IncompleteReadError, ConnectionError):
            pass
        finally:
            writer.close()

    def status(self):
        now = time.monotonic()
        age = 'none' if self.beat_at is None else str(int((now - self.beat_at) * 1000))
        return (f'plc_sim t_ms={int((now - self.started) * 1000)} connects={self.connects} '
                f'requests={self.requests} beats={self.beats} beat_age_ms={age}')


def parse_listen(text):
    host, _, port = text.rpartition(':')
    if not ipaddress.ip_address(host).is_loopback:
        raise argparse.ArgumentTypeError(f'{host} is not a loopback address')
    return host, int(port)


async def main():
    p = argparse.ArgumentParser(description='A simulated PLC on Modbus TCP, for the field network check.')
    p.add_argument('--listen', type=parse_listen, required=True, metavar='HOST:PORT',
                   help='the loopback address and port to listen on')
    p.add_argument('--unit', type=int, default=1, help='the unit id it answers to (default 1)')
    p.add_argument('--status-ms', type=int, default=1000, help='how often to print the status line (default 1000)')
    args = p.parse_args()
    plc = Plc(args.unit)
    host, port = args.listen
    server = await asyncio.start_server(plc.serve, host, port)
    print(f'plc_sim serving Modbus TCP on {host}:{port}, unit {args.unit} (simulated)', flush=True)
    async with server:
        while True:
            await asyncio.sleep(args.status_ms / 1000)
            print(plc.status(), flush=True)


if __name__ == '__main__':
    try:
        asyncio.run(main())
    except KeyboardInterrupt:
        sys.exit(0)
