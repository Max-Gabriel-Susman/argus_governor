"""The simulated battery: an energy store behind an inverter, with the
controls a battery's own controller has. Simulated: no losses, no thermal
model, no cell chemistry.

No I/O and no clock of its own: every call takes the time, in milliseconds
from any fixed start, and time that goes backwards is taken as no time at
all. Integers throughout: power in milliwatts and millivars, energy in
microjoules (a milliwatt for a millisecond), so a ramp step is exact.

The controller's own protective limit is its heartbeat: the master must
change the heartbeat at least once every timeout, and from the moment it
hasn't, the battery treats its setpoints as 0, ramps to 0 W and 0 var at its
own ramp rate, and clears both setpoints once, at that moment, so a master
that comes back starts from 0 W rather than from the setpoint it left
behind. A setpoint written while the heartbeat is lost is kept, but the
battery holds to 0 until a beat revives it, so a master that writes its
setpoints before its heartbeat revives the battery on its current setpoint.
That's fail-safe behavior, simulated: it needs nothing from the gateway once
the beats stop. Until the first beat, the heartbeat counts as lost.

Linked to the PLC (battery_sim.py --plc), it also has the PLC's side, as
on a site: relay 2 is a wire to the controller's enable input, so with the
wire off it holds 0 and ramps there as it would without the enable, and
the contactor sits between the inverter and the bus, so with it open no
current flows at all.
"""

from dataclasses import dataclass

# The state the device reports.
STOPPED = 0       # not enabled, by the register or the PLC's wire
RUNNING = 1       # enabled, with a live heartbeat
HEARTBEAT_LOST = 2  # enabled, but the heartbeat has stopped changing

# Never integrate over more than this at once, so the state of charge and
# the limits it sets are checked at least this often.
MAX_STEP_MS = 100

UJ_PER_WH = 3_600_000_000

# SunSpec 704's modes in which the setpoints are in watts and vars. In the
# percentage modes the simulator holds 0.
WSET_MOD_WATTS = 1
VARSET_MOD_VARS = 4


@dataclass(frozen=True)
class Config:
    capacity_wh: int = 10_000
    start_soc_permille: int = 500
    w_max: int = 5_000            # W, charging or discharging
    var_max: int = 2_200          # var, injecting or absorbing
    ramp_w_per_s: int = 2_000     # and the same in var a second
    heartbeat_timeout_ms: int = 2_000

    def check(self):
        if self.capacity_wh < 1:
            raise ValueError('the capacity must be at least 1 Wh')
        if not 0 <= self.start_soc_permille <= 1000:
            raise ValueError('the starting state of charge must be 0 to 1000 permille')
        if self.w_max < 0 or self.var_max < 0:
            raise ValueError('the ratings must not be negative')
        if self.ramp_w_per_s < 1:
            raise ValueError('the ramp rate must be at least 1 W a second')
        if self.heartbeat_timeout_ms < 1:
            raise ValueError('the heartbeat timeout must be at least 1 ms')
        return self


class Battery:
    def __init__(self, config, now_ms):
        self.config = config.check()
        self.capacity_uj = config.capacity_wh * UJ_PER_WH
        self.energy_uj = self.capacity_uj * config.start_soc_permille // 1000
        self.now_ms = now_ms
        self.output_mw = 0
        self.output_mvar = 0
        # The controls, as the master last wrote them.
        self.wset_mw = 0
        self.varset_mvar = 0
        self.wset_ena = 0
        self.wset_mod = WSET_MOD_WATTS
        self.varset_ena = 0
        self.varset_mod = VARSET_MOD_VARS
        self.enable = 0
        # The PLC's side, when the simulator is linked to it (--plc): relay
        # 2, the enable wire, as last read (None without a link, so the
        # enable register alone counts), and whether the contactor's
        # feedback reads open, which isolates the bank: no current flows.
        self.plc_enable = None
        self.isolated = False
        self.heartbeat = 0
        self.last_beat_ms = None
        # How long after the last beat each output reached 0, once the
        # heartbeat was lost, to the millisecond: None until it has, and
        # again after a beat revives the battery. The status line carries
        # them, so a check needn't judge from when the lines happened to be
        # printed.
        self.zero_w_age_ms = None
        self.zero_var_age_ms = None

    # Time.

    def advance(self, now_ms):
        """Runs the battery up to `now_ms`."""
        while self.now_ms < now_ms:
            end = min(now_ms, self.now_ms + MAX_STEP_MS)
            expiry = self.expiry_ms()
            if expiry is not None and self.now_ms < expiry < end:
                end = expiry
            crossed = expiry is not None and self.now_ms < expiry <= end
            self._step(end - self.now_ms)
            self.now_ms = end
            if crossed:
                # The heartbeat has just been lost: forget the setpoints,
                # once. One written after this is kept, but counts for
                # nothing until a beat revives the battery.
                self.wset_mw = 0
                self.varset_mvar = 0

    def _step(self, dt_ms):
        target_mw, target_mvar = self.targets()
        rate = self.config.ramp_w_per_s  # mW (and mvar) a millisecond
        limit = rate * dt_ms
        before = self.output_mw
        before_var = self.output_mvar
        self.output_mw = toward(self.output_mw, target_mw, limit)
        self.output_mvar = toward(self.output_mvar, target_mvar, limit)
        if self.isolated:
            # The contactor is open: whatever the inverter was doing, no
            # current flows through it, so the output is 0 at once.
            self.output_mw = 0
            self.output_mvar = 0
        elif self.last_beat_ms is not None and not self.alive():
            # Without a heartbeat the step runs straight down to 0 at the
            # ramp rate, so an output that ends it at 0 got there
            # |before| / rate into it, rounded up to the millisecond it was
            # first 0 in. One already 0 when the heartbeat was lost counts
            # from the first step after, which starts at the timeout.
            age = self.now_ms - self.last_beat_ms
            if self.output_mw == 0 and self.zero_w_age_ms is None:
                self.zero_w_age_ms = age + -(-abs(before) // rate)
            if self.output_mvar == 0 and self.zero_var_age_ms is None:
                self.zero_var_age_ms = age + -(-abs(before_var) // rate)
        # The mean of the two ends: exact while the ramp runs straight.
        used_uj = (before + self.output_mw) * dt_ms // 2
        self.energy_uj = max(0, min(self.capacity_uj, self.energy_uj - used_uj))

    def expiry_ms(self):
        """When the heartbeat counts as lost, or None before the first beat."""
        if self.last_beat_ms is None:
            return None
        return self.last_beat_ms + self.config.heartbeat_timeout_ms

    def alive(self):
        expiry = self.expiry_ms()
        return expiry is not None and self.now_ms < expiry

    def targets(self):
        """Where the output heads now: the setpoints, within the ratings and
        what the state of charge allows, or 0 without the enable (and the
        PLC's enable wire, when linked) and a live heartbeat."""
        if not (self.enabled() and self.alive()) or self.isolated:
            return 0, 0
        w = self.wset_mw if self.wset_ena == 1 and self.wset_mod == WSET_MOD_WATTS else 0
        var = self.varset_mvar if self.varset_ena == 1 and self.varset_mod == VARSET_MOD_VARS else 0
        w_max = self.config.w_max * 1000
        w = max(-w_max, min(w_max, w))
        if self.energy_uj <= 0:
            w = min(w, 0)
        if self.energy_uj >= self.capacity_uj:
            w = max(w, 0)
        var_max = self.config.var_max * 1000
        var = max(-var_max, min(var_max, var))
        return w, var

    # The master's writes. Each runs the battery up to the write first.

    def beat(self, value, now_ms):
        self.advance(now_ms)
        if value != self.heartbeat:
            self.heartbeat = value
            self.last_beat_ms = self.now_ms
            self.zero_w_age_ms = None
            self.zero_var_age_ms = None

    def set(self, name, value, now_ms):
        """Sets one of the controls: wset_mw, varset_mvar, wset_ena, wset_mod,
        varset_ena, varset_mod or enable."""
        self.advance(now_ms)
        if name not in CONTROLS:
            raise KeyError(name)
        setattr(self, name, value)

    def plc(self, enable, isolated, now_ms):
        """The PLC's side, as the link last read it: the enable wire on or
        off, and the contactor open (isolated) or closed."""
        self.advance(now_ms)
        self.plc_enable = bool(enable)
        self.isolated = bool(isolated)

    def enabled(self):
        return self.enable == 1 and self.plc_enable is not False

    # Readings.

    def soc_milli_pct(self):
        """The state of charge in thousandths of a percent."""
        return self.energy_uj * 100_000 // self.capacity_uj

    def energy_mwh(self):
        return self.energy_uj // 3_600_000

    def state(self):
        if not self.enabled():
            return STOPPED
        return RUNNING if self.alive() else HEARTBEAT_LOST


CONTROLS = {'wset_mw', 'varset_mvar', 'wset_ena', 'wset_mod', 'varset_ena',
            'varset_mod', 'enable'}


def toward(value, target, limit):
    """`value` moved toward `target` by at most `limit`."""
    if value < target:
        return min(target, value + limit)
    return max(target, value - limit)
