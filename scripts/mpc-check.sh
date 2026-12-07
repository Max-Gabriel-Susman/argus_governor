#!/usr/bin/env bash
# The model predictive dispatch check: the stand-in host with --dispatch mpc
# leasing the gateway (its simulated node inside it) over JSON lines, the
# host following a profile. One command, ending in PASS or FAIL:
#
#     scripts/mpc-check.sh
#
# The profile, in steps of 2 s, is 0 W for 3 steps, 3000 W for 8, -2000 W
# for 8 and 0 W for 1, followed in a loop; the run lasts 42 s, just into
# the second loop, and the host plans 5 steps (10 s) ahead. It checks:
#   1. the host plans: each step's plan from the site's latest record, with
#      the solver converged every time;
#   2. every lease is one step's: its duration runs out at most the step and
#      the margin (2.5 s) after it was sent, and the gateway accepts every
#      one, refusing none;
#   3. the leases chain: from the first record that carries a lease, every
#      record carries one, so the site never lapses between steps;
#   4. the plan looks ahead: it starts discharging in a step whose
#      reference is still 0 W, ahead of the step up to 3000 W;
#   5. the site follows the plan uncut: the gateway comes within 10 W of
#      the profile's 3000 W and -2000 W at its lease and holds there (the
#      plan's smoothing closes the last few watts slowly, and it starts on
#      the next plateau before then), and whenever four records in a
#      row carry the same lease, the fourth's output is that lease's
#      setpoint (the plan moves at most 2000 W a step, which the site's
#      ramp covers in 2 s, so only a cut could leave it short).
#
# Everything goes in target/mpc-check, emptied first: the profile, the logs
# and the host's record file. MPC_PORT is the host's port (default 7430).

set -euo pipefail
cd "$(dirname "$0")/.."

target="${CARGO_TARGET_DIR:-target}"
bin="$target/debug"
dir="$target/mpc-check"
port="${MPC_PORT:-7430}"
host_log="$dir/host.log"
gateway_log="$dir/gateway.log"
records="$dir/records.jsonl"
profile="$dir/profile.txt"
host_pid=
gateway_pid=

say() {
    printf 'mpc-check: %s\n' "$*"
}

fail() {
    printf 'mpc-check: FAIL: %s\n' "$*" >&2
    printf 'mpc-check: the logs are in %s\n' "$dir" >&2
    exit 1
}

cleanup() {
    for pid in $gateway_pid $host_pid; do
        { kill -KILL "$pid" && wait "$pid"; } 2>/dev/null || true
    done
}
trap cleanup EXIT
trap 'exit 130' INT TERM

say "building"
cargo build --quiet -p governor_upstream -p governor_gateway
rm -rf "$dir"
mkdir -p "$dir"
{
    echo "# 2 s steps: rest, discharge, charge, rest"
    for _ in 1 2 3; do echo 0; done
    for _ in 1 2 3 4 5 6 7 8; do echo 3000; done
    for _ in 1 2 3 4 5 6 7 8; do echo -2000; done
    echo 0
} >"$profile"

"$bin/governor_upstream" --listen "127.0.0.1:$port" --record "$records" \
    --dispatch mpc --step 2000 --lease-margin 500 --horizon 5 --profile "$profile" \
    >"$host_log" 2>&1 &
host_pid=$!
for _ in $(seq 50); do
    grep -q "waiting for sites" "$host_log" && break
    kill -0 "$host_pid" 2>/dev/null || fail "the host stopped: $(tail -n 2 "$host_log")"
    sleep 0.1
done
grep -q "waiting for sites" "$host_log" || fail "the host isn't waiting for sites"
"$bin/governor_gateway" --uplink json --upstream "127.0.0.1:$port" --store "$dir/telemetry.db" \
    >"$gateway_log" 2>&1 &
gateway_pid=$!
say "the host follows the profile and the gateway is leased by it; watching for 42 s"
sleep 42
# The gateway stops cleanly on an interrupt. The host, started in the
# background of a script, ignores one, so it gets a terminate.
kill -INT "$gateway_pid" 2>/dev/null || true
kill -TERM "$host_pid" 2>/dev/null || true
for pid in $gateway_pid $host_pid; do
    wait "$pid" 2>/dev/null || true
done
gateway_pid=
host_pid=

# 1. Plans.
plans=$(grep -c "planned 5 steps" "$host_log" || true)
unconverged=$(grep "planned 5 steps" "$host_log" | grep -c "converged=false" || true)
((plans >= 18)) || fail "the host made $plans plans in 42 s of 2 s steps"
((unconverged == 0)) || fail "$unconverged of $plans plans ended with the solver short of its tolerance"
say "check 1, the host plans: $plans plans, one a step from the site's latest record, all converged: PASS"

# 2. Each lease is one step's, and the gateway takes them all.
leases=$(grep -c "sending a lease" "$host_log" || true)
durations=$(sed -nE 's/.*sending a lease .* duration_ms=([0-9]+).*/\1/p' "$host_log")
((leases >= 50)) || fail "the host sent $leases leases in 42 s; three a step would be about 63"
if [[ $(grep -c . <<<"$durations") != "$leases" ]]; then
    fail "not every lease line names its step and duration"
fi
longest=$(sort -n <<<"$durations" | tail -n 1)
((longest <= 2500)) || fail "a lease of $longest ms outlasts its step and the margin"
accepted=$(grep -c "lease accepted" "$gateway_log" || true)
refused=$(grep -cE "lease rejected|didn't answer the lease" "$gateway_log" || true)
((refused == 0)) || fail "the gateway refused $refused leases: $(grep -m1 -E "lease rejected|didn't answer the lease" "$gateway_log")"
((accepted >= leases - 3)) || fail "the host sent $leases leases, the gateway accepted $accepted"
say "check 2, every lease is one step's: $leases sent, none longer than $longest ms, $accepted accepted and none refused: PASS"

# 3 to 5, from the host's record file.
python3 -I - "$records" "$host_log" <<'EOF' || fail "see above"
import json
import re
import sys

records, host_log = sys.argv[1], sys.argv[2]
samples = [json.loads(line)["sample"] for line in open(records) if line.strip()]
if len(samples) < 30:
    print(f"mpc-check: only {len(samples)} records", file=sys.stderr)
    sys.exit(1)

# 3. Once a lease arrives, every record carries one.
first = next((i for i, s in enumerate(samples) if s["lease_w"] is not None), None)
if first is None:
    print("mpc-check: no record carries a lease", file=sys.stderr)
    sys.exit(1)
gaps = [i for i, s in enumerate(samples[first:], first) if s["lease_w"] is None]
if gaps:
    print(f"mpc-check: records {gaps[:5]} carry no lease: the site lapsed between steps", file=sys.stderr)
    sys.exit(1)
print(f"mpc-check: check 3, the leases chain: records {first + 1} to {len(samples)} all carry a lease: PASS")

# 4. A plan that discharges while its reference is still 0 W.
plan = re.compile(r"planned 5 steps.* step=(\d+) .*reference_w=(-?\d+) setpoint_w=(-?\d+) ")
ahead = []
for line in open(host_log):
    m = plan.search(line)
    if m and int(m.group(2)) == 0 and int(m.group(3)) > 0:
        ahead.append((int(m.group(1)), int(m.group(3))))
if not ahead:
    print("mpc-check: no plan discharged ahead of the step up", file=sys.stderr)
    sys.exit(1)
step, watts = ahead[0]
print(f"mpc-check: check 4, the plan looks ahead: step {step}, still 0 W in the profile, leased {watts} W: PASS")

# 5. The planned plateaus are reached and held, and a lease held across
# four records is reached.
for want in (3000, -2000):
    held = sum(
        1
        for s in samples
        if s["lease_w"] is not None and abs(s["lease_w"] - want) <= 10 and s["output_w"] == s["lease_w"]
    )
    if held < 3:
        print(f"mpc-check: the gateway held within 10 W of {want} W at its lease in {held} records, not 3 or more", file=sys.stderr)
        sys.exit(1)
short = [
    (i + 1, d["output_w"], d["lease_w"])
    for i, (a, b, c, d) in enumerate(zip(samples, samples[1:], samples[2:], samples[3:]), 3)
    if a["lease_w"] == b["lease_w"] == c["lease_w"] == d["lease_w"] is not None
    and d["output_w"] != d["lease_w"]
]
if short:
    print(f"mpc-check: held leases the output never reached (record, W, lease W): {short[:3]}", file=sys.stderr)
    sys.exit(1)
print("mpc-check: check 5, the site follows the plan uncut: it held within 10 W of 3000 W and -2000 W, and reached every lease it held for four records: PASS")
EOF

say "PASS; the logs are in $dir"
