# Leases

This is the lease contract as it's built and tested today: what a lease carries, when the site accepts one, how long it holds, and what happens when the host stops renewing. Each rule names the code that enforces it and the tests that check it. The README's [leases and limits](../README.md#leases-and-limits) says the same more briefly, with the state table.

The contract is between the primary host, which grants the power, and the site, which runs only while a grant is in force. Today the site is `governor_gateway`; from milestone 5 the node takes the same rules over, since they live in `governor_core`, which does no I/O and is handed the time.

## What a lease carries

| Field | Meaning | JSON lines | Sparkplug B |
| --- | --- | --- | --- |
| issuer | who granted it | `issuer` | `Lease/issuer`, UInt16 |
| boot nonce | the start of the site it's for | `boot_nonce` | `Lease/boot_nonce`, UInt64 |
| sequence | its place among this start's leases | `sequence` | `Lease/sequence`, UInt32 |
| real power setpoint | watts, positive discharges | `setpoint_w` | `Lease/setpoint_w`, Int32 |
| reactive power setpoint | vars, positive injects | `setpoint_var` (0 if absent) | `Lease/setpoint_var`, Int32 |
| duration | how long both setpoints hold, from receipt | `duration_ms` | `Lease/duration_ms`, UInt32 |

The struct is `governor_core::lease::Lease`. Over JSON lines it's a `lease` message (`governor_uplink::FromHost`); over Sparkplug it's six metrics, applied only when all six arrive in one NCMD, each once and each with a value its datatype holds ([docs/sparkplug.md](sparkplug.md#the-lease)). Part of a lease is refused whole and never applied in part.

## When a lease is accepted

`Leases::offer`, in `crates/core/src/lease.rs`, accepts a lease only when all of these hold, and otherwise returns why (`Rejected`) and changes nothing, so whatever lease was in force stays as it was:

1. **The issuer is the primary host.** The site is told its host's issuer ID when it starts (`HOST`, 1, in `crates/node/src/site.rs`). Test: `only_the_primary_host_grants_leases`.
2. **It quotes this start's boot nonce.** The site draws a fresh random nonce at every start and tells the host in its birth (the JSON-lines birth message, or the NBIRTH's `Site/boot_nonce`), so a lease recorded before a restart can't count after it. The nonce is below 2^53 (`BootNonce::from_random`), so a host that holds it as a signed 64-bit integer or a double quotes it back unchanged. Tests: `a_lease_from_before_a_restart_is_refused`, `a_boot_nonce_from_any_random_number_is_below_2_to_the_53`, `every_boot_nonce_drawn_fits_a_signed_64_bit_integer_and_a_double`.
3. **Its sequence is above the last one accepted.** A lease that arrives late or twice can't take effect. The birth carries the last sequence accepted (`Site/last_lease_sequence`), so a host that restarted numbers its leases above it without keeping state of its own. Test: `a_late_or_repeated_lease_changes_nothing`.
4. **Its duration is above zero.** Test: `a_zero_duration_grants_nothing`.

## How long it holds

- **Duration from receipt.** A lease carries a duration, not an expiry time. The site counts it from when the lease came off the wire, on its own monotonic clock, so the host's clock and the site's never need to agree. The link stamps each lease as it reads it, before any store write, and the gateway relays it to the node with the time it held it taken off, so neither a slow disk nor a late relay stretches it. Tests: `a_lease_holds_for_its_duration_from_receipt`, `a_lease_is_relayed_with_the_time_it_was_held_taken_off` (node), `a_lease_is_stamped_when_it_arrives_not_when_it_is_taken` (JSON lines), `a_lease_is_stamped_when_its_ncmd_arrives_not_when_it_reaches_the_lease` (Sparkplug), `a_slow_store_doesnt_hold_up_leases`.
- **A local cap.** The duration is cut to the site's own maximum first: 10 s on the node (`MAX_LEASE`). That bounds how long a delayed or forged lease can keep the power on, whatever it asks for. Test: `a_long_lease_is_cut_to_the_maximum`.
- **Suspend counts.** The gateway's clock is CLOCK_BOOTTIME, which keeps counting while the machine is suspended, so a lease received before a suspend has run out after it. Test: `a_lease_received_before_a_suspend_has_run_out_after_it`.
- **A renewal replaces it.** Each accepted lease replaces the setpoints and the expiry of the one before. Test: `a_renewal_replaces_the_setpoint_and_the_expiry`.

## Renewal

Only the primary host issues leases; the site never renews one itself. The stand-in host (`governor_upstream`) renews three times per duration: with the default 6 s lease, every 2 s, so one lost renewal doesn't cost the site its power. A command that changes the setpoints sends a fresh lease at once and the next renewal a third of the duration after it. Tests: `a_command_changes_the_next_lease_at_once` (both modes), `renewals_keep_the_output_up`.

The site reports when it last renewed: the health report's `since_renewal_ms`, by the gateway's clock, and its lease state ([the README](../README.md#store-and-forward), [docs/sparkplug.md](sparkplug.md#site-health)).

## What happens on a lapse

When the lease runs out, both setpoints go with it, and the target is 0 W and 0 var. The output doesn't drop at once: it ramps to 0 at the full ramp rate, 1 kW a second on the bench (`LIMITS.max_ramp`), so a 5 kW output reaches 0 W within 5 s of the lapse, and reactive power the same way. It stays at 0 until a new lease is accepted. Without a known state of charge the target is 0 too, lease or not. A step after a stalled control loop moves the output away from 0 by at most two loop periods of ramp (200 ms, `max_step_interval`), but toward 0 by all the time that passed. Tests: `a_lapsed_lease_ramps_the_output_down_to_zero`, `a_lapsed_lease_takes_reactive_power_to_zero_too`, `a_lease_over_com3_ramps_the_simulated_battery_and_a_lapse_ramps_it_to_0` (node), `the_node_inside_the_gateway_takes_a_lease_through_its_own_slave_and_lets_it_lapse` (gateway), and the property test `no_output_without_a_valid_lease` in `crates/core/tests/properties.rs`, which checks after every step of random sequences that without a valid lease the output only moves toward 0.

That's the lease's fail-safe behavior, and it doesn't depend on the link: the host can die, freeze, or lose the network, and the site reaches 0 within the lease's duration plus the ramp. The outage drill's check 1 holds the gateway to that bound across four real outages, over JSON lines, over Sparkplug and over a flapping link (`scripts/outage-drill.sh`).

On a restart the site starts with no lease and a new boot nonce, so it stays at 0 until the host leases it again, whatever it held before (the drill's check 1 counts those samples too).

## What isn't covered

- The leases aren't signed. The boot nonce and the sequence stop replays, and the limits stop any lease from commanding more than the site allows, but anyone who can reach the link can grant power within them. The Sparkplug link is TLS 1.3 with client certificates on both ends, which is the protection today; the JSON-lines link has none.
- There's one primary host. A second issuer's leases are refused; handing over to another host isn't designed yet.
- None of this has run on the box yet: it's checked in unit, property and drill tests on Ubuntu and in CI.
