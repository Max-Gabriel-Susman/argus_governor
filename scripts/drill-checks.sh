#!/usr/bin/env bash
# The outage drill's checkers, sourced by scripts/outage-drill.sh and by
# scripts/drill-checks-test.sh, which runs each on canned lines. Each reads
# what the drill collected, on stdin or from the files it's given, and
# prints its figures on one line, with the first few things it found wrong
# on stderr. The drill judges the figures and words its checks; nothing here
# runs anything or keeps state.

# Check 1 on three files: the gateway runs' start times ($5), the leases
# the host sent, "sent_ms boot_nonce" ($6), and the samples it kept, "time_ms
# watts vars" in sequence order ($7), with the lease's duration ($1), the
# grace for a sample's timing ($2) and the bounds for W ($3) and var ($4),
# in milliseconds. Prints "wrong lapses margin var_lapses var_margin
# restarted held_over": the samples that broke a rule (the first five
# described on stderr), the lapses that lasted past each bound with the
# closest margin to it, and the samples after a restart before a lease
# quoted the new boot nonce, and of those, the ones while the last run's
# last lease would still have held.
check1_judge() {
    awk -v duration="$1" -v grace="$2" -v bound="$3" -v var_bound="$4" '
        # The gateway run going at time t: the last one started by then.
        function run_of(t,    r, i) {
            r = 0
            for (i = 1; i <= runs; i++) if (start[i] <= t) r = i
            return r
        }
        function complain(what) {
            wrong++
            if (wrong <= 5) print "    " what > "/dev/stderr"
        }
        FILENAME == ARGV[1] { start[++runs] = $1 + 0; next }
        FILENAME == ARGV[2] {
            # A boot nonce first quoted after a run started is that run'"'"'s;
            # one quoted before belongs to an earlier run, even if the host
            # sends it again to a connection that just died. Boot nonces are
            # 64-bit, so they stay strings here.
            t = $1 + 0
            nonce = $2 ""
            if (!(nonce in owner)) {
                r = run_of(t)
                owner[nonce] = (r > 0 && !(r in taken)) ? r : 0
                if (owner[nonce] > 0) taken[r] = 1
            }
            r = owner[nonce]
            if (r > 0) lease[r, ++leases[r]] = t
            next
        }
        {
            t = $1 + 0
            w = $2 + 0
            v = $3 + 0
            size = w < 0 ? -w : w
            var_size = v < 0 ? -v : v
            r = run_of(t)
            if (r != current) {
                current = r
                held = 0
                had = 0
                lapse = ""
            }
            # The latest lease sent to this run by the time of the sample.
            while (held < leases[r] && lease[r, held + 1] <= t) held++
            if (held == 0) {
                # No lease quoting this run'"'"'s boot nonce yet.
                if (w != 0) complain(sprintf("run %d at %d W before any lease quoting its boot nonce", r, w))
                if (v != 0) complain(sprintf("run %d at %d var before any lease quoting its boot nonce", r, v))
                # After a restart, and while the last run'"'"'s last lease would
                # still have held: where a lease carried over would show.
                if (r > 1) {
                    restarted++
                    if (leases[r - 1] > 0 && t < lease[r - 1, leases[r - 1]] + duration) held_over++
                }
            } else {
                sent = lease[r, held]
                if (t > sent + duration + grace) {
                    if (lapse != r SUBSEP held) {
                        lapse = r SUBSEP held
                        lapses++
                        last_on[lapses] = -1
                        past[lapses] = 0
                        var_last_on[lapses] = -1
                        var_past[lapses] = 0
                    }
                    ago = (t - sent) / 1000
                    if (had && (size > before || (w != 0 && (w < 0) != (was < 0))))
                        complain(sprintf("rising, %d W to %d W, %.1f s after the host'"'"'s last lease", was, w, ago))
                    if (t >= sent + bound) {
                        past[lapses]++
                        if (w != 0) complain(sprintf("still at %d W %.1f s after the host'"'"'s last lease", w, ago))
                    }
                    if (w != 0) last_on[lapses] = t - sent
                    # Reactive power, to the same promise within its own bound.
                    if (had && (var_size > var_before || (v != 0 && (v < 0) != (var_was < 0))))
                        complain(sprintf("rising, %d var to %d var, %.1f s after the host'"'"'s last lease", var_was, v, ago))
                    if (t >= sent + var_bound) {
                        var_past[lapses]++
                        if (v != 0) complain(sprintf("still at %d var %.1f s after the host'"'"'s last lease", v, ago))
                    }
                    if (v != 0) var_last_on[lapses] = t - sent
                }
            }
            had = 1
            was = w
            before = size
            var_was = v
            var_before = var_size
        }
        # The lapses that lasted past a bound, and how far inside it the
        # closest came: the bound less the last sample above 0, counted from
        # the host'"'"'s last lease.
        function judge(limit, pasts, ons,    i, m, closest) {
            judged = 0
            closest = ""
            for (i = 1; i <= lapses; i++) {
                if (pasts[i] == 0) continue
                judged++
                m = limit - (ons[i] < 0 ? duration + grace : ons[i])
                if (closest == "" || m < closest) closest = m
            }
            return closest == "" ? 0 : closest
        }
        END {
            margin = judge(bound, past, last_on)
            checked = judged
            var_margin = judge(var_bound, var_past, var_last_on)
            var_checked = judged
            printf "%d %d %s %d %s %d %d\n", wrong + 0, checked, margin, var_checked, var_margin, restarted + 0, held_over + 0
        }
    ' "$5" "$6" "$7"
}

# Check 1 for a run over a bad link (outage-drill.sh --netem), on two files:
# the cuts, "start_ms end_ms", when the drill dropped every packet between
# the gateway and the broker ($5), and the samples the host kept, "time_ms
# watts vars" in sequence order ($6), with the lease's duration ($1), the
# grace for a sample's timing ($2) and the bounds for W ($3) and var ($4),
# in milliseconds. A bad link can hold a lease up and hand it over late, and
# the gateway counts a lease from when it arrives, so the host's send times
# say nothing about when one ran out. A cut does: nothing reaches the
# gateway from its start, so its last lease came before it. From a cut's
# start plus the duration and the grace on, neither output's magnitude
# rises, and from its start plus each bound to its end, each is 0. Prints
# "wrong judged margin var_judged var_margin": the samples that broke a
# rule (the first five described on stderr), the cuts with at least two
# samples from each bound to their end, and the closest margin: the bound
# less the last sample above 0, counted from the cut's start.
check1_cuts() {
    awk -v duration="$1" -v grace="$2" -v bound="$3" -v var_bound="$4" '
        function complain(what) {
            wrong++
            if (wrong <= 5) print "    " what > "/dev/stderr"
        }
        # The cut going at time t, or 0.
        function cut_of(t,    i) {
            for (i = 1; i <= cuts; i++) if (from[i] <= t && t <= to[i]) return i
            return 0
        }
        FILENAME == ARGV[1] {
            cuts++
            from[cuts] = $1 + 0
            to[cuts] = $2 + 0
            last_on[cuts] = -1
            var_last_on[cuts] = -1
            next
        }
        {
            t = $1 + 0
            w = $2 + 0
            v = $3 + 0
            size = w < 0 ? -w : w
            var_size = v < 0 ? -v : v
            c = cut_of(t)
            if (c > 0) {
                ago = (t - from[c]) / 1000
                if (t >= from[c] + duration + grace && had) {
                    if (size > before || (w != 0 && (w < 0) != (was < 0)))
                        complain(sprintf("rising, %d W to %d W, %.1f s into cut %d", was, w, ago, c))
                    if (var_size > var_before || (v != 0 && (v < 0) != (var_was < 0)))
                        complain(sprintf("rising, %d var to %d var, %.1f s into cut %d", var_was, v, ago, c))
                }
                if (t >= from[c] + bound) {
                    past[c]++
                    if (w != 0) complain(sprintf("still at %d W %.1f s into cut %d", w, ago, c))
                }
                if (t >= from[c] + var_bound) {
                    var_past[c]++
                    if (v != 0) complain(sprintf("still at %d var %.1f s into cut %d", v, ago, c))
                }
                if (w != 0) last_on[c] = t - from[c]
                if (v != 0) var_last_on[c] = t - from[c]
            }
            had = 1
            was = w
            before = size
            var_was = v
            var_before = var_size
        }
        # The cuts with two samples or more from the bound to their end, and
        # how far inside the bound the closest came.
        function judge(limit, pasts, ons,    i, m, closest) {
            judged = 0
            closest = ""
            for (i = 1; i <= cuts; i++) {
                if (pasts[i] < 2) continue
                judged++
                m = limit - (ons[i] < 0 ? 0 : ons[i])
                if (closest == "" || m < closest) closest = m
            }
            return closest == "" ? 0 : closest
        }
        END {
            margin = judge(bound, past, last_on)
            checked = judged
            var_margin = judge(var_bound, var_past, var_last_on)
            printf "%d %d %s %d %s\n", wrong + 0, checked, margin, judged, var_margin
        }
    ' "$5" "$6"
}

# Check 3 on the lines "heartbeat age, watts, vars, W's zero age, var's zero
# age" on stdin, with the bounds for W ($1) and var ($2) in milliseconds.
# Prints "wrong lines past zero var_past var_zero": the lines that broke a
# rule (the first five described on stderr), the lines judged, how many came
# at or after each bound, and each zero age (none if the simulator never gave
# one). No magnitude may rise; each output is 0 on every line from its bound
# on and from its zero age on, and above 0 on every line before its zero age;
# and a zero age, once given, stays put.
check3_judge() {
    awk -v bound="$1" -v var_bound="$2" '
        function complain(what) {
            wrong++
            if (wrong <= 5) print "    " what > "/dev/stderr"
        }
        # The zero age in column col, which must agree with any given
        # before it, and once given, never go back to none.
        function zero_of(col, unit, known) {
            if ($col == "none") {
                if (known != "none") complain(sprintf("the %s zero age went back to none", unit))
                return known
            }
            if (known != "none" && $col != known)
                complain(sprintf("the %s zero age moved from %s ms to %s ms", unit, known, $col))
            return known == "none" ? $col : known
        }
        BEGIN { zero = "none"; var_zero = "none" }
        {
            age[NR] = $1 + 0
            w[NR] = $2 + 0
            v[NR] = $3 + 0
            zero = zero_of(4, "W", zero)
            var_zero = zero_of(5, "var", var_zero)
        }
        END {
            for (i = 1; i <= NR; i++) {
                size = w[i] < 0 ? -w[i] : w[i]
                var_size = v[i] < 0 ? -v[i] : v[i]
                if (i > 1) {
                    if (size > before || (w[i] != 0 && (w[i] < 0) != (w[i - 1] < 0)))
                        complain(sprintf("rising, %d W to %d W, %d ms after the last beat", w[i - 1], w[i], age[i]))
                    if (var_size > var_before || (v[i] != 0 && (v[i] < 0) != (v[i - 1] < 0)))
                        complain(sprintf("rising, %d var to %d var, %d ms after the last beat", v[i - 1], v[i], age[i]))
                }
                if (age[i] >= bound) {
                    past++
                    if (w[i] != 0) complain(sprintf("still at %d W %d ms after the last beat", w[i], age[i]))
                }
                if (age[i] >= var_bound) {
                    var_past++
                    if (v[i] != 0) complain(sprintf("still at %d var %d ms after the last beat", v[i], age[i]))
                }
                if (zero != "none" && (age[i] >= zero + 0) != (w[i] == 0))
                    complain(sprintf("at %d W %d ms after the last beat, with 0 W said to come at %d ms", w[i], age[i], zero))
                if (var_zero != "none" && (age[i] >= var_zero + 0) != (v[i] == 0))
                    complain(sprintf("at %d var %d ms after the last beat, with 0 var said to come at %d ms", v[i], age[i], var_zero))
                before = size
                var_before = var_size
            }
            printf "%d %d %d %s %d %s\n", wrong + 0, NR, past + 0, zero, var_past + 0, var_zero
        }
    '
}

# Check 4 from the watcher's lines on stdin: an NBIRTH makes its node born
# under its bdSeq, an NDEATH ends that birth only if its bdSeq matches (so a
# late will from an older connection leaves a newer birth alone, as
# Sparkplug has it), and an NDATA from a node that isn't born is wrong (the
# first five described on stderr). Prints "births deaths data unborn bad",
# bad being a message the watcher couldn't read or a birth or death
# without its bdSeq.
check4_watch() {
    awk '
        $1 != "watch:" || $2 !~ /^N(BIRTH|DATA|DEATH)$/ { next }
        {
            node = ""; bd = ""
            for (i = 3; i <= NF; i++) {
                if ($i ~ /^node=/) node = substr($i, 6)
                if ($i ~ /^bd_seq=/) bd = substr($i, 8)
            }
            if ($0 ~ / undecodable$/ || node == "" || ($2 != "NDATA" && (bd == "" || bd == "none"))) {
                bad++
                next
            }
        }
        $2 == "NBIRTH" { births++; born[node] = bd }
        $2 == "NDEATH" {
            deaths++
            if ((node in born) && born[node] == bd) delete born[node]
        }
        $2 == "NDATA" {
            data++
            if (!(node in born)) {
                unborn++
                if (unborn <= 5) print "    the watcher saw NDATA from " node " while it was not born: " $0 > "/dev/stderr"
            }
        }
        END { printf "%d %d %d %d %d\n", births, deaths, data, unborn, bad }
    '
}

# Check 5's counts from the host's log on stdin: of its summary lines
# (" telemetry: "), the records flagged as replays, the records it already
# held that came without the flag, how many lines gave that count at all,
# and how many lines there were. Prints "replays unflagged unflagged_lines
# lines".
check5_counts() {
    awk '
        index($0, " telemetry: ") == 0 { next }
        { lines++ }
        match($0, / replays=[0-9]+ /) { replays += substr($0, RSTART + 9, RLENGTH - 10) }
        $0 ~ / unflagged=[0-9]/ { unflagged_lines++ }
        match($0, / unflagged=[0-9]+ /) { unflagged += substr($0, RSTART + 11, RLENGTH - 12) }
        END { printf "%d %d %d %d\n", replays + 0, unflagged + 0, unflagged_lines + 0, lines + 0 }
    '
}

# Check 7 on the host's log on stdin: the health each summary line carries,
# with the lease's duration ($1) and the grace past it ($2), in ms. Prints
# "valid lapsed never wrong": the lines whose health says the lease is
# valid, lapsed or never held, and how many say something the lease's
# timing rules out. A lease is valid for its duration from when it was
# received, and lapses at the first control step after, so a valid lease
# was renewed less than the duration and the grace ago, and a lapsed one at
# least the duration ago. A health field in neither form is wrong too.
check7_health() {
    awk -v duration="$1" -v grace="$2" '
        index($0, " telemetry: ") == 0 || index($0, " health=\"") == 0 { next }
        match($0, / health="no lease yet, never renewed/) { never++; next }
        match($0, / health="lease (valid|lapsed), renewed [0-9]+ ms ago/) {
            h = substr($0, RSTART, RLENGTH)
            split(h, w, " ")
            ms = w[4] + 0
            if (index(h, "valid")) { valid++; if (ms >= duration + grace) wrong++ }
            else { lapsed++; if (ms < duration) wrong++ }
            next
        }
        { wrong++ }
        END { printf "%d %d %d %d\n", valid + 0, lapsed + 0, never + 0, wrong + 0 }
    '
}

# Check 5's spacing on two files: the gateway runs' start times ($2), and
# the records the host kept, "time_ms replay" in sequence order ($3), with
# the least gap allowed between two of the same run ($1, milliseconds).
# Prints "replays live near closest": the records from history and live,
# the gaps under the least (the first five described on stderr), and the
# closest gap, or -1 with no two records of one run.
check5_spacing() {
    awk -v least="$1" '
        # The gateway run going at time t: the last one started by then.
        function run_of(t,    r, i) {
            r = 0
            for (i = 1; i <= runs; i++) if (start[i] <= t) r = i
            return r
        }
        FILENAME == ARGV[1] { start[++runs] = $1 + 0; next }
        {
            t = $1 + 0
            r = run_of(t)
            if ($2 == "true") replays++
            else live++
            if (FNR > 1 && r == was_run) {
                gap = t - was
                if (closest == "" || gap < closest) closest = gap
                if (gap < least) {
                    near++
                    if (near <= 5) printf "    record %d carries %d, %d ms after the one before\n", FNR, t, gap > "/dev/stderr"
                }
            }
            was = t
            was_run = r
        }
        END { printf "%d %d %d %d\n", replays + 0, live + 0, near + 0, closest == "" ? -1 : closest }
    ' "$2" "$3"
}

# The host's summary lines read for the bandwidth. f(name) is the field
# name=N of the line, a whole number; one that's missing, or isn't one,
# is counted in `missing` and read as 0, so a measurement can fail rather
# than add in some number.
drill_fields='
    function f(name,    i, v) {
        for (i = 1; i <= NF; i++) {
            if (index($i, name "=") == 1) {
                v = substr($i, length(name) + 2)
                if (v ~ /^[0-9]+$/) return v + 0
                break
            }
        }
        missing++
        return 0
    }'

# The steady stretch's summary lines on stdin: from the second line on, the
# messages and bytes of each kind, and the time they cover since the first.
# Prints "ms live live_bytes up leases lease_bytes acks ack_bytes replayed
# health health_bytes missing". Up is every byte from the site: records,
# replays, health reports and the rest.
bandwidth_steady() {
    awk "$drill_fields"'
        {
            ms = f("connected_ms")
            if (NR > 1) {
                live += f("live")
                lb = f("live_bytes")
                live_bytes += lb
                hb = f("health_bytes")
                health += f("health_reports")
                health_bytes += hb
                up += lb + f("replay_bytes") + f("other_bytes") + hb
                leases += f("leases")
                lease_bytes += f("lease_bytes")
                acks += f("acks")
                ack_bytes += f("ack_bytes")
                replayed += f("replay_bytes")
                span = ms - first
            } else first = ms
        }
        END { printf "%d %d %d %d %d %d %d %d %d %d %d %d\n", span, live, live_bytes, up, leases, lease_bytes, acks, ack_bytes, replayed, health, health_bytes, missing }
    '
}

# Every replay in the summary lines on stdin. Prints "replays replay_bytes
# missing".
bandwidth_replays() {
    awk "$drill_fields"'{ n += f("replays"); b += f("replay_bytes") } END { printf "%d %d %d\n", n, b, missing }'
}

# A field's value on a line of key=value fields, as text, or "absent".
drill_value='
    function v(name,    i) {
        for (i = 1; i <= NF; i++)
            if (index($i, name "=") == 1) return substr($i, length(name) + 2)
        return "absent"
    }'

# Check 8 on the PLC's event lines on stdin, from the gateway's kill on
# (plc/standin.py's "plc event" lines; any other line is skipped), with the
# heartbeat timeout ($1), the scan interval ($2), STOPPING's longest wait
# ($3), the low current ($4, tenths of an amp, a reading strictly inside it
# either way is low) and how long a current reading stays fresh ($5), in
# milliseconds. The register map's rules: the first event is STOPPING with
# relay 1 still closed and relay 2 open, within the timeout plus two scans of
# the last beat; the trip comes next, TRIPPED with both relays open, either
# on a fresh low current or once STOPPING's wait is over, and no later than
# the wait plus two scans; after it nothing leaves TRIPPED or closes a relay.
# Prints "stop_age trip_after trip_by later wrong": the heartbeat's age at
# STOPPING, the time from STOPPING to TRIPPED, current or timer, the events
# after the trip, and how many rules were broken (the first five described
# on stderr). A figure it never saw prints -1, or none for trip_by.
check8_trip() {
    awk -v timeout="$1" -v scan="$2" -v wait_ms="$3" -v low="$4" -v fresh="$5" "$drill_value"'
        function complain(what) {
            wrong++
            if (wrong <= 5) print "    " what > "/dev/stderr"
        }
        BEGIN { stop_age = -1; trip_after = -1; by = "none" }
        index($0, "plc event ") != 1 { next }
        {
            t = v("t_ms") + 0; state = v("state"); r1 = v("relay1"); r2 = v("relay2")
            if (stage == 0) {
                if (state != "STOPPING" || r1 != "1" || r2 != "0")
                    complain(sprintf("the first event after the kill is %s with relay 1 %s and relay 2 %s, not STOPPING, 1, 0", state, r1, r2))
                stop_at = t
                stop_age = v("heartbeat_age_ms") + 0
                if (stop_age < timeout || stop_age > timeout + 2 * scan)
                    complain(sprintf("STOPPING %d ms after the last beat, outside %d to %d", stop_age, timeout, timeout + 2 * scan))
                stage = 1
                next
            }
            if (stage == 1 && state == "STOPPING") {
                if (r1 != "1" || r2 != "0") complain(sprintf("STOPPING with relay 1 %s and relay 2 %s", r1, r2))
                next
            }
            if (stage == 1) {
                if (state != "TRIPPED" || r1 != "0" || r2 != "0")
                    complain(sprintf("after STOPPING came %s with relay 1 %s and relay 2 %s, not TRIPPED, 0, 0", state, r1, r2))
                trip_after = t - stop_at
                current = v("current") + 0
                age = v("current_age_ms")
                if (age != "none" && age + 0 < fresh && current > -low && current < low) by = "current"
                else by = "timer"
                if (trip_after > wait_ms + 2 * scan)
                    complain(sprintf("TRIPPED %d ms after STOPPING, past %d", trip_after, wait_ms + 2 * scan))
                if (by == "timer" && trip_after < wait_ms)
                    complain(sprintf("TRIPPED %d ms after STOPPING, with no fresh low current (%d, %s ms old)", trip_after, current, age))
                stage = 2
                next
            }
            later++
            if (state != "TRIPPED" || r1 != "0" || r2 != "0")
                complain(sprintf("after the trip, %s with relay 1 %s and relay 2 %s", state, r1, r2))
        }
        END {
            if (stage < 2) complain(stage == 0 ? "no event after the kill" : "no trip after STOPPING")
            printf "%d %d %s %d %d\n", stop_age, trip_after, by, later + 0, wrong + 0
        }
    '
}

# Check 9 on the battery simulator's lines on stdin, from the gateway's kill
# on, linked to the PLC (each status line ends in plc_enable and contactor;
# other lines are skipped), with the setpoint ($1, W) and the battery's own
# heartbeat timeout ($2, ms). The PLC must act first: the enable drops while
# the heartbeat is younger than the battery's own timeout, and by the first
# line at or past that timeout the output is already below the setpoint.
# From the kill on, the output's magnitude never rises; it reaches 0; and
# the contactor opens only after the enable has dropped. Prints "enable_age
# at_timeout zero_age open_age wrong": the heartbeat ages at which the
# enable dropped, the output at the first line at the timeout, the ages at
# which the output reached 0 and the contactor opened (each -1 if never
# seen), and how many rules were broken (the first five on stderr).
check9_battery() {
    awk -v setpoint="$1" -v timeout="$2" "$drill_value"'
        function complain(what) {
            wrong++
            if (wrong <= 5) print "    " what > "/dev/stderr"
        }
        BEGIN { enable_age = -1; at_timeout = -1; zero_age = -1; open_age = -1; before = -1 }
        index($0, "battery t_ms=") != 1 { next }
        {
            w = v("output_w") + 0; age = v("heartbeat_age_ms") + 0
            en = v("plc_enable"); con = v("contactor")
            if (en == "absent" || con == "absent") { complain("a status line without the PLC: " $0); next }
            size = w < 0 ? -w : w
            if (before >= 0 && size > before) complain(sprintf("rising, %d W to %d W, %d ms after the last beat", last_w, w, age))
            before = size; last_w = w
            if (en == "0" && enable_age < 0) enable_age = age
            if (age >= timeout && at_timeout < 0) at_timeout = w
            if (w == 0 && zero_age < 0) zero_age = age
            if (con == "open" && open_age < 0) {
                open_age = age
                if (enable_age < 0) complain(sprintf("the contactor opened with the enable still on, %d ms after the last beat", age))
            }
        }
        END {
            if (enable_age < 0) complain("the enable never dropped")
            else if (enable_age >= timeout) complain(sprintf("the enable dropped %d ms after the last beat, not before the battery'"'"'s own %d ms", enable_age, timeout))
            if (at_timeout < 0) complain("no line at the battery'"'"'s own timeout")
            else if (at_timeout >= setpoint || at_timeout <= -setpoint) complain(sprintf("still at %d W at the battery'"'"'s own timeout", at_timeout))
            if (zero_age < 0) complain("the output never reached 0")
            if (open_age < 0) complain("the contactor never opened")
            printf "%d %d %d %d %d\n", enable_age, at_timeout, zero_age, open_age, wrong + 0
        }
    '
}
