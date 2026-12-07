#!/usr/bin/env bash
# The outage drill's checkers (scripts/drill-checks.sh) on canned lines. Each
# checker gets lines it must pass, with every figure it prints checked, and
# lines made to fail it, each with one fault: a sample at 3001 W past the
# bound, a magnitude rising, a zero age that moves, data from a node that
# isn't born, two records with no gap between them, a summary line missing
# a field, and so on. scripts/ci.sh runs it; it takes well under a second.
#
#     scripts/drill-checks-test.sh
set -euo pipefail
cd "$(dirname "$0")/.."

case "${1:-}" in
-h | --help)
    sed -n '2,9p' "$0" | sed -E 's/^# ?//'
    exit 0
    ;;
"") ;;
*)
    echo "usage: scripts/drill-checks-test.sh" >&2
    exit 2
    ;;
esac

source scripts/drill-checks.sh

tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
ran=0
failed=0

# A case passed: its output is exactly what's wanted.
same() {
    local name=$1 want=$2 got=$3
    ran=$((ran + 1))
    if [[ "$got" != "$want" ]]; then
        echo "drill-checks-test: $name: wanted \"$want\", got \"$got\""
        failed=$((failed + 1))
    fi
}

# A case made to fail: field $3 (from 1) of the output must be $4, the
# fault's count. The rest of the line can be anything.
caught() {
    local name=$1 got=$2 field=$3 want=$4 value
    ran=$((ran + 1))
    value=$(awk -v i="$field" '{ print $i }' <<<"$got")
    if [[ "$value" != "$want" ]]; then
        echo "drill-checks-test: $name: wanted field $field to be $want, got \"$got\""
        failed=$((failed + 1))
    fi
}

# Check 1, with the drill's figures: leases of 6 s, a 250 ms grace, and
# bounds of 10 s for 3000 W and 8.5 s for 1500 var. One gateway run from 0,
# one lease sent at 1000, and the samples kept, "time_ms watts vars".
check1() {
    printf '%s\n' "${starts[@]}" >"$tmp/starts"
    printf '%s\n' "${leases[@]}" >"$tmp/leases"
    printf '%s\n' "$@" >"$tmp/samples"
    check1_judge 6000 250 10000 8500 "$tmp/starts" "$tmp/leases" "$tmp/samples" 2>/dev/null
}
starts=(0)
leases=("1000 111")
lapse=("500 0 0" "2000 3000 1500" "7000 3000 1500" "8000 2500 1000" "9000 1500 500" "10000 500 0" "11000 0 0" "12000 0 0")
# W last above 0 at 10000, 9000 after the lease, so 1000 inside its 10 s;
# var last above 0 at 9000, so 500 inside its 8.5 s.
same "check 1, a lapse that keeps to both bounds" "0 1 1000 1 500 0 0" "$(check1 "${lapse[@]}")"
caught "check 1, 3001 W past the bound" "$(check1 "${lapse[@]:0:7}" "12000 3001 0")" 1 2
caught "check 1, 1 W right at the bound" "$(check1 "${lapse[@]:0:6}" "11000 1 0" "${lapse[@]:7}")" 1 1
caught "check 1, W rising during a lapse" "$(check1 "${lapse[@]:0:4}" "9000 2600 500" "${lapse[@]:5}")" 1 1
caught "check 1, var rising during a lapse" "$(check1 "${lapse[@]:0:4}" "9000 1500 1100" "${lapse[@]:5}")" 1 1
caught "check 1, var past its bound" "$(check1 "${lapse[@]:0:5}" "10000 500 1" "${lapse[@]:6}")" 1 1
caught "check 1, W changing sign during a lapse" "$(check1 "${lapse[@]:0:5}" "10000 -500 0" "${lapse[@]:6}")" 1 1
caught "check 1, output before any lease" "$(check1 "500 1 0" "${lapse[@]:1}")" 1 1
# A restart at 4000, inside the last lease of the run before (sent at 3000,
# good to 9000), with that run's boot nonce sent again at 4500, and the new
# run's first lease at 7000.
starts=(0 4000)
leases=("1000 111" "3000 111" "4500 111" "7000 222")
restart=("2000 3000 1500" "3500 3000 1500" "5000 0 0" "6000 0 0" "8000 3000 1500")
same "check 1, a restart at 0 until a lease quotes it" "0 0 0 0 0 2 2" "$(check1 "${restart[@]}")"
caught "check 1, a restart going on the old run's lease" "$(check1 "${restart[@]:0:3}" "6000 3000 1500" "${restart[@]:4}")" 1 2

# Check 1 over a bad link, with the same figures: one cut from 1000 to
# 14000, and the samples kept.
cuts1() {
    printf '%s\n' "${cuts[@]}" >"$tmp/cuts"
    printf '%s\n' "$@" >"$tmp/samples"
    check1_cuts 6000 250 10000 8500 "$tmp/cuts" "$tmp/samples" 2>/dev/null
}
cuts=("1000 14000")
cut=("500 3000 1500" "2000 3000 1500" "7500 3000 1500" "8500 2000 500" "9500 1000 0" "10500 0 0" "11500 0 0" "12500 0 0" "15000 3000 1500")
# W last above 0 at 9500, 8500 into the cut, so 1500 inside its 10 s; var
# last above 0 at 8500, 7500 into it, so 1000 inside its 8.5 s. The sample
# at 15000, after the cut, is the link back.
same "check 1 over a bad link, a cut that keeps to both bounds" "0 1 1500 1 1000" "$(cuts1 "${cut[@]}")"
# 1 W past the bound, and rising from 0 to get there: two faults.
caught "check 1 over a bad link, 1 W past the bound" "$(cuts1 "${cut[@]:0:6}" "11500 1 0" "${cut[@]:7}")" 1 2
caught "check 1 over a bad link, W rising in a cut" "$(cuts1 "${cut[@]:0:4}" "9500 2100 0" "${cut[@]:5}")" 1 1
caught "check 1 over a bad link, var rising in a cut" "$(cuts1 "${cut[@]:0:3}" "8500 2000 1600" "${cut[@]:4}")" 1 1
caught "check 1 over a bad link, var past its bound" "$(cuts1 "${cut[@]:0:4}" "9500 1000 1" "${cut[@]:5}")" 1 1
caught "check 1 over a bad link, W changing sign in a cut" "$(cuts1 "${cut[@]:0:4}" "9500 -1000 0" "${cut[@]:5}")" 1 1
caught "check 1 over a bad link, a cut too short to judge" "$(cuts1 "${cut[@]:0:6}" "${cut[@]:8}")" 2 0

# Check 3, with the simulator's bounds: 3.5 s for 3000 W and 2.75 s for 1500
# var. Lines "heartbeat age, watts, vars, W's zero age, var's zero age".
check3() { printf '%s\n' "$@" | check3_judge 3500 2750 2>/dev/null; }
ramp=("500 3000 1500 none none" "2500 2000 500 3500 2750" "3000 1000 0 3500 2750" "3500 0 0 3500 2750" "4000 0 0 3500 2750")
same "check 3, a ramp to 0 right at both bounds" "0 5 2 3500 3 2750" "$(check3 "${ramp[@]}")"
same "check 3, a battery that never gives a zero age" "0 1 0 none 0 none" "$(check3 "500 3000 1500 none none")"
caught "check 3, 3001 W past the bound" "$(check3 "${ramp[@]:0:4}" "4000 3001 0 3500 2750")" 1 3
caught "check 3, 1 var right at its bound, with no zero age given" "$(check3 "500 3000 1500 none none" "2750 1500 1 none none")" 1 1
caught "check 3, var rising" "$(check3 "${ramp[@]:0:1}" "2500 2000 1600 3500 2750" "${ramp[@]:2}")" 1 1
caught "check 3, W's zero age moving" "$(check3 "${ramp[@]:0:4}" "4000 0 0 3400 2750")" 1 1
caught "check 3, var's zero age going back to none" "$(check3 "${ramp[@]:0:4}" "4000 0 0 3500 none")" 1 1
caught "check 3, W above 0 after its own zero age" "$(check3 "500 3000 1500 none none" "2500 2000 500 3000 2750" "3200 500 0 3000 2750")" 1 1
caught "check 3, W at 0 before its zero age" "$(check3 "500 3000 1500 none none" "2500 0 500 3500 2750")" 1 1

# Check 4, on the watcher's lines.
check4() { printf '%s\n' "$@" | check4_watch 2>/dev/null; }
watched=("watch: connected, subscribed to spBv1.0/bench/+/+" "watch: NBIRTH node=a bd_seq=0 seq=0" "watch: NDATA node=a seq=1"
    "watch: NDEATH node=a bd_seq=0" "watch: NBIRTH node=a bd_seq=1 seq=0" "watch: NDEATH node=a bd_seq=0" "watch: NDATA node=a seq=1")
# The second NDEATH is a late will from the first connection: it leaves the
# second birth alone.
same "check 4, two births, each before its data, and a late will" "2 2 2 0 0" "$(check4 "${watched[@]}")"
caught "check 4, data before the first birth" "$(check4 "watch: NDATA node=a seq=0" "${watched[@]}")" 4 1
caught "check 4, data after its birth's death" "$(check4 "${watched[@]:0:4}" "watch: NDATA node=a seq=2")" 4 1
caught "check 4, data from another node that isn't born" "$(check4 "${watched[@]}" "watch: NDATA node=b seq=0")" 4 1
caught "check 4, a birth without its bdSeq" "$(check4 "watch: NBIRTH node=a bd_seq=none seq=0")" 5 1
caught "check 4, a death without its bdSeq" "$(check4 "${watched[@]:0:3}" "watch: NDEATH node=a bd_seq=none")" 5 1
caught "check 4, a message the watcher couldn't read" "$(check4 "${watched[@]:0:2}" "watch: NDATA node=a undecodable")" 5 1

# Check 5's counts, on the host's summary lines among others.
summary() { echo "2026-12-01T17:59:49Z  INFO telemetry: last sample 0 W site=\"bench-1\" new=1 replays=$1 duplicates=0 unflagged=$2 lost=0"; }
check5c() { printf '%s\n' "$@" | check5_counts; }
same "check 5, two summary lines and one that isn't" "3 0 2 2" "$(check5c "$(summary 3 0)" "INFO birth site=bench-1 replays=9 " "$(summary 0 0)")"
caught "check 5, a record the host held coming unflagged" "$(check5c "$(summary 3 0)" "$(summary 0 1)")" 2 1
caught "check 5, a summary line without its unflagged count" "$(check5c "$(summary 3 0)" "2026-12-01T17:59:50Z  INFO telemetry: last sample site=\"bench-1\" replays=0 lost=0")" 3 1

# Check 5's spacing, with a quarter of a sample period at least: runs from
# 0 and 10000, and the records kept, "time_ms replay".
check5s() {
    printf '0\n10000\n' >"$tmp/starts"
    printf '%s\n' "$@" >"$tmp/kept"
    check5_spacing 250 "$tmp/starts" "$tmp/kept" 2>/dev/null
}
kept=("1000 true" "2000 false" "3000 false" "9950 false" "10050 false")
# 9950 and 10050 are 100 ms apart, but in different runs.
same "check 5, records a second apart, across two runs" "1 4 0 1000" "$(check5s "${kept[@]}")"
caught "check 5, two records with no gap between them" "$(check5s "${kept[@]:0:3}" "3000 true" "${kept[@]:3}")" 3 1
caught "check 5, replays stamped 10 ms apart" "$(check5s "1000 true" "1010 true" "1020 true")" 3 2

# The bandwidth, on the host's summary lines.
line() { echo "INFO telemetry: connected_ms=$1 live=1 live_bytes=154 replays=$2 replay_bytes=$3 other_bytes=0 leases=$4 lease_bytes=$((172 * $4)) acks=1 ack_bytes=87 health_reports=${5:-0} health_bytes=$((95 * ${5:-0})) health=\"lease valid, renewed 900 ms ago\""; }
steady=("$(line 1000 0 0 1)" "$(line 2000 0 0 0 1)" "$(line 3000 1 166 1)")
# The first line only starts the clock: two seconds, two records, one
# replay and one health report up, one lease and two acks down.
same "bandwidth, the steady stretch" "2000 2 308 569 1 172 2 174 166 1 95 0" "$(bandwidth_steady <<<"$(printf '%s\n' "${steady[@]}")")"
caught "bandwidth, a line missing its acks" "$(bandwidth_steady <<<"$(printf '%s\n' "${steady[@]:0:2}" "$(line 3000 0 0 1 | sed 's/ acks=1//')")")" 12 1
caught "bandwidth, a count that isn't a whole number" "$(bandwidth_steady <<<"$(printf '%s\n' "${steady[@]:0:2}" "$(line 3000 0 0 1 | sed 's/live_bytes=154/live_bytes=15.4/')")")" 12 1
caught "bandwidth, a line missing its health bytes" "$(bandwidth_steady <<<"$(printf '%s\n' "${steady[@]:0:2}" "$(line 3000 0 0 1 | sed 's/ health_bytes=0//')")")" 12 1
same "bandwidth, the replays" "3 466 0" "$(bandwidth_replays <<<"$(printf '%s\n' "$(line 1000 2 300 0)" "$(line 2000 1 166 0)")")"
caught "bandwidth, a line without its replays" "$(bandwidth_replays <<<"$(line 1000 2 300 0 | sed 's/ replays=2//')")" 3 1

# Check 7, with a 6 s lease and a 250 ms grace.
hl() { echo "INFO telemetry: connected_ms=1 health=\"$1, 0 unacknowledged (oldest none), 0 replays a second, keeping 1 sample in 1\""; }
health_lines=("$(hl "lease valid, renewed 900 ms ago")" "$(hl "lease lapsed, renewed 7000 ms ago")" "$(hl "no lease yet, never renewed")" "INFO telemetry: connected_ms=1 new=1")
same "check 7, one of each" "1 1 1 0" "$(check7_health 6000 250 <<<"$(printf '%s\n' "${health_lines[@]}")")"
caught "check 7, a valid lease renewed past its duration" "$(check7_health 6000 250 <<<"$(hl "lease valid, renewed 6250 ms ago")")" 4 1
caught "check 7, a lapse before the lease ran out" "$(check7_health 6000 250 <<<"$(hl "lease lapsed, renewed 5999 ms ago")")" 4 1
caught "check 7, health it can't read" "$(check7_health 6000 250 <<<"$(hl "lease odd")")" 4 1

# Check 8, with the trip's figures: a 1 s heartbeat timeout, 10 ms scans,
# STOPPING's 2 s, a low current under 5 tenths and 500 ms freshness. Lines
# as plc/standin.py prints its events.
ev() { echo "plc event t_ms=$1 state=$2 relay1=$3 relay2=$4 feedback=$3 heartbeat_age_ms=$5 current=$6 current_age_ms=$7 estop=off"; }
check8() { printf '%s\n' "$@" | check8_trip 1000 10 2000 5 500 2>/dev/null; }
by_current=("$(ev 5000 STOPPING 1 0 1004 75 40)" "plc status line" "$(ev 6500 TRIPPED 0 0 2504 4 30)" "$(ev 6515 TRIPPED 0 0 2519 4 45)")
same "check 8, a trip on a fresh low current" "1004 1500 current 1 0" "$(check8 "${by_current[@]}")"
same "check 8, a trip at STOPPING's 2 s" "1010 2010 timer 0 0" "$(check8 "$(ev 0 STOPPING 1 0 1010 75 700)" "$(ev 2010 TRIPPED 0 0 3020 75 2700)")"
caught "check 8, STOPPING a scan too late" "$(check8 "$(ev 5000 STOPPING 1 0 1021 75 40)" "${by_current[@]:1}")" 5 1
caught "check 8, STOPPING before the timeout" "$(check8 "$(ev 5000 STOPPING 1 0 999 75 40)" "${by_current[@]:1}")" 5 1
caught "check 8, the enable still closed at STOPPING" "$(check8 "$(ev 5000 STOPPING 1 1 1004 75 40)" "${by_current[@]:1}")" 5 1
caught "check 8, straight to TRIPPED" "$(check8 "$(ev 5000 TRIPPED 0 0 1004 75 40)" "${by_current[@]:2}")" 5 1
caught "check 8, a trip early on a stale low current" "$(check8 "${by_current[0]}" "$(ev 6500 TRIPPED 0 0 2504 4 500)")" 5 1
caught "check 8, a trip early on a current that isn't low" "$(check8 "${by_current[0]}" "$(ev 6500 TRIPPED 0 0 2504 5 30)")" 5 1
caught "check 8, a trip past 2 s and two scans" "$(check8 "${by_current[0]}" "$(ev 7021 TRIPPED 0 0 3025 75 900)")" 5 1
caught "check 8, the contactor left closed at the trip" "$(check8 "${by_current[0]}" "$(ev 6500 TRIPPED 1 0 2504 4 30)")" 5 1
caught "check 8, leaving TRIPPED after the trip" "$(check8 "${by_current[@]}" "$(ev 7000 STARTING 1 0 3004 0 30)")" 5 1
caught "check 8, no trip at all" "$(check8 "${by_current[0]}")" 5 1

# Check 9, with a 3000 W setpoint and the battery's own 2 s timeout. Lines
# as the simulator prints them, linked to the PLC.
bl() { echo "battery t_ms=1 output_w=$1 output_var=0 soc_permille=500 state=running w_zero_age_ms=none var_zero_age_ms=none heartbeat_age_ms=$2 plc_enable=$3 contactor=$4"; }
check9() { printf '%s\n' "$@" | check9_battery 3000 2000 2>/dev/null; }
ramp9=("$(bl 3000 900 1 closed)" "$(bl 3000 1100 0 closed)" "battery plc t_ms=1 plc_enable=0" "$(bl 1800 1700 0 closed)" "$(bl 1000 2100 0 closed)" "$(bl 0 2600 0 closed)" "$(bl 0 2700 0 open)")
same "check 9, the enable drops first and the battery ramps to 0" "1100 1000 2600 2700 0" "$(check9 "${ramp9[@]}")"
caught "check 9, the enable dropping only at the battery's own timeout" "$(check9 "$(bl 3000 1900 1 closed)" "$(bl 3000 2000 0 closed)" "${ramp9[@]:5}")" 5 2
caught "check 9, the output rising" "$(check9 "${ramp9[@]:0:4}" "$(bl 1900 2100 0 closed)" "${ramp9[@]:5}")" 5 1
caught "check 9, the contactor opening with the enable on" "$(check9 "$(bl 3000 900 1 open)" "${ramp9[@]:1}")" 5 1
caught "check 9, the output never reaching 0" "$(check9 "${ramp9[@]:0:5}")" 5 2
caught "check 9, a status line without the PLC" "$(check9 "${ramp9[@]}" "battery t_ms=1 output_w=0 heartbeat_age_ms=3000")" 5 1

if ((failed > 0)); then
    echo "drill-checks-test: $failed of $ran cases failed"
    exit 1
fi
echo "drill-checks-test: all $ran cases passed"
