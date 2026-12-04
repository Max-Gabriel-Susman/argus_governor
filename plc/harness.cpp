/* Runs the trip, as matiec compiles it, on a clock the caller steps:
   plc/check_trip.py loads this, built into a shared library with matiec's
   generated Config0.c and Res0.c, and drives the program scan by scan.

   It does what OpenPLC's runtime does around the program, and no more:
   storage for each located variable, the pointer the program reads it
   through, and a clock that moves one task interval per scan. Each scan
   runs at the current time, then the time moves on, as in the runtime's
   main loop. Modbus is not here: the caller writes and reads the located
   variables between scans, where the runtime's Modbus server would.

   Built as C++ with OpenPLC's headers, as the runtime builds the program.
   The three functions the caller uses have C names; the variables keep
   theirs anyway, since C++ leaves global variable names alone. */

#include "iec_std_lib.h"

TIME __CURRENT_TIME;
BOOL __DEBUG;

extern unsigned long long common_ticktime__;
void config_init__(void);
void config_run__(unsigned long tick);

/* Storage for each located variable, and the pointer the program uses,
   which plc/check_trip.py also finds by name (__MW0, __IW0, __QX0_0...). */
#define __LOCATED_VAR(type, name, ...) type __##name; type *name = &__##name;
#include "LOCATED_VARIABLES.h"
#undef __LOCATED_VAR

static unsigned long tick;

extern "C" {

/* A power-up: every located variable 0, the clock at 0, and the program's
   own variables at their initial values. */
void trip_power_up(void)
{
#define __LOCATED_VAR(type, name, ...) __##name = 0;
#include "LOCATED_VARIABLES.h"
#undef __LOCATED_VAR
    __CURRENT_TIME.tv_sec = 0;
    __CURRENT_TIME.tv_nsec = 0;
    tick = 0;
    config_init__();
}

/* One scan at the current time, then the clock moves one interval. */
void trip_scan(void)
{
    config_run__(tick++);
    __CURRENT_TIME.tv_nsec += (long)common_ticktime__;
    while (__CURRENT_TIME.tv_nsec >= 1000000000L) {
        __CURRENT_TIME.tv_nsec -= 1000000000L;
        __CURRENT_TIME.tv_sec += 1;
    }
}

/* The task interval in milliseconds, from the program's TASK. */
unsigned long trip_interval_ms(void)
{
    return (unsigned long)(common_ticktime__ / 1000000ULL);
}

}
