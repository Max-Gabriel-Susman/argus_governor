(* The PLC's trip: a stale heartbeat, a contactor that doesn't do what it's
   told, or a power-up de-energizes, and only a local reset brings it back.
   docs/register-map.md ("The PLC's trip") is the specification: its state
   table, timings and registers. Fail-safe behavior, not a certified
   safety function.

   Written for the Arduino Opta under OpenPLC Editor 4.4.0, which compiles
   it with STruC++ 0.8.1 (docs/references.md pins both). Standard IEC
   61131-3 Structured Text, with TON as the only function block: every TON
   is called once per scan, before the CASE, with its input computed from
   the state and the inputs; the CASE makes at most one transition; and the
   outputs are set after it from the state alone. The project's one task
   runs it every 10 ms.

   Holding register n is %MWn (the Modbus server publishes no %QW). The
   heartbeat, the current and its counter come in over Modbus; the reset
   button and the contactor's feedback are the Opta's USER button and
   input I1; relays 1 and 2 are the Opta's; the state and the three
   readbacks go out in holding registers 16 to 19. The board's other
   outputs, relays 3 and 4 and the four LEDs, are held off every scan:
   the board firmware may serve every output as a coil, and this way a
   Modbus write to one lasts a scan at most.

   A heartbeat that jumps trips it too, as a stale one does. The node's
   counter counts control steps, ten a second, and the PLC sees at most
   heartbeat_max_step (16) of them between two values it reads, so a
   change of 1 to 16, taken modulo 65536, is a beat, and any other
   change is a jump: a step back, two masters writing it in turn, or a
   node that restarted and began again. A jump clears heartbeat_seen, so
   the heartbeat is unhealthy until its next beat, and the state table
   does the rest: RUNNING goes to STOPPING, STARTING to TRIPPED, and
   TRIPPED stays latched until a local reset. A wrap from 65535 to 0, or
   from 32767 to -32768 as the INT reads it, is a step of 1. The first
   change after power-up has nothing to step from, so it's never a jump.
   It's on as shipped, and jump_trip_enabled set FALSE turns it off
   (docs/opta.md); docs/register-map.md derives the 16.

   The one exception is the missing-pulse output, off as shipped: with
   pulse_enabled set TRUE, relay 4 changes every 10 s for as long as the
   program scans, whatever the state, so an external missing-pulse relay
   can tell a running program from a stuck one (docs/opta.md).

   The state is an INT, 0 to 3, so the number can go out in a register as
   it is:
     0 TRIPPED   relay 1 open,   relay 2 open   (the state at power-up)
     1 STARTING  relay 1 closed, relay 2 open
     2 RUNNING   relay 1 closed, relay 2 closed
     3 STOPPING  relay 1 closed, relay 2 open
   Relay 1 is the contactor, relay 2 the battery controller's enable. *)

PROGRAM trip
  VAR
    heartbeat : INT AT %MW0; (* holding register 0: the node's counter; any change is a beat *)
    current : INT AT %MW8; (* holding register 8: the measured current, tenths of an amp, signed (simulated) *)
    current_count : INT AT %MW9; (* holding register 9: bumped with every write of the current *)
    reset_button : BOOL AT %IX0.0; (* the USER button: TRUE at rest, FALSE while held *)
    feedback_contact : BOOL AT %IX0.1; (* input I1, the contactor's feedback contact, TRUE while closed *)
    relay1 : BOOL AT %QX0.0; (* relay 1, the contactor *)
    relay2 : BOOL AT %QX0.1; (* relay 2, the enable *)
    relay3 : BOOL AT %QX0.2; (* relay 3, unused: held off *)
    relay4 : BOOL AT %QX0.3; (* relay 4: the missing-pulse output when pulse_enabled, otherwise held off *)
    led1 : BOOL AT %QX0.4; (* LED 1, unused: held off *)
    led2 : BOOL AT %QX0.5; (* LED 2, unused: held off *)
    led3 : BOOL AT %QX0.6; (* LED 3, unused: held off *)
    led4 : BOOL AT %QX0.7; (* LED 4, unused: held off *)
    state_out : INT AT %MW16; (* holding register 16: the state number, 0 to 3 *)
    relay1_out : INT AT %MW17; (* holding register 17: 1 while relay 1 is closed *)
    relay2_out : INT AT %MW18; (* holding register 18: 1 while relay 2 is closed *)
    feedback_out : INT AT %MW19; (* holding register 19: 1 while the feedback reads closed *)
    state : INT := 0;
    heartbeat_prev : INT := 0;
    heartbeat_seen : BOOL := FALSE;
    heartbeat_changed : BOOL := FALSE;
    heartbeat_healthy : BOOL := FALSE;
    heartbeat_step : DINT := 0; (* how far the heartbeat moved this scan, modulo 65536, 0 to 65535 *)
    heartbeat_jumped : BOOL := FALSE; (* this scan's change was more than a beat *)
    count_prev : INT := 0;
    count_seen : BOOL := FALSE;
    count_changed : BOOL := FALSE;
    current_fresh : BOOL := FALSE;
    current_low : BOOL := FALSE;
    feedback : BOOL := FALSE;
    reset_pressed : BOOL := FALSE;
    reset_prev : BOOL := TRUE; (* TRUE at power-up, so a button held through a power-up or an upload has to be released and pressed again *)
    reset_edge : BOOL := FALSE;
    heartbeat_quiet : TON; (* the heartbeat unchanged for 1 s: stale *)
    count_quiet : TON; (* the current's counter unchanged for 500 ms: stale *)
    settle : TON; (* STARTING, the feedback closed for 200 ms unbroken *)
    no_feedback : TON; (* STARTING, the feedback open for 500 ms *)
    start_limit : TON; (* STARTING for 1 s in all *)
    feedback_lost : TON; (* RUNNING, the feedback open for 100 ms *)
    stop_limit : TON; (* STOPPING for 2 s *)
    jump_trip_enabled : BOOL := TRUE; (* FALSE turns off the trip on a heartbeat that jumps *)
    pulse_enabled : BOOL := FALSE; (* TRUE turns the missing-pulse output on: relay 4 changes every 10 s *)
    pulse : BOOL := FALSE; (* the missing-pulse output's level *)
    pulse_timer : TON; (* 10 s between the pulse's changes *)
    heartbeat_max_step : DINT := 16; (* the largest change that is a beat, docs/register-map.md derives it; a constant, nothing writes it *)
  END_VAR

(* The inputs. The Opta's USER button reads TRUE at rest and FALSE while
   held (checked in the editor's debugger on the board), so it is inverted
   here: a press is the input going FALSE. *)
feedback := feedback_contact;
reset_pressed := NOT reset_button;
reset_edge := reset_pressed AND NOT reset_prev;
reset_prev := reset_pressed;

(* Healthy means changed within 1 s and at least once since power-up or
   the last jump: until the first change, a quiet timer alone would read
   healthy. The registers hold the node's 16-bit counter as an INT, so the
   step is worked out in DINT and taken modulo 65536: 0 is no change, 1 to
   heartbeat_max_step a beat, and anything else a jump. The first change
   after power-up or a jump has nothing to step from, so it's never one. *)
heartbeat_changed := heartbeat <> heartbeat_prev;
heartbeat_step := INT_TO_DINT(heartbeat) - INT_TO_DINT(heartbeat_prev);
IF heartbeat_step < 0 THEN
  heartbeat_step := heartbeat_step + 65536;
END_IF;
heartbeat_jumped := jump_trip_enabled AND heartbeat_seen AND heartbeat_step > heartbeat_max_step;
heartbeat_prev := heartbeat;
IF heartbeat_jumped THEN
  heartbeat_seen := FALSE;
ELSIF heartbeat_changed THEN
  heartbeat_seen := TRUE;
END_IF;
heartbeat_quiet(IN := NOT heartbeat_changed, PT := T#1s);
heartbeat_healthy := heartbeat_seen AND NOT heartbeat_quiet.Q;

(* The current reading is fresh on the same terms, by its counter. Low
   means under 0.5 A either way: 4 tenths or less in magnitude, so a
   reading out of range (-32768 among them) is never low. *)
count_changed := current_count <> count_prev;
count_prev := current_count;
IF count_changed THEN
  count_seen := TRUE;
END_IF;
count_quiet(IN := NOT count_changed, PT := T#500ms);
current_fresh := count_seen AND NOT count_quiet.Q;
current_low := current > -5 AND current < 5;

(* Every state timer, once per scan, before the CASE. *)
settle(IN := state = 1 AND feedback, PT := T#200ms);
no_feedback(IN := state = 1 AND NOT feedback, PT := T#500ms);
start_limit(IN := state = 1, PT := T#1s);
feedback_lost(IN := state = 2 AND NOT feedback, PT := T#100ms);
stop_limit(IN := state = 3, PT := T#2s);

(* The missing-pulse output's timer, which has nothing to do with the
   state: it runs while the pulse is on, its Q lasts one scan and
   restarts it on the next, and each Q changes the level, so the output
   changes every 10 s and a scan or so. *)
pulse_timer(IN := pulse_enabled AND NOT pulse_timer.Q, PT := T#10s);
IF pulse_timer.Q THEN
  pulse := NOT pulse;
END_IF;

CASE state OF
  0: (* TRIPPED, latched *)
    IF reset_edge AND heartbeat_healthy AND NOT feedback THEN
      state := 1;
    END_IF;
  1: (* STARTING: the tripping conditions come first *)
    IF NOT heartbeat_healthy OR no_feedback.Q OR start_limit.Q THEN
      state := 0;
    ELSIF settle.Q THEN
      state := 2;
    END_IF;
  2: (* RUNNING *)
    IF NOT heartbeat_healthy OR feedback_lost.Q THEN
      state := 3;
    END_IF;
  3: (* STOPPING: waits for the current to fall *)
    IF (current_fresh AND current_low) OR stop_limit.Q THEN
      state := 0;
    END_IF;
ELSE
  state := 0;
END_CASE;

(* The outputs, from the state alone. *)
relay1 := state = 1 OR state = 2 OR state = 3;
relay2 := state = 2;
state_out := state;
IF relay1 THEN relay1_out := 1; ELSE relay1_out := 0; END_IF;
IF relay2 THEN relay2_out := 1; ELSE relay2_out := 0; END_IF;
IF feedback THEN feedback_out := 1; ELSE feedback_out := 0; END_IF;

(* The missing-pulse output, off unless pulse_enabled. *)
relay4 := pulse_enabled AND pulse;

(* The outputs nothing here uses, held off every scan. *)
relay3 := FALSE;
led1 := FALSE;
led2 := FALSE;
led3 := FALSE;
led4 := FALSE;

END_PROGRAM