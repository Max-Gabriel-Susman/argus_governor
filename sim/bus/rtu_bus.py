#!/usr/bin/env python3
"""A simulated RS-485 field bus, for the node's COM2 in QEMU.

QEMU hands a serial port over as a TCP socket. This joins one master (the
node's COM2, as QEMU's client socket) to any number of slaves (each served
as Modbus RTU over TCP: the battery simulator with --rtu-tcp, the PLC
stand-in with --rtu-tcp). What the master sends goes to every slave, as on
a two-wire bus where every slave hears every request and only the one
addressed answers; what any slave sends goes back to the master.

It moves bytes and nothing else: no framing, no timing, no CRC checks. So
it shows the node's polling, its unit IDs and its timeouts against slaves
that really are separate programs, but not the line's timing, which only
real RS-485 shows. Slaves don't hear each other's replies, as they would
on a real bus; Modbus slaves ignore replies, so nothing depends on it.

    python3 sim/bus/rtu_bus.py --listen 127.0.0.1:1510 \\
        --slave 127.0.0.1:1503 --slave 127.0.0.1:1505

A slave that isn't there yet, or goes away, is tried again every half
second; until then requests reach the others, and the master sees the
missing one time out, as it would a slave unplugged from the bus.
"""

import argparse
import asyncio
import ipaddress
import sys

RETRY_S = 0.5


def parse_address(text):
    host, _, port = text.rpartition(':')
    try:
        ip = ipaddress.ip_address(host)
        port = int(port)
    except ValueError:
        raise argparse.ArgumentTypeError(f'{text} is not an IP address and port')
    if not ip.is_loopback:
        raise argparse.ArgumentTypeError(f'{text} is not on loopback: the bus is for this machine only')
    if not 0 < port < 65536:
        raise argparse.ArgumentTypeError(f'{text} has no port')
    return str(ip), port


class Bus:
    def __init__(self, slaves, log=print):
        self.slaves = slaves
        self.log = log
        # The open slave connections, by address.
        self.writers = {}
        # The master's connection, while one is open.
        self.master = None

    async def keep_slave(self, address):
        """Keeps a connection to one slave open, relaying its bytes."""
        down = False
        while True:
            try:
                reader, writer = await asyncio.open_connection(*address)
            except OSError as e:
                if not down:
                    self.log(f'bus: slave {address[0]}:{address[1]} not there ({e.strerror}); trying again')
                    down = True
                await asyncio.sleep(RETRY_S)
                continue
            down = False
            self.log(f'bus: slave {address[0]}:{address[1]} connected')
            self.writers[address] = writer
            try:
                while data := await reader.read(256):
                    if self.master is not None:
                        self.master.write(data)
            except OSError:
                pass
            finally:
                self.writers.pop(address, None)
                writer.close()
            self.log(f'bus: slave {address[0]}:{address[1]} went away')

    async def serve_master(self, reader, writer):
        """One master at a time: a second is turned away."""
        if self.master is not None:
            writer.close()
            return
        self.master = writer
        self.log('bus: master connected')
        try:
            while data := await reader.read(256):
                for slave in list(self.writers.values()):
                    slave.write(data)
        except OSError:
            pass
        finally:
            self.master = None
            writer.close()
            self.log('bus: master went away')

    async def run(self, listen, ready=None):
        tasks = [asyncio.create_task(self.keep_slave(a)) for a in self.slaves]
        server = await asyncio.start_server(self.serve_master, *listen)
        host, port = server.sockets[0].getsockname()[:2]
        self.log(f'bus: listening on {host}:{port} for the master, {len(self.slaves)} slaves')
        if ready is not None:
            ready.set_result(port)
        try:
            async with server:
                await server.serve_forever()
        finally:
            for t in tasks:
                t.cancel()


def main(argv=None):
    p = argparse.ArgumentParser(description=__doc__.split('\n\n')[0])
    p.add_argument('--listen', type=parse_address, required=True, metavar='HOST:PORT',
                   help='where the master (QEMU\'s COM2 socket) connects')
    p.add_argument('--slave', type=parse_address, action='append', default=[], metavar='HOST:PORT',
                   help='a slave serving Modbus RTU over TCP (repeatable)')
    args = p.parse_args(argv)
    if not args.slave:
        p.error('give at least one --slave')

    def log(line):
        print(line, flush=True)

    try:
        asyncio.run(Bus(args.slave, log).run(args.listen))
    except KeyboardInterrupt:
        pass
    return 0


if __name__ == '__main__':
    sys.exit(main())
