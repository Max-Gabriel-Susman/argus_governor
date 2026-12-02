# Failure modes

What can go wrong between the site and the primary host, how the gateway notices, what it does, and what shows it works. "Drill" means `scripts/outage-drill.sh`; tests are named with their crate.

Everything here protects the site's two promises:

1. Without a valid lease, the output only moves toward 0 W and 0 var.
2. Telemetry is kept until the host acknowledges it, the host stores each record once, and a sample lost before it was stored is counted and reported.

The drill checks both from the host's side: the output from the samples in the host's record file, against the leases the host's log says it sent. Samples are a second apart, so a rise between two of them is left to the core's property test. Its fifth phase adds a third check, from the battery simulator's side: with the gateway killed, the battery's own heartbeat timeout takes it to 0.

## The link

The JSON-lines link, which the gateway runs with `--uplink json`.

| Failure | Noticed by | What the gateway does | Shown by |
| --- | --- | --- | --- |
| The host stops, or the connection drops | the read ends, or connecting fails | Connects again every 1 to 2 s (1 s plus up to 1 s of jitter) and logs the outage once. Keeps recording samples. With no renewals the lease lapses within its duration, 6 s on the bench, and the output ramps to 0 W | drill, phase 1 |
| The host hangs: its process is stopped, but the kernel keeps its connections open and even accepts new ones | no acknowledgment for 5 s while records are out | Drops the connection, connects again, and sends everything unacknowledged once more, marked as replays | drill, phase 2; `a_silent_host_is_given_up_on_and_nothing_is_lost` (gateway) |
| The host stops reading, so writes block | a write that takes over 2 s | Drops the connection and connects again | `send_within` in the gateway's `link.rs` |
| Connecting hangs | a connect that takes over 2 s | Tries again | the connect timeout in the gateway's `link.rs` |
| An acknowledgment is lost | the record is still in the store | Sends it again after the next reconnect; the host drops it as a duplicate | drill, check 2; `after_a_reconnect_unacknowledged_records_go_up_again_as_replays` (gateway) |
| An acknowledgment arrives late, or reaches past what was sent | the outbox's two guards | A stale one changes nothing; one past what was sent deletes only what was sent | `a_stale_ack_changes_nothing`, `an_ack_never_reaches_past_what_was_sent` (core) |
| An acknowledgment names another stream | its stream ID | Ignores it, and logs it | the gateway's `link.rs` |
| A line from the host isn't a message | it doesn't parse | Skips it | `a_line_that_isnt_a_message_is_skipped` (uplink) |
| A line runs past 64 KiB | the receiver's limit | Ends the connection | `a_line_over_the_limit_ends_the_link` (uplink) |
| Many sites come back at once | | Jitter spreads their reconnects over a second, and each sends its backlog at 500 records a second at most | the gateway's `link.rs` |

## The Sparkplug uplink

The gateway's default uplink, whose rules are in [sparkplug.md](sparkplug.md). In place of the link above it runs MQTT over TLS through a broker, and the primary host's STATE takes the place of its acknowledgments as the sign it's there. "Drill over Sparkplug" means `scripts/outage-drill.sh --sparkplug`: phases 1 to 4 and checks 1 and 2 with both programs in their Sparkplug modes, plus check 4 (the host hears each NBIRTH before any data, and a killed gateway's will) and check 5 (replays flagged `is_historical`, with the times their samples were taken). `scripts/sparkplug-e2e.sh` runs the real gateway and the stand-in host together over it without failures, beyond each one leaving on Ctrl-C.

| Failure | Noticed by | What the gateway does | Shown by |
| --- | --- | --- | --- |
| The broker stops, or the connection to it drops | the MQTT session ends (the stream closes, no PINGRESP within 2 s of a ping, or a write the stream hasn't taken within 2 s, as when the broker stops reading) | Connects again every 1 to 2 s, logs the outage once and keeps recording samples. The broker publishes the site's will, its NDEATH, if the connection ended uncleanly. With no renewals the lease lapses | the gateway's `sparkplug.rs`; the will in `the_will_goes_out_when_a_connection_drops_and_not_after_a_disconnect` (mqtt); a broker that stops reading in `a_broker_that_stops_reading_ends_the_session` (mqtt, on a paused clock) |
| The primary host goes offline: its STATE says so, or its own will says it for it | the host's STATE topic | Publishes its NDEATH, disconnects, connects again and waits, with records kept in the store, until the STATE says online; then a new NBIRTH, under the next bdSeq, and everything unacknowledged again, flagged `is_historical` | drill over Sparkplug, phase 1 (the host killed, so its will says it) and phase 2 (below), with checks 1, 2, 4 and 5; `when_the_host_goes_offline_the_site_dies_and_is_born_again_with_its_records_as_history` (gateway) |
| The host hangs but its connection stays up, so its STATE still says online | nothing at the site | Keeps publishing; records stay in the store until acknowledged. The host stops renewing, so the lease lapses, which is the fail-safe behavior. There's no acknowledgment timeout as on the JSON-lines link. If the host's process is stopped, the broker gives up on it once it has been quiet for one and a half keepalives (7.5 s) and publishes its will, and the row above takes over | drill over Sparkplug, phase 2: the host frozen with SIGSTOP; on the bench the lease (6 s) runs out before the broker gives up on the host, and check 1 holds the output to its promise. A host that hangs while its MQTT task still answers pings isn't drilled |
| The gateway is killed (`kill -9`) while it's born | the broker, as the connection closes | Nothing: the broker publishes the gateway's will, the NDEATH with the bdSeq of its NBIRTH. The restarted gateway is born again (bdSeq starts at 0 with each start) and sends what's left in the store as replays | drill over Sparkplug, phase 4, with checks 2, 4 and 5 |
| A lease or command before the site is born, or part of a lease | the session | Refuses it, and logs it | the session's tests (sparkplug) |
| No certificates named: `--certs` left out, as on a command line written when JSON lines were the default | reading the command line | Doesn't start, and says to add `--certs DIR` or `--uplink json`; `--upstream` without `--uplink json` is refused the same way, rather than quietly choosing a link | `a_command_line_from_before_sparkplug_was_the_default_is_refused_saying_why` (gateway) |
| The certificates are missing or don't fit | reading them at the start | Doesn't start | `a_missing_file_is_named_in_the_error`, `a_key_that_isnt_the_certificates_is_refused` (mqtt) |
| The broker's certificate isn't from our authority, or the site's isn't | the TLS handshake | Refuses that broker and tries again; the bench's broker refuses a site it doesn't trust | `a_broker_with_a_certificate_from_another_authority_is_refused`, `a_client_certificate_from_another_authority_is_refused` (mqtt) |
| The gateway is stopped with Ctrl-C | the signal | Publishes its NDEATH and disconnects, for at most 2 s, so the host hears at once | `once_the_host_is_online_the_site_is_born_takes_a_lease_and_acks_empty_its_store` (gateway) covers the uplink's side; `scripts/sparkplug-e2e.sh` sends the real gateway SIGINT and checks that it exits 0, that the host hears the NDEATH, and that the broker logs a clean disconnect |

## Leases

| Failure | Noticed by | What the site does | Shown by |
| --- | --- | --- | --- |
| Renewals stop, for any reason above | expiry, measured from receipt on the gateway's boot clock (CLOCK_BOOTTIME) | Ramps to 0 W and 0 var at the ramp limit, 1 kW/s and 1 kvar/s on the bench, so from 3000 W and 1500 var it's at 0 W within the lease's duration plus 3 s of the last renewal, and at 0 var within the duration plus 1.5 s | drill, check 1, in every phase; property `no_output_without_a_valid_lease` (core) |
| The gateway restarts | it draws a new boot nonce | Starts at 0 W and 0 var, and a lease from before the restart can't be accepted, since it quotes the old boot nonce | drill, phase 3 and check 1; `a_lease_from_before_a_restart_is_refused` (core) |
| A lease that's late, repeated or out of order | its sequence number isn't above the last one accepted | Refuses it | `a_late_or_repeated_lease_changes_nothing` (core) |
| A lease from anyone but the primary host | its issuer | Refuses it | `only_the_primary_host_grants_leases` (core) |
| A lease longer than the site allows | its duration, over 10 s on the bench | Cuts it to the cap, which bounds how long a delayed lease can act | `a_long_lease_is_cut_to_the_maximum` (core) |
| The control loop runs late | | The link thread stamps each lease as it comes off the wire, so a lease waiting for the loop doesn't get its full duration from when the loop gets to it | `a_lease_is_stamped_when_it_arrives_not_when_it_is_taken` (gateway) |
| A host from before reactive power sends leases without `setpoint_var` | the field is missing | Takes the lease as 0 var | `a_lease_without_vars_from_an_older_host_means_0_var` (uplink) |
| The host restarts and forgets its lease numbers | the birth carries the last sequence the site accepted | The host carries on above it | the host's `serve` |
| The wall clock steps | leases use the boot clock only, which the wall clock doesn't move | Nothing; only the samples' timestamps move | `a_clock_that_steps_back_moves_nothing` (core) |

## The gateway

| Failure | Noticed by | What the gateway does | Shown by |
| --- | --- | --- | --- |
| A crash, a panic (the workspace aborts on panic) or `kill -9` | nothing needs to notice | Each sample is committed before the gateway goes on. A restart gets back the records, the stream ID, the last sequence number and the loss count, and sends what's left as replays under the same stream | drill, phase 4 and check 2; `records_and_their_stream_outlast_a_restart`, `the_loss_count_outlasts_a_restart` (gateway) |
| The gateway dies with a sample on its way to the store | | Lost by design. The control loop hands each sample to the link over a channel, and one still in the channel, normally none or one, dies with the process, with no sequence number and no count, since the count of what didn't fit is kept in memory until the link saves it | by design; nothing can show it |
| A power cut | | WAL with `synchronous=FULL` keeps every committed sample, as long as the disk honors its flushes | `on_disk_it_runs_in_wal_mode_with_full_sync_and_a_lock` (gateway) checks the settings; not drilled |
| A slow disk | | The link and the store run on a thread of their own, so a control step never waits for a commit | `scripts/outage-drill.sh --slow-disk`: with every fsync held up 2 s, the control loop keeps its 10 Hz, and leases hold the output at 3000 W and 1500 var, never below and never above, on every status line |
| The disk fails | SQLite errors | A sample it can't store is lost and counted, a failed delete is tried again at the next acknowledgment, a count it couldn't save is saved with the next one, and each kind of failure is logged when it starts and when it stops | `a_failed_write_changes_nothing`, `a_count_the_store_couldnt_save_is_saved_once_it_can` (gateway) |
| The disk fills up | SQLite reports it full | The same as a failing disk: each sample it can't store is lost and counted, and the count is saved once a write gets through again | the same tests, with writes made to fail; not drilled |
| An outage outlasts the store: a week of samples | the store's capacity | Keeps the oldest samples and loses new ones, counted; warns at four fifths full, and logs the count once there's room again | `a_full_store_refuses_a_record_until_there_is_room` (gateway), `a_full_store_keeps_its_records_and_counts_the_drop` (core) |
| The link falls behind the control loop | the 64-sample channel is full | Loses that sample, counted, and warns once per streak; the control loop never waits | `samples_that_never_reached_the_link_count_as_lost` (gateway) |
| Stdout stops taking log lines: a paused terminal, a pipe nobody reads, a busy journald | | The non-blocking writer drops lines instead of holding up a control step | checked by hand, with stdout jammed into a pipe nobody read; no test |
| A store from an earlier gateway, layout 1 or 2 | its layout version | Brings it up to layout 3 in place, in one transaction, keeping every record, the stream ID, the last sequence number and the loss count; the old records read back with 0 var | `a_layout_1_store_is_brought_up_to_date_and_keeps_its_records`, `a_layout_2_store_is_brought_up_to_date_and_keeps_its_records` (gateway) |
| The store can't be opened, or the file isn't a store | opening fails | Doesn't start, since someone has to look at it | `other_databases_are_left_alone` (gateway) |
| A damaged store | opening or reading fails | Planned: move the file aside and start a new stream, so a site with no one nearby carries on, with the loss reported. Today it doesn't start | not handled yet |
| A second gateway on the same store | the store's exclusive lock | The second one doesn't start | `a_second_gateway_cant_open_a_store_in_use` (gateway) |
| The machine it runs on suspends | the boot clock, which keeps counting through a suspend, where CLOCK_MONOTONIC (std's and tokio's `Instant`) stops | A lease received before the suspend has run out after it, so the first step after the wake takes the output toward 0 W and 0 var, by all the time that passed: from a lapsed lease that's straight to 0. The simulated battery counts the suspend as time run at the last output | `the_clock_keeps_counting_while_the_machine_is_suspended`, `a_lease_received_before_a_suspend_has_run_out_after_it` (gateway), on a stand-in for the kernel's two clocks; the real kernel's boot clock is read, but no real suspend has been tried |
| The control loop stalls, then runs again | the time since the last step | The first step after it moves the output away from 0 W and 0 var by 200 ms of ramp at most (200 W and 200 var), two of the loop's periods, and toward 0 by all the time that passed; then the ramp carries on as usual | `after_a_stall_the_output_moves_away_from_0_by_two_periods_worth` and the other stall tests in `dispatch.rs` (core), `a_stalled_control_loop_doesnt_jump_the_output` (gateway); property `no_output_without_a_valid_lease` (core); not drilled |
| The battery dies with the gateway | | The battery inside the gateway, the default, stops with it, and no drill can see the output while the gateway is down. With `--battery modbus` the battery is a process of its own with its own heartbeat timeout: once the gateway's beats stop, it ramps to 0 W and 0 var by itself and clears its setpoints (below) | drill, phase 5 and check 3, with each profile; the simulator alone: `when_the_heartbeat_stops_the_output_ramps_to_zero_by_itself`, `a_lost_heartbeat_clears_the_setpoints`, `a_setpoint_written_while_lost_waits_for_the_beat_that_revives` and the random runs in `test_battery.py`, and over Modbus TCP in `test_server.py` |

## The battery over Modbus

With `--battery modbus`, the battery is a process of its own behind its own controller, on the bench the battery simulator, and two things take it to 0: the gateway's controller, which needs a fresh state of charge to hold any output, and the battery's heartbeat timeout, which needs nothing from the gateway.

| Failure | Noticed by | What happens | Shown by |
| --- | --- | --- | --- |
| The gateway dies, or its control loop stops | the battery: the heartbeat counts control steps, so it stops changing | After its timeout (2 s on the bench) the battery ramps to 0 W and 0 var by itself, at its own ramp rate, and clears its setpoints, so a gateway that comes back starts from 0, or from the setpoint it writes before its first beat | drill, phase 5 and check 3: the gateway killed, from the simulator's own status lines, with each profile; `a_modbus_battery_is_asked_for_the_output_with_a_new_heartbeat_each_step` and, on the link itself, `the_link_writes_the_control_loops_heartbeat_however_many_exchanges_it_makes` (gateway); the simulator's tests above. A stalled control loop with the process still alive isn't drilled |
| The battery stops answering, or the connection drops | a request that fails or takes over 500 ms | The link drops the connection, logs the outage once and connects again every second. With no reading for 500 ms the state of charge is unknown, so the setpoints the battery is asked for ramp to 0 at the ramp limit; nothing reaches the battery meanwhile, so its own heartbeat timeout acts as well | `a_modbus_battery_that_stops_answering_is_ramped_to_0`; the reconnect after a failed request, shown with a refused write: `after_a_failed_exchange_the_link_connects_again_and_sets_the_battery_up_again` (gateway) |
| The battery isn't up when the gateway starts | connecting fails | Tries every second; with no reading, the output stays at 0 whatever the lease | `a_modbus_battery_that_never_answered_stays_at_0`, `a_closed_port_is_an_error` (gateway) |
| The battery refuses a write: a setpoint while it's locked, say | an exception in the reply | Drops the connection and connects again, which writes the enable, the gates and the write enable again, so a battery that locked itself is unlocked once more | `a_refused_write_is_an_error`, `after_a_failed_exchange_the_link_connects_again_and_sets_the_battery_up_again` (gateway), with each profile |
| A register the map names isn't there | exception 02 | The same as a refusal | `a_device_without_a_register_the_map_needs_is_an_error` (gateway) |
| A reading or a scale factor is the "not implemented" value, or a scale factor is out of range | the profile's decoding | A reading drops the connection, like a battery that stopped answering; a scale factor stops the connection from opening, so nothing is enabled | `a_reading_the_device_doesnt_implement_is_unreadable`, `a_scale_factor_the_device_doesnt_implement_stops_the_connection`, `scale_factors_that_cant_be_used_are_refused` and both profile properties (gateway) |
| The profile is missing or can't be used | reading it at the start | The gateway doesn't start | `profiles_the_gateway_cant_use_are_refused` (gateway) |
| A setpoint past what the register carries | the register's range | Held at the register's limit, never its "not implemented" value; the site's own limits keep it far inside that anyway | `a_setpoint_past_what_the_register_carries_is_held_at_its_limit` and the setpoint property (gateway) |

## The stand-in host

It isn't the product, but the drill leans on its behavior. It stores each record once by (site, stream, sequence), dropping duplicates and anything past a gap, so the site resends the missing record first. With `--record`, each record goes into a file, and the file is synced to disk before each acknowledgment, because the site deletes what an acknowledgment covers: the host never acknowledges a record it could still lose. A restart reads the file back, records written before samples had vars included. And it logs each lease just before it sends it, with the boot nonce the lease quotes and the time by the wall clock, which is what the drill's first check holds the output against; a host killed in between can only have logged a lease it didn't send. Shown by `each_record_is_stored_once_and_in_order`, `the_record_file_is_read_back_after_a_restart`, `a_record_file_from_before_reactive_power_still_reads_back` and `a_damaged_record_file_is_refused` (upstream), by the drill's phase 1, and by strace, which shows an fdatasync on the record file before each acknowledgment.

Its command port, when it's on, changes only what the host offers. A stray or repeated command moves one setpoint by one step, and the opposite command undoes it unless a limit cut it. A command past a limit or the rating is refused and sends no lease, and a line that isn't a command is refused the same way. The port listens only on a loopback address, and a line over 64 bytes ends the connection. However the setpoints move, the site still gets them only as leases, held to its own limits and ramp, and when the host stops, the last lease lapses as before. Shown by the stepping property and the tests in `setpoints.rs` and `commands.rs` (upstream), and by `a_command_changes_the_next_lease_at_once` (upstream).

With `--uplink sparkplug` it does the same over the broker, as the sites' primary host, and leans on Sparkplug's own signals besides. Its will is its STATE, offline and retained, with the timestamp of the online STATE it publishes after subscribing, so a host that dies without a word is still declared offline and its sites don't take the will for stale; on Ctrl-C it publishes the offline STATE itself before leaving. A site's NDEATH stops its leases, but only the NDEATH with the bdSeq of the site's latest NBIRTH, so a late will from an older connection leaves a newer birth alone. An NDATA out of order, or from a site it hasn't seen born, is dropped, and the site is asked once for a new NBIRTH, after which it sends everything unacknowledged again. If the broker goes, it connects again every second, forgets every site, and leases each again from its next NBIRTH. Shown by the five site tests in the host's `sparkplug.rs` and the property in `crates/sparkplug/tests/properties.rs`. `scripts/sparkplug-e2e.sh` checks its Ctrl-C path: the host exits 0, after a clean disconnect the broker logs. That the offline STATE went out first is shown only by `a_stopped_host_says_it_is_offline_and_its_sites_die`, which drives the module rather than the binary.

With `--input-node`, it also takes the decoder adapter's steps over the broker, and each is one command to the same desk as the command port's, so it can do no more than a command line can: one step, within the ranges and the rating, sent to the sites only as leases.

| Failure | Noticed by | What the host does | Shown by |
| --- | --- | --- | --- |
| A step arrives twice, or late: a broker's redelivery, or a step older than one already taken | its sequence, at or below the last one taken from the run | Skips it and logs why; the setpoints don't move and no lease goes out | `a_repeated_step_sequence_changes_nothing` (upstream); `the_adapters_steps_are_taken_once_each_in_order` (sparkplug); property `the_host_takes_the_adapters_steps_and_reads_its_sites_as_before` |
| The same NDATA delivered twice, or one lost | its seq, not one above the last | Drops it, step and all, and asks the adapter once for a new NBIRTH, which says the last step sent; the next step after it is taken once | `a_repeated_ndata_asks_the_adapter_for_a_new_birth_and_changes_nothing` (upstream); `a_step_out_of_order_is_dropped_and_a_rebirth_asked_for` (sparkplug) |
| A step from an adapter the host hasn't seen born: one born before the host was listening, say | no birth for the node | Drops it and asks once for a new NBIRTH | `data_from_an_adapter_that_isnt_born_brings_a_rebirth_request` (upstream) |
| A step from an older run of the adapter, after a restart | its run nonce, not the latest NBIRTH's | Skips it | `a_step_from_another_run_is_refused` (sparkplug) |
| The adapter dies | its NDEATH, published or the broker's will | Takes no steps until it's born again; the setpoints stay where they are, and leases go on carrying them | `the_adapters_death_ends_its_birth_and_its_steps` (sparkplug); the will itself is untested for this node, as below |
| The host's connection to the broker drops | the connection | Forgets every node, but keeps the last step taken from the adapter's run, so a step from before can't be taken again after the next NBIRTH | `forgetting_the_nodes_keeps_the_adapters_last_step` (sparkplug); not tested over a real broker |
| A step past a range or the rating | the desk | Refused and logged, as on the command port; no lease goes out | the desk's tests in `commands.rs` (upstream); not over the broker |

## The decoder input's adapter

`governor_input` only ever sends the host's four step commands, so whatever goes wrong here costs at most a step each time the filter fires, and the host's ranges, the site's limits and the leases hold as they always do.

| Failure | Noticed by | What the adapter does | Shown by |
| --- | --- | --- | --- |
| The front end sends a line that isn't a frame or `missed`, or one over 1024 bytes | the parser | Reports it with its line number and counts it as a missed bin, so it never votes and three in a row clear the window | `bad_input_never_fires_a_command`, `three_bad_lines_in_a_row_make_the_input_stale` (input); both properties |
| The front end sends probabilities that are NaN, negative or don't sum to 1 | the filter | Counts the frame as missed | `bad_input_never_fires_a_command` (input); the filter's tests |
| The front end goes quiet | nothing: the filter counts bins, not seconds | Fires nothing, since nothing arrives. When frames come again, the front end first writes `missed` for the bins lost in between, which make the input stale after three | by design; the front end's side is below |
| The front end exits | the end of stdin | Prints its counts and exits 0 | `every_line_after_the_priors_is_one_bin` (input) |
| The priors line is missing or unusable | line 1 | Doesn't start: exit 2 | `without_the_priors_first_nothing_runs` (input) |
| The host's command port is closed, or the host is gone | connecting fails | Reports the command as not sent and drops it, then carries on with the next bin | `a_command_the_host_cant_take_is_dropped_and_the_run_carries_on` (input) |
| The host hangs, or hangs up without a reply | no reply line within 2 s, or the end of the connection | The same: reported, dropped | `a_host_that_hangs_up_without_a_reply_is_an_error` (input); the 2 s timeout is untested |
| The host refuses a command at a limit | its `refused:` reply | Reports the reply; nothing is retried | `live_each_command_reaches_the_host_once_in_order` (input) shows replies reported |
| With `--sparkplug`: the broker can't be reached, or keeps the node waiting | connecting fails, or takes up to 2 s | Each command fired meanwhile is reported as not sent and dropped at once, never kept for when the node is born; it tries the broker again every second or two | `a_command_is_answered_at_once_while_the_broker_keeps_the_node_waiting` (input) |
| With `--sparkplug`: the primary host isn't online yet, or goes offline | its STATE: none yet, or offline | Not born, or publishes its NDEATH and disconnects: commands fired meanwhile are dropped and reported. When the host is online again, the new NBIRTH says the last step sent, so nothing dropped is sent late | `a_command_fired_before_the_host_is_online_is_dropped_never_queued`, `when_the_host_goes_offline_the_node_dies_drops_commands_and_is_born_again` (input) |
| With `--sparkplug`: the node's certificates are missing or broken | reading them, at start | Doesn't start: exit 1, naming the file | `the_node_reads_its_own_certificates_and_names_itself_after_the_group` (input) shows the file named |
| With `--sparkplug`: the front end exits, or Ctrl-C | the end of stdin, or the signal | Publishes the NDEATH and disconnects, within 2 s; at the end of stdin it prints its counts and exits 0, on Ctrl-C it exits 0 without them | `at_the_end_of_its_input_the_node_publishes_its_ndeath_and_gives_the_summary`, `an_interrupted_node_publishes_its_ndeath_and_gives_no_summary` (input) |
| With `--sparkplug`: the adapter dies without a word | the broker, after 1.5 keepalives (about 8 s) | Nothing: the broker publishes its NDEATH will | the same mechanism as the gateway's, shown there; untested for this node |

## The decoder input's front end

`decoder/front_end.py` only writes the adapter's input, so the most it can do wrong is make the filter fire, and that costs a step. Its tests are in `decoder/test_front_end.py`, run by hand like the rest of `decoder/`, not by CI. None of this has been seen against the live stack yet.

| Failure | Noticed by | What the front end does | Shown by |
| --- | --- | --- | --- |
| The model isn't the one the front end was built for: classes other than exactly 0 to 3, an input other than 192 wide, a layout that isn't the frame's fields over 96 channels, or no priors | the model checks, at start | Exits with the reason before it writes anything, so the adapter never starts | the `Model` tests, `a_bad_model_is_refused_before_anything_is_written` |
| Frames are lost on the way (the topic is best effort) | a step of more than one bin in the frames' `sample`, the bin number | Writes `missed` for each lost bin, up to 1200, before the next frame | `by_default_a_skipped_bin_number_is_a_missed_bin`, `by_default_a_gap_is_written_whole_up_to_the_longest`, `lost_frames_become_missed_bins_before_the_next_one`, `a_gap_is_written_whole_up_to_the_longest_and_no_further` |
| A frame arrives twice | the same `sample` | Drops it | `a_repeated_frame_is_dropped`, `by_default_a_repeated_bin_number_is_dropped` |
| The board or the replay restarts | a step backwards in `sample` | Writes 1200 `missed` lines, which clear the window and outlast any waiting period. With the default step of 1 that's all, since a step back reads as a gap longer than 1200 bins | `by_default_a_restarted_board_writes_the_longest_gap` |
| The step is wrong, or (with `--bin-samples` above 1) the board restarts or the index wraps off the grid | a step off the `--bin-samples` grid, or backwards | Writes 1200 `missed` lines and counts a jump; the first five jumps are also reported on stderr. With the default step there is no grid to leave: frames 1500 apart each get 1200 `missed` lines, with nothing on stderr until the counts at the end | `a_jump_off_the_grid_or_back_writes_the_longest_gap`, `the_sample_index_wraps_at_32_bits` |
| A frame has no channels, or a channel count other than the model's | the frame's `channel_count` | Writes `missed` for that bin | `an_empty_or_partial_frame_is_a_missed_bin_on_the_grid` |
| Frames stop altogether | nothing: the front end has no clock | Writes nothing, so nothing fires, and the host holds its setpoints | by design |
| The adapter exits | a broken pipe | Reports it, prints its counts and exits 1 | `when_the_adapter_stops_reading_the_front_end_says_so_and_exits_1` |

## Not handled yet

- Downsampling before the store fills, the plan's policy for long outages; today, new samples are lost, and counted, once it's full.
- A real host's side: its database. The stand-in host has TLS and Sparkplug B's STATE topic in its Sparkplug mode, but it isn't a real host.
- A link that's slow or lossy rather than down: the drill only cuts it (netem profiles are planned).
- Site control dying, with the PLC tripping on its own (drill 2): it needs the PLC (milestone 3b) and the node (milestone 5).
