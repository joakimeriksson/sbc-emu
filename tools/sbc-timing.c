/* sbc-timing: the markers of sbc-emu's Cortex-A53 timing model (docs/a53-timing.md), for a
 * program that measures part of itself.
 *
 * Each marker is a HINT instruction that a real Arm core executes as a NOP, so a program built
 * with them runs unchanged on the board. Under sbc-emu with --timing or --timing-paused:
 *
 *   sbc_timing_on()      the model starts (or goes on) timing; the JIT stops
 *   sbc_timing_off()     the model pauses (its caches and counts kept); the JIT runs again
 *   sbc_timing_reset()   the counts start again
 *   sbc_timing_report()  the model prints its counts on the emulator's stderr
 *
 * Built on the Pi (or with an aarch64 cross compiler):
 *   gcc -O2 -o sbc-timing sbc-timing.c                              # the command below
 *   gcc -O2 -shared -fPIC -DSBC_TIMING_LIB -o libsbctiming.so sbc-timing.c
 *
 * From a shell:    sbc-timing reset on; ./benchmark; sbc-timing off report
 * From Python:     t = ctypes.CDLL("./libsbctiming.so"); t.sbc_timing_reset(); t.sbc_timing_on()
 *                  ...; t.sbc_timing_off(); t.sbc_timing_report()
 * From C:          call the functions around the measured part.
 */
#include <stdio.h>
#include <string.h>

#if !defined(__aarch64__)
#error "sbc-timing is for 64-bit Arm (the emulated board)"
#endif

void sbc_timing_on(void) { __asm__ volatile("hint #124" ::: "memory"); }
void sbc_timing_off(void) { __asm__ volatile("hint #125" ::: "memory"); }
void sbc_timing_reset(void) { __asm__ volatile("hint #126" ::: "memory"); }
void sbc_timing_report(void) { __asm__ volatile("hint #127" ::: "memory"); }

#ifndef SBC_TIMING_LIB
int main(int argc, char **argv) {
    if (argc < 2) {
        fprintf(stderr, "usage: %s on|off|reset|report...\n", argv[0]);
        return 2;
    }
    for (int i = 1; i < argc; i++) {
        if (!strcmp(argv[i], "on")) sbc_timing_on();
        else if (!strcmp(argv[i], "off")) sbc_timing_off();
        else if (!strcmp(argv[i], "reset")) sbc_timing_reset();
        else if (!strcmp(argv[i], "report")) sbc_timing_report();
        else {
            fprintf(stderr, "%s: on, off, reset or report, not %s\n", argv[0], argv[i]);
            return 2;
        }
    }
    return 0;
}
#endif
