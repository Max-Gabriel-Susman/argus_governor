(* The hang test: not the trip, and never for the panel in service.
   It closes relay 1, scans normally for 5 s so the output reaches the
   relay, then stops in a loop that never ends, as a program with a bug
   might. What the Opta does next is the result: whether relay 1 stays
   closed, whether Modbus goes quiet, and whether anything restarts the
   board. docs/opta.md ("The hang test") has the steps.

   Kept out of the trip's project on purpose: this project builds and
   uploads on its own, and putting the trip back is a build and upload
   of plc/governor_plc. *)

PROGRAM hang
  VAR
    relay1 : BOOL AT %QX0.0; (* relay 1, closed from the first scan *)
    settle : TON; (* 5 s of normal scans, so relay 1 is written to the board *)
  END_VAR

relay1 := TRUE;
settle(IN := TRUE, PT := T#5s);
IF settle.Q THEN
  WHILE TRUE DO END_WHILE;
END_IF;

END_PROGRAM