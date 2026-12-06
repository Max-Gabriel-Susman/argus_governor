/* Runs the trip, as STruC++ compiles it, on a clock the caller steps:
   plc/check_trip.py loads this, built into a shared library with the C++
   that STruC++ generates from the project, and drives the program scan by
   scan.

   It does what the editor's Arduino glue (arduino_runtime_glue.cpp in
   OpenPLC Editor 4.4.0) does around the program, and no more: the
   configuration object g_config, a walk of its resources and tasks for
   the programs to run, and IEC time that moves one task interval per
   scan, after the scan, as the glue moves it. The HAL and Modbus are not
   here: the caller writes and reads the located variables between scans,
   where the board's inputs, outputs and Modbus server would. Each located
   variable's storage is the variable itself, as in the glue, which points
   its image tables at that same storage.

   The functions the caller uses have C names. */

#include "generated.hpp"

#include <cstdint>
#include <new>

/* generated_debug.cpp refers to it by this name and type. */
strucpp::Configuration_CONFIG0 g_config;

static uint64_t interval_ns;

/* The programs, and how often each runs, from the configuration: one task
   here, but walked as the glue walks it. */
static strucpp::ProgramBase* programs[16];
static uint32_t divisors[16];
static size_t program_count;
static uint64_t scan_counter;

static uint64_t gcd(uint64_t a, uint64_t b)
{
    while (b != 0) {
        uint64_t t = a % b;
        a = b;
        b = t;
    }
    return a;
}

static void discover(void)
{
    uint64_t base = 0;
    auto* resources = g_config.get_resources();
    for (size_t r = 0; r < g_config.get_resource_count(); ++r) {
        for (size_t t = 0; t < resources[r].task_count; ++t) {
            uint64_t interval = resources[r].tasks[t].interval_ns > 0 ? resources[r].tasks[t].interval_ns : 20000000ULL;
            base = base == 0 ? interval : gcd(base, interval);
        }
    }
    interval_ns = base == 0 ? 20000000ULL : base;
    program_count = 0;
    for (size_t r = 0; r < g_config.get_resource_count(); ++r) {
        for (size_t t = 0; t < resources[r].task_count; ++t) {
            auto& task = resources[r].tasks[t];
            uint64_t interval = task.interval_ns > 0 ? task.interval_ns : interval_ns;
            for (size_t p = 0; p < task.program_count && program_count < 16; ++p) {
                programs[program_count] = task.programs[p];
                divisors[program_count] = (uint32_t)(interval / interval_ns);
                ++program_count;
            }
        }
    }
}

extern "C" {

/* A power-up: the program's variables at their initial values, located
   ones included (none has one, so 0 or FALSE), and the clock at 0. The
   caller writes the inputs before the first scan, as the board reads them
   before every scan, the first included (the glue's updateInputBuffers):
   left at FALSE, the USER button's bit would read held, since the Opta's
   button reads TRUE at rest. */
void trip_power_up(void)
{
    g_config.~Configuration_CONFIG0();
    new (&g_config) strucpp::Configuration_CONFIG0();
    strucpp::__CURRENT_TIME_NS = 0;
    scan_counter = 0;
    discover();
}

/* One scan at the current time, then the clock moves one interval. A
   hosted build of the runtime throws on a fault it can't go on from (a
   board build calls iec_runtime_fault instead); that comes back as 0, so
   a check can't pass over one. */
int trip_scan(void)
{
    try {
        for (size_t i = 0; i < program_count; ++i) {
            if (divisors[i] == 0 || scan_counter % divisors[i] == 0) {
                programs[i]->run();
            }
        }
    } catch (...) {
        return 0;
    }
    ++scan_counter;
    strucpp::__CURRENT_TIME_NS += (int64_t)interval_ns;
    return 1;
}

/* The task interval in milliseconds, from the project's task. */
unsigned long trip_interval_ms(void)
{
    return (unsigned long)(interval_ns / 1000000ULL);
}

/* The located variables, by index: how many, and each one's address as
   area (0 I, 1 Q, 2 M), size (0 X, 2 W), byte index and bit index. */
unsigned trip_located_count(void)
{
    return (unsigned)strucpp::locatedVarsCount;
}

int trip_located_address(unsigned i, unsigned* area, unsigned* size, unsigned* byte_index, unsigned* bit_index)
{
    if (i >= strucpp::locatedVarsCount) return 0;
    const strucpp::LocatedVar& lv = strucpp::locatedVars[i];
    *area = (unsigned)lv.area;
    *size = (unsigned)lv.size;
    *byte_index = lv.byte_index;
    *bit_index = lv.bit_index;
    return lv.pointer != nullptr;
}

/* Reads and writes a located variable's storage: a BOOL for a bit, a
   16-bit word for a word, as the glue's image tables see them. */
int trip_located_read(unsigned i)
{
    const strucpp::LocatedVar& lv = strucpp::locatedVars[i];
    if (lv.size == strucpp::LocatedSize::Bit) return *(const uint8_t*)lv.pointer ? 1 : 0;
    return *(const int16_t*)lv.pointer;
}

void trip_located_write(unsigned i, int value)
{
    const strucpp::LocatedVar& lv = strucpp::locatedVars[i];
    if (lv.size == strucpp::LocatedSize::Bit) {
        *(uint8_t*)lv.pointer = value ? 1 : 0;
    } else {
        *(int16_t*)lv.pointer = (int16_t)value;
    }
}

}
