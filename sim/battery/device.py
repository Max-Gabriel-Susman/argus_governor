"""The simulated device: a profile's registers over the battery.

Reads and writes take the time, like the battery, and return what a Modbus
server sends back: the registers, or an exception code. No I/O: the server
in battery_sim.py is a thin shell around this.

A write is checked whole before any of it is applied: every register must
belong to a point that can be written, every point must be written whole,
each value must be one the point accepts, and a guarded point needs the
write enable first. Anything else is refused and changes nothing.
"""

from battery import Battery
from regmap import (ILLEGAL_ADDRESS, ILLEGAL_VALUE, MILLI, POINTS, clamp_raw,
                    decode_raw, encode_raw, from_raw, to_raw)

# Points the battery doesn't hold itself, and their values before any write.
LOCAL = {'write_enable': 0}

# Gates a profile may leave out. A device without the register behaves as if
# it always held the value that lets the setpoint through.
GATES = {'wset_ena': 1, 'wset_mod': 1, 'varset_ena': 1, 'varset_mod': 4}

# The battery's names for the setpoints.
SETPOINTS = {'wset': 'wset_mw', 'varset': 'varset_mvar'}


class Device:
    def __init__(self, profile, config, now_ms):
        self.profile = profile
        self.battery = Battery(config, now_ms)
        self.local = dict(LOCAL)
        for gate, open_value in GATES.items():
            if not profile.has(gate):
                self.battery.set(gate, open_value, now_ms)
        self.by_address = {}
        for p in profile.points:
            for a in p.addresses():
                self.by_address[a] = p

    # What each point holds now, in the simulator's units (see POINTS).

    def value(self, name):
        b = self.battery
        c = b.config
        if name == 'w':
            return b.output_mw
        if name == 'var':
            return b.output_mvar
        if name == 'soc':
            return b.soc_milli_pct()
        if name == 'wh_rating':
            return c.capacity_wh * 1000
        if name == 'wh_avail':
            return b.energy_mwh()
        if name == 'w_max':
            return c.w_max * 1000
        if name == 'var_max':
            return c.var_max * 1000
        if name == 'state':
            return b.state()
        if name == 'heartbeat_timeout_ms':
            return c.heartbeat_timeout_ms
        if name == 'heartbeat':
            return b.heartbeat
        if name in SETPOINTS:
            return getattr(b, SETPOINTS[name])
        if name in self.local:
            return self.local[name]
        return getattr(b, name)

    def raw(self, name):
        """The raw value the point named reads as, before encoding."""
        point = self.profile.point(name)
        return to_raw(self.value(name), self.profile.scale(point), POINTS[name])

    def registers(self, point):
        quantity = POINTS[point.name]
        raw = to_raw(self.value(point.name), self.profile.scale(point), quantity)
        return encode_raw(point.kind, clamp_raw(point.kind, raw), self.profile.word_order)

    # Modbus.

    def read(self, address, count, now_ms):
        """The registers from `address`, or an exception code."""
        if count < 1 or not all(self.profile.defined(a) for a in range(address, address + count)):
            return ILLEGAL_ADDRESS
        self.battery.advance(now_ms)
        out = {}
        for a in range(address, address + count):
            if a in out:
                continue
            point = self.by_address.get(a)
            if point is not None:
                for i, r in enumerate(self.registers(point)):
                    out[point.address + i] = r
            else:
                out[a] = self.profile.constants.get(a, 0)
        return [out[a] for a in range(address, address + count)]

    def write(self, address, values, now_ms):
        """Writes `values` from `address`: None, or an exception code."""
        end = address + len(values)
        writes = []
        a = address
        while a < end:
            point = self.by_address.get(a)
            if point is None or not point.writable:
                return ILLEGAL_ADDRESS
            if point.address != a or point.address + point.size > end:
                return ILLEGAL_VALUE  # a point written in part
            words = values[a - address:a - address + point.size]
            raw = decode_raw(point.kind, words, self.profile.word_order)
            if point.values is not None and raw not in point.values:
                return ILLEGAL_VALUE
            writes.append((point, raw))
            a += point.size
        rule = self.profile.write_enable
        if rule is not None:
            unlock, unlock_value, guards = rule
            if any(p.name in guards for p, _ in writes) and self.raw(unlock) != unlock_value:
                return ILLEGAL_VALUE
        self.battery.advance(now_ms)
        for point, raw in writes:
            value = from_raw(raw, self.profile.scale(point), POINTS[point.name])
            name = point.name
            if name == 'heartbeat':
                self.battery.beat(value, now_ms)
            elif name in self.local:
                self.local[name] = value
            else:
                self.battery.set(SETPOINTS.get(name, name), value, now_ms)
        return None

    def status(self, now_ms):
        """One line for the log: the output, the state of charge and the state."""
        b = self.battery
        b.advance(now_ms)
        age = 'none' if b.last_beat_ms is None else str(b.now_ms - b.last_beat_ms)
        return (f'battery t_ms={b.now_ms} output_w={to_raw(b.output_mw, 0, MILLI)} '
                f'output_var={to_raw(b.output_mvar, 0, MILLI)} '
                f'soc_permille={b.soc_milli_pct() // 100} '
                f'state={STATE_NAMES[b.state()]} heartbeat_age_ms={age}')


STATE_NAMES = {0: 'stopped', 1: 'running', 2: 'heartbeat_lost'}
