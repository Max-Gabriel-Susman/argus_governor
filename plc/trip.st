(* The PLC's trip: a stale heartbeat, a contactor that doesn't do what it's
   told, or a power-up de-energizes, and only a local reset brings it back.
   docs/register-map.md ("The PLC's trip") is the specification: its state
   table, timings and registers. Fail-safe behavior, not a certified
   safety function.

   Written for OpenPLC v3's runtime as a Modbus TCP slave, and compiled by
   its matiec (scripts/plc-check.sh pins both). Standard IEC 61131-3
   Structured Text, with TON as the only function block: every TON is
   called once per scan, before the CASE, with its input computed from the
   state and the inputs; the CASE makes at most one transition; and the
   outputs are set after it from the state alone.

   The state is an INT, 0 to 3, so the number can go out in a register as
   it is:
     0 TRIPPED   relay 1 open,   relay 2 open   (the state at power-up)
     1 STARTING  relay 1 closed, relay 2 open
     2 RUNNING   relay 1 closed, relay 2 closed
     3 STOPPING  relay 1 closed, relay 2 open
   Relay 1 is the contactor, relay 2 the battery controller's enable. *)

PROGRAM trip
  (* Inputs, written over Modbus. OpenPLC v3 serves %MWn as holding
     register 1024 + n. Each block sits on its own, away from the others. *)
  VAR
    heartbeat AT %MW0 : INT;      (* 1024: the node's counter; any change is a beat *)
    current AT %MW8 : INT;        (* 1032: the measured current, tenths of an amp, signed (simulated) *)
    current_count AT %MW9 : INT;  (* 1033: bumped with every write of the current *)
    reset_wire AT %MW16 : INT;    (* 1040: the reset pushbutton's wire, 1 while pressed (simulated) *)
    feedback_wire AT %MW24 : INT; (* 1048: the contactor's feedback contact, 1 while closed (simulated) *)
  END_VAR
  (* Outputs. %IWn is input register n, which clients can read but not
     write; %QX0.n is coil n, the relay outputs themselves. *)
  VAR
    state_out AT %IW0 : INT;      (* the state number, 0 to 3 *)
    relay1_out AT %IW1 : INT;     (* 1 while relay 1, the contactor, is closed *)
    relay2_out AT %IW2 : INT;     (* 1 while relay 2, the enable, is closed *)
    feedback_out AT %IW3 : INT;   (* 1 while the feedback reads closed *)
    relay1 AT %QX0.0 : BOOL;
    relay2 AT %QX0.1 : BOOL;
  END_VAR
  VAR
    state : INT := 0;

    heartbeat_prev : INT := 0;
    heartbeat_seen : BOOL := FALSE;
    heartbeat_changed : BOOL := FALSE;
    heartbeat_healthy : BOOL := FALSE;

    count_prev : INT := 0;
    count_seen : BOOL := FALSE;
    count_changed : BOOL := FALSE;
    current_fresh : BOOL := FALSE;
    current_low : BOOL := FALSE;

    feedback : BOOL := FALSE;
    reset_pressed : BOOL := FALSE;
    (* TRUE at power-up, so a button held through a power-up or a program
       upload has to be released and pressed again. *)
    reset_prev : BOOL := TRUE;
    reset_edge : BOOL := FALSE;

    heartbeat_quiet : TON;  (* the heartbeat unchanged for 1 s: stale *)
    count_quiet : TON;      (* the current's counter unchanged for 500 ms: stale *)
    settle : TON;           (* STARTING, the feedback closed for 200 ms unbroken *)
    no_feedback : TON;      (* STARTING, the feedback open for 500 ms *)
    start_limit : TON;      (* STARTING for 1 s in all *)
    feedback_lost : TON;    (* RUNNING, the feedback open for 100 ms *)
    stop_limit : TON;       (* STOPPING for 2 s *)
  END_VAR

  (* The inputs. Only exactly 1 counts as a closed contact or a pressed
     button, so a register holding anything else reads as open. *)
  feedback := feedback_wire = 1;
  reset_pressed := reset_wire = 1;
  reset_edge := reset_pressed AND NOT reset_prev;
  reset_prev := reset_pressed;

  (* Healthy means changed within 1 s and at least once since power-up:
     until the first change, a quiet timer alone would read healthy. *)
  heartbeat_changed := heartbeat <> heartbeat_prev;
  heartbeat_prev := heartbeat;
  IF heartbeat_changed THEN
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
END_PROGRAM

CONFIGURATION Config0
  RESOURCE Res0 ON PLC
    TASK scan(INTERVAL := T#10ms, PRIORITY := 0);
    PROGRAM trip0 WITH scan : trip;
  END_RESOURCE
END_CONFIGURATION
