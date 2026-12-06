"""The simulated device: a profile's registers over the battery.

Reads and writes take the time, like the battery, and return what a Modbus
server sends back: the registers, or an exception code. No I/O: the server
in battery_sim.py is a thin shell around this.

A write is checked whole before any of it is applied: every register must
belong to a point that can be written, every point must be written whole,
each value must be one the point accepts, and a guarded point needs the
write enable first. Anything else is refused and changes nothing.
"""

from battery import HEARTBEAT_LOST, Battery
from regmap import (ILLEGAL_ADDRESS, ILLEGAL_VALUE, MILLI, POINTS, carried,
                    clamp_raw, decode_raw, encode_raw, from_raw, to_raw)

# Points the battery doesn't hold itself, and their values before any write.
# SunSpec 802's SetOp and SetInvState read back what the master last wrote,
# and change nothing in the simulation; before any write they read as the
# first value SunSpec lists for each (CONNECT, INVERTER_STOPPED).
LOCAL = {'write_enable': 0, 'set_op': 1, 'set_inv_state': 1}

# The simulated bank's DC voltage, in volts. Simulated: it doesn't change with
# the state of charge or the current, since there's no cell model. SunSpec
# 802 reads it as V, and the charge rating and the DC current follow from it.
BANK_V = 400

# SunSpec 802's Evt1 bit for a communication error, which the device raises
# while the heartbeat is lost.
COMMUNICATION_ERROR = 1 << 0

# Gates a profile may leave out. A device without the register behaves as if
# it always held the value that lets the setpoint through.
GATES = {'wset_ena': 1, 'wset_mod': 1, 'varset_ena': 1, 'varset_mod': 4}

# The battery's names for the setpoints.
SETPOINTS = {'wset': 'wset_mw', 'varset': 'varset_mvar'}


def check_fits(profile, config):
    """Refuses, with a ValueError naming the option, a setting that some
    point of the profile can't carry at its type and scale factor, which the
    device would otherwise serve held at the type's limit without a word: a
    master would read the wrong rating, timeout or output."""
    # For each point whose readings come from a setting: the option, its
    # value, the most the point can read (in the simulator's units), and
    # whether it reads that much either way.
    reach = {
        'w': ('--w-max', config.w_max, config.w_max * 1000, True),
        'w_max': ('--w-max', config.w_max, config.w_max * 1000, False),
        'var': ('--var-max', config.var_max, config.var_max * 1000, True),
        'var_max': ('--var-max', config.var_max, config.var_max * 1000, False),
        'wh_rating': ('--capacity-wh', config.capacity_wh, config.capacity_wh * 1000, False),
        'wh_avail': ('--capacity-wh', config.capacity_wh, config.capacity_wh * 1000, False),
        'heartbeat_timeout_ms': ('--heartbeat-timeout-ms', config.heartbeat_timeout_ms,
                                 config.heartbeat_timeout_ms, False),
        'a_dc': ('--w-max', config.w_max, divide(config.w_max * 1000, BANK_V), True),
        'ah_rating': ('--capacity-wh', config.capacity_wh, divide(config.capacity_wh * 1000, BANK_V), False),
    }
    for point in profile.points:
        if point.name not in reach:
            continue
        option, given, most, both_ways = reach[point.name]
        sf = profile.scale(point)
        quantity = POINTS[point.name]
        low, high = carried(point.kind)
        raws = [to_raw(most, sf, quantity)]
        if both_ways:
            raws.append(to_raw(-most, sf, quantity))
        if not all(low <= raw <= high for raw in raws):
            raise ValueError(
                f'{option} {given} is past what {profile.name} can show: point {point.name} '
                f'at {point.address} ({point.kind}, scale factor {sf}) reads at most '
                f'{shown(high, sf)}')


def current_tenths(output_mw):
    """The DC current the PLC's input would read, in tenths of an amp,
    signed (positive discharging): the output over the bank's voltage,
    held to an INT's range."""
    return max(-32768, min(32767, divide(output_mw, BANK_V * 100)))


def divide(n, d):
    """n over d, rounded to the nearest whole number, halves away from zero."""
    q, r = divmod(abs(n), d)
    if 2 * r >= d:
        q += 1
    return q if n >= 0 else -q


def shown(raw, sf):
    """A raw value times ten to the `sf`, written out exactly."""
    if sf >= 0:
        return str(raw * 10 ** sf)
    whole, frac = divmod(raw, 10 ** -sf)
    return f'{whole}.{frac:0{-sf}d}'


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
        if name == 'v_dc':
            return BANK_V * 1000
        if name == 'a_dc':
            # Milliwatts over volts is milliamps.
            return divide(b.output_mw, BANK_V)
        if name == 'ah_rating':
            return divide(c.capacity_wh * 1000, BANK_V)
        if name == 'events':
            return COMMUNICATION_ERROR if b.state() == HEARTBEAT_LOST else 0
        if name == 'alarm_reset':
            # Nothing latches, so a reset is done as soon as it's written and
            # the point reads 0 again, as SunSpec asks of a finished reset.
            return 0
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
            elif name == 'alarm_reset':
                pass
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

        def ms(value):
            return 'none' if value is None else str(value)

        line = (f'battery t_ms={b.now_ms} output_w={to_raw(b.output_mw, 0, MILLI)} '
                f'output_var={to_raw(b.output_mvar, 0, MILLI)} '
                f'soc_permille={b.soc_milli_pct() // 100} '
                f'state={STATE_NAMES[b.state()]} w_zero_age_ms={ms(b.zero_w_age_ms)} '
                f'var_zero_age_ms={ms(b.zero_var_age_ms)} heartbeat_age_ms={age}')
        if b.plc_enable is not None:
            line += f' plc_enable={int(b.plc_enable)} contactor={"open" if b.isolated else "closed"}'
        return line


STATE_NAMES = {0: 'stopped', 1: 'running', 2: 'heartbeat_lost'}
