#!/usr/bin/env python3
"""Frames built by pymodbus, for governor_modbus's test against it
(tests/pymodbus.rs). Reads one message a line on stdin and prints its frame
in hex, one a line:

    FRAMING UNIT TRANSACTION KIND ARGS...

FRAMING is rtu or tcp; KIND is one of read-request ADDRESS COUNT,
write-single-request ADDRESS VALUE, write-multiple-request ADDRESS VALUES...,
read-response VALUES..., write-single-response ADDRESS VALUE,
write-multiple-response ADDRESS COUNT, exception FUNCTION CODE. Needs the
venv's pinned pymodbus (sim/battery/requirements.txt).
"""

import argparse
import sys


def message(kind, unit, transaction, args):
    from pymodbus.pdu import ExceptionResponse
    from pymodbus.pdu import register_message as m

    ids = {'dev_id': unit, 'transaction_id': transaction}
    if kind == 'read-request':
        return m.ReadHoldingRegistersRequest(address=args[0], count=args[1], **ids)
    if kind == 'write-single-request':
        return m.WriteSingleRegisterRequest(address=args[0], registers=[args[1]], **ids)
    if kind == 'write-multiple-request':
        return m.WriteMultipleRegistersRequest(address=args[0], registers=args[1:], **ids)
    if kind == 'read-response':
        return m.ReadHoldingRegistersResponse(registers=args, **ids)
    if kind == 'write-single-response':
        return m.WriteSingleRegisterResponse(address=args[0], registers=[args[1]], **ids)
    if kind == 'write-multiple-response':
        return m.WriteMultipleRegistersResponse(address=args[0], count=args[1], **ids)
    if kind == 'exception':
        return ExceptionResponse(args[0], args[1], device_id=unit, transaction=transaction)
    raise ValueError(f'unknown kind {kind!r}')


def main():
    argparse.ArgumentParser(
        description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter
    ).parse_args()
    from pymodbus.framer import FramerRTU, FramerSocket
    from pymodbus.pdu import DecodePDU

    framers = {'rtu': FramerRTU, 'tcp': FramerSocket}
    for line in sys.stdin:
        framing, unit, transaction, kind, *args = line.split()
        framer = framers[framing](DecodePDU(kind.endswith('request')))
        built = message(kind, int(unit), int(transaction), [int(a) for a in args])
        print(framer.buildFrame(built).hex(), flush=True)


if __name__ == '__main__':
    main()
