"""Device profiles: a battery's register map as data, read from a JSON file.

A profile says where each of the simulator's points lives, how it's encoded
and how it's scaled, so one simulator can serve the SunSpec map and a
deliberately awkward vendor map, and the gateway can read the same files.
The format, field by field:

- `name`, `description`: what the profile is.
- `unit_id`: the Modbus unit identifier the device answers to.
- `word_order`: `high_first` (the high word in the lower address, as SunSpec
  has it) or `low_first`, for every value wider than one register.
- `ranges`: the defined addresses, as `{"start": a, "count": n}`. Reading or
  writing any address outside them is an illegal address.
- `constants`: registers with fixed contents: `address`, `type`, `value` (and
  `size`, in registers, for strings). A `value` of null is SunSpec's "not
  implemented" pattern for the type. `name` says what it is.
- `points`: the simulator's points: `point` (a name from POINTS below),
  `address`, `type`, and `sf`, the power of ten the raw value is multiplied
  by: an integer when it's fixed, or `{"address": a}` when it's read from a
  scale-factor register among the constants. Points that can be written list
  `access: "rw"`, and may list the raw `values` they accept. A read-only point
  may appear at more than one address, and the device serves the same value
  at each.
- `write_enable` (optional): `{"point": p, "value": v, "guards": [...]}`. A
  write to a guarded point is refused with an illegal value unless point p
  reads as the raw value v.

Registers inside a range that nothing covers read as 0.
"""

import json

# Exception codes, from the Modbus application protocol specification.
ILLEGAL_FUNCTION = 0x01
ILLEGAL_ADDRESS = 0x02
ILLEGAL_VALUE = 0x03

# Register counts, value ranges and the "not implemented" register pattern of
# each type, from the SunSpec information model. Strings have their own size.
TYPES = {
    'int16': (1, -0x8000, 0x7FFF, [0x8000]),
    'sunssf': (1, -0x8000, 0x7FFF, [0x8000]),
    'pad': (1, 0, 0xFFFF, [0x8000]),
    'uint16': (1, 0, 0xFFFF, [0xFFFF]),
    'enum16': (1, 0, 0xFFFF, [0xFFFF]),
    'bitfield16': (1, 0, 0xFFFF, [0xFFFF]),
    'int32': (2, -0x80000000, 0x7FFFFFFF, [0x8000, 0x0000]),
    'uint32': (2, 0, 0xFFFFFFFF, [0xFFFF, 0xFFFF]),
    'bitfield32': (2, 0, 0xFFFFFFFF, [0xFFFF, 0xFFFF]),
    'enum32': (2, 0, 0xFFFFFFFF, [0xFFFF, 0xFFFF]),
    'acc32': (2, 0, 0xFFFFFFFF, [0x0000, 0x0000]),
    'int64': (4, -0x8000000000000000, 0x7FFFFFFFFFFFFFFF, [0x8000, 0, 0, 0]),
    'uint64': (4, 0, 0xFFFFFFFFFFFFFFFF, [0xFFFF, 0xFFFF, 0xFFFF, 0xFFFF]),
    'acc64': (4, 0, 0xFFFFFFFFFFFFFFFF, [0, 0, 0, 0]),
}

# The simulator's points, each with its quantity. Quantities in MILLI are kept
# in thousandths of their unit inside the simulator (milliwatts, millivars,
# milliwatt-hours, thousandths of a percent), so a scale factor from -3 up is
# exact. The rest are plain integers and take no scale factor.
MILLI = 'milli'
PLAIN = 'plain'
POINTS = {
    # Read only.
    'w': MILLI,                   # W: the measured output, positive discharges
    'var': MILLI,                 # var: the measured reactive output, positive injects
    'soc': MILLI,                 # %: the state of charge
    'wh_rating': MILLI,           # Wh: the energy rating
    'wh_avail': MILLI,            # Wh: the energy stored now
    'w_max': MILLI,               # W: the charge and discharge rating
    'var_max': MILLI,             # var: the reactive rating, either way
    'state': PLAIN,               # STATES below
    'heartbeat_timeout_ms': PLAIN,
    'ah_rating': MILLI,           # Ah: the charge rating, at the bank's voltage
    'v_dc': MILLI,                # V: the bank's DC voltage, which doesn't change
    'a_dc': MILLI,                # A: the bank's DC current, positive discharges
    'events': PLAIN,              # SunSpec 802 Evt1: bit 0 while the heartbeat is lost
    # Written by the master.
    'heartbeat': PLAIN,           # any change counts as a beat
    'enable': PLAIN,              # 1 runs; 0 holds at 0 W and 0 var
    'wset': MILLI,                # W: the real power setpoint
    'wset_ena': PLAIN,            # 1 applies wset (SunSpec 704 WSetEna)
    'wset_mod': PLAIN,            # 1 means wset is in watts (704 WSetMod)
    'varset': MILLI,              # var: the reactive setpoint
    'varset_ena': PLAIN,          # 1 applies varset (704 VarSetEna)
    'varset_mod': PLAIN,          # 4 means varset is in vars (704 VarSetMod)
    'write_enable': PLAIN,        # the awkward map's unlock register
    'alarm_reset': PLAIN,         # SunSpec 802 AlmRst: 1 resets latched alarms
    'set_op': PLAIN,              # SunSpec 802 SetOp: held, changes nothing
    'set_inv_state': PLAIN,       # SunSpec 802 SetInvState: held, changes nothing
}

WRITABLE = {'heartbeat', 'enable', 'wset', 'wset_ena', 'wset_mod', 'varset',
            'varset_ena', 'varset_mod', 'write_enable', 'alarm_reset', 'set_op',
            'set_inv_state'}


class ProfileError(ValueError):
    """A profile that can't be served as written."""


class Point:
    """One point of a profile, at one address."""

    def __init__(self, name, address, kind, sf, writable, values):
        self.name = name
        self.address = address
        self.kind = kind
        self.size = TYPES[kind][0]
        self.sf = sf              # an int, or ('register', address)
        self.writable = writable
        self.values = values      # None, or the raw values a write may carry

    def addresses(self):
        return range(self.address, self.address + self.size)


class Profile:
    """A parsed and checked profile."""

    def __init__(self, data):
        try:
            self._parse(data)
        except (KeyError, TypeError) as e:
            raise ProfileError(f'malformed profile: {e!r}') from e

    def _parse(self, data):
        self.name = str(data['name'])
        self.description = str(data.get('description', ''))
        self.unit_id = int(data['unit_id'])
        self.word_order = data['word_order']
        if self.word_order not in ('high_first', 'low_first'):
            raise ProfileError(f'word_order must be high_first or low_first, not {self.word_order!r}')
        self.ranges = [(int(r['start']), int(r['count'])) for r in data['ranges']]
        for start, count in self.ranges:
            if start < 0 or count < 1 or start + count > 0x10000:
                raise ProfileError(f'range {start}+{count} is outside 0 to 65535')

        owner = {}

        def claim(addresses, what):
            for a in addresses:
                if not self.defined(a):
                    raise ProfileError(f'{what} at {a} is outside every range')
                if a in owner:
                    raise ProfileError(f'{what} overlaps {owner[a]} at {a}')
                owner[a] = what

        # Constants: their registers, worked out once.
        self.constants = {}
        for c in data.get('constants', []):
            address = int(c['address'])
            regs = constant_registers(c, self.word_order)
            claim(range(address, address + len(regs)), f"constant {c.get('name', address)}")
            for i, r in enumerate(regs):
                self.constants[address + i] = r

        self.points = []
        for p in data['points']:
            name = p['point']
            if name not in POINTS:
                raise ProfileError(f'unknown point {name!r}')
            kind = p['type']
            if kind not in TYPES or kind in ('pad', 'sunssf'):
                raise ProfileError(f'point {name} has a type the simulator does not serve: {kind!r}')
            sf = p.get('sf', 0)
            if isinstance(sf, dict):
                sf = ('register', int(sf['address']))
                kind_at = self.constants.get(sf[1])
                if kind_at is None:
                    raise ProfileError(f'point {name}: no scale factor constant at {sf[1]}')
            else:
                sf = int(sf)
            writable = p.get('access', 'r') == 'rw'
            if writable and name not in WRITABLE:
                raise ProfileError(f'point {name} is read only in the simulator')
            values = p.get('values')
            point = Point(name, int(p['address']), kind, sf, writable,
                          None if values is None else [int(v) for v in values])
            claim(point.addresses(), f'point {name}')
            self.points.append(point)

        # The scale factors, now that every constant is known, and their
        # range for the point's quantity.
        for point in self.points:
            sf = self.scale(point)
            if POINTS[point.name] == PLAIN and sf != 0:
                raise ProfileError(f'point {point.name} takes no scale factor, and has {sf}')
            if POINTS[point.name] == MILLI and not -3 <= sf <= 6:
                raise ProfileError(f'point {point.name} has scale factor {sf}, outside -3 to 6')

        writers = [p.name for p in self.points if p.writable]
        if len(writers) != len(set(writers)):
            raise ProfileError('a writable point appears at more than one address')

        self.write_enable = None
        if 'write_enable' in data:
            rule = data['write_enable']
            self.write_enable = (rule['point'], int(rule['value']), set(rule['guards']))
            if self.point(rule['point']) is None or not self.point(rule['point']).writable:
                raise ProfileError('the write enable rule names a point that cannot be written')

    def defined(self, address):
        return any(start <= address < start + count for start, count in self.ranges)

    def point(self, name):
        """The first point with this name, or None."""
        return next((p for p in self.points if p.name == name), None)

    def has(self, name):
        return self.point(name) is not None

    def scale(self, point):
        """The point's scale factor, as a power of ten."""
        if isinstance(point.sf, tuple):
            return to_signed(self.constants[point.sf[1]], 16)
        return point.sf


def load(path):
    with open(path, encoding='utf-8') as f:
        return Profile(json.load(f))


def to_signed(raw, bits):
    return raw - (1 << bits) if raw >= 1 << (bits - 1) else raw


def constant_registers(c, word_order):
    """A constant's registers."""
    kind = c['type']
    value = c.get('value')
    if kind == 'string':
        size = int(c['size'])
        data = b'' if value is None else value.encode('ascii')
        if len(data) > 2 * size:
            raise ProfileError(f'string {value!r} is longer than {size} registers')
        data = data.ljust(2 * size, b'\0')
        return [int.from_bytes(data[i:i + 2], 'big') for i in range(0, len(data), 2)]
    if kind not in TYPES:
        raise ProfileError(f'unknown type {kind!r}')
    size, _, _, not_implemented = TYPES[kind]
    if value is None:
        return list(not_implemented)
    return encode_raw(kind, int(value), word_order)


def encode_raw(kind, raw, word_order):
    """A raw integer as registers. Out of range is an error."""
    size, low, high, _ = TYPES[kind]
    if not low <= raw <= high:
        raise ProfileError(f'{raw} is outside {kind}')
    raw &= (1 << (16 * size)) - 1
    words = [(raw >> (16 * (size - 1 - i))) & 0xFFFF for i in range(size)]
    return words if word_order == 'high_first' else words[::-1]


def decode_raw(kind, words, word_order):
    """Registers as a raw integer, signed for the signed types."""
    size = TYPES[kind][0]
    if word_order == 'low_first':
        words = words[::-1]
    raw = 0
    for w in words:
        raw = (raw << 16) | w
    if kind.startswith('int') or kind == 'sunssf':
        raw = to_signed(raw, 16 * size)
    return raw


def to_raw(value, sf, quantity):
    """A value inside the simulator as a raw register value, rounded to the
    nearest step, halves away from zero."""
    if quantity == PLAIN:
        return value
    exp = sf + 3
    if exp <= 0:
        return value * 10 ** -exp
    step = 10 ** exp
    q, r = divmod(abs(value), step)
    if 2 * r >= step:
        q += 1
    return q if value >= 0 else -q


def from_raw(raw, sf, quantity):
    """A raw register value as a value inside the simulator."""
    if quantity == PLAIN:
        return raw
    exp = sf + 3
    if exp >= 0:
        return raw * 10 ** exp
    # sf is never under -3, so this is never reached; kept exact anyway.
    return raw // 10 ** -exp


def carried(kind):
    """The lowest and highest raw values a reading of the type can show:
    the type's range, short of the not-implemented pattern."""
    _, low, high, _ = TYPES[kind]
    if kind.startswith('int'):
        low += 1
    else:
        high -= 1
    return low, high


def clamp_raw(kind, raw):
    """A raw value held inside its type, short of the not-implemented
    pattern, so a reading off the end of a type shows its limit."""
    low, high = carried(kind)
    return max(low, min(high, raw))
