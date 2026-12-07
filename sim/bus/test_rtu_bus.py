"""Tests for the simulated field bus: every slave hears the master, the
master hears every slave, and a missing slave keeps nobody waiting."""

import asyncio
import os
import sys
import unittest

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))

import rtu_bus  # noqa: E402


async def slave(log):
    """A slave on a free port that records what it hears and answers
    "ack:" with it."""
    async def serve(reader, writer):
        while data := await reader.read(256):
            log.append(data)
            writer.write(b'ack:' + data)
            await writer.drain()
    server = await asyncio.start_server(serve, '127.0.0.1', 0)
    return server, server.sockets[0].getsockname()[1]


async def read_some(reader, n):
    out = b''
    while len(out) < n:
        out += await asyncio.wait_for(reader.read(256), 5)
    return out


class Bus(unittest.IsolatedAsyncioTestCase):
    async def start(self, slaves):
        bus = rtu_bus.Bus(slaves, log=lambda line: None)
        ready = asyncio.get_running_loop().create_future()
        task = asyncio.create_task(bus.run(('127.0.0.1', 0), ready))
        self.addAsyncCleanup(self.stop, task)
        port = await asyncio.wait_for(ready, 5)
        return bus, port

    async def stop(self, task):
        task.cancel()
        try:
            await task
        except asyncio.CancelledError:
            pass

    async def connected(self, bus, n):
        for _ in range(100):
            if len(bus.writers) == n:
                return
            await asyncio.sleep(0.02)
        self.fail(f'{len(bus.writers)} slaves connected, not {n}')

    async def test_every_slave_hears_the_master_and_the_master_hears_each(self):
        heard_a, heard_b = [], []
        a, port_a = await slave(heard_a)
        b, port_b = await slave(heard_b)
        self.addAsyncCleanup(a.wait_closed)
        self.addAsyncCleanup(b.wait_closed)
        self.addCleanup(a.close)
        self.addCleanup(b.close)
        bus, port = await self.start([('127.0.0.1', port_a), ('127.0.0.1', port_b)])
        await self.connected(bus, 2)
        reader, writer = await asyncio.open_connection('127.0.0.1', port)
        self.addCleanup(writer.close)
        writer.write(b'\x02\x03req')
        got = await read_some(reader, 2 * len(b'ack:\x02\x03req'))
        self.assertEqual(got, 2 * b'ack:\x02\x03req')
        self.assertEqual(b''.join(heard_a), b'\x02\x03req')
        self.assertEqual(b''.join(heard_b), b'\x02\x03req')

    async def test_a_missing_slave_keeps_nobody_waiting(self):
        heard = []
        a, port_a = await slave(heard)
        self.addAsyncCleanup(a.wait_closed)
        self.addCleanup(a.close)
        # A port nothing listens on: bind one, note it, close it.
        gone = await asyncio.start_server(lambda r, w: None, '127.0.0.1', 0)
        gone_port = gone.sockets[0].getsockname()[1]
        gone.close()
        await gone.wait_closed()
        bus, port = await self.start([('127.0.0.1', gone_port), ('127.0.0.1', port_a)])
        await self.connected(bus, 1)
        reader, writer = await asyncio.open_connection('127.0.0.1', port)
        self.addCleanup(writer.close)
        writer.write(b'x')
        self.assertEqual(await read_some(reader, 5), b'ack:x')

    async def test_a_second_master_is_turned_away(self):
        heard = []
        a, port_a = await slave(heard)
        self.addAsyncCleanup(a.wait_closed)
        self.addCleanup(a.close)
        bus, port = await self.start([('127.0.0.1', port_a)])
        await self.connected(bus, 1)
        first_r, first_w = await asyncio.open_connection('127.0.0.1', port)
        self.addCleanup(first_w.close)
        first_w.write(b'1')
        self.assertEqual(await read_some(first_r, 5), b'ack:1')
        second_r, second_w = await asyncio.open_connection('127.0.0.1', port)
        self.addCleanup(second_w.close)
        self.assertEqual(await asyncio.wait_for(second_r.read(16), 5), b'')


class CommandLine(unittest.TestCase):
    def test_addresses_off_loopback_are_refused(self):
        with self.assertRaises(SystemExit):
            rtu_bus.main(['--listen', '0.0.0.0:1510', '--slave', '127.0.0.1:1503'])

    def test_a_bus_with_no_slaves_is_refused(self):
        with self.assertRaises(SystemExit):
            rtu_bus.main(['--listen', '127.0.0.1:1510'])


if __name__ == '__main__':
    unittest.main()
