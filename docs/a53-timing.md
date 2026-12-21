# Cortex-A53 timing model (`--timing`)

Without it, the emulator's virtual time is one nanosecond per retired instruction: right for
running software, but not for asking how long the software takes on the board. With `--timing`, the
Raspberry Pi 3 boards (`--board pi3b`, all four models; the Zero 2 W is `--model zero2w`) charge
every instruction what it would cost on the BCM2837's Cortex-A53 cluster, at the model's clock
(1000 MHz on the Zero 2 W, 1200 on the 3B, 1400 on the 3B+ and 3A+). The guest's clocks
(`clock_gettime`, `/proc/uptime`, the generic timer) then read modelled time, so a benchmark
inside the guest reports the modelled latency without changes.

It is **cycle-approximate, and not calibrated yet**: its figures are the A53's published
latencies (through LLVM's scheduling model), the BCM2837's cache geometry and estimates for the
rest. Until it is checked against a board, treat its absolute numbers as an estimate and its
relative ones (model A against model B, int8 against float) as the more reliable part.

```sh
sbc-emu run --board pi3b --model zero2w --sd cache/os/raspios-lite.img --timing
```

At the end of a run, the report has per core: cycles, instructions, IPC and the share issued in
pairs, L1 instruction and data miss rates, L2 accesses and misses, DRAM traffic, prefetches, branch
mispredictions, TLB walks, exceptions, and where the stalls were (front end, memory, dependencies,
busy units).

Code: `arm-a64/src/timing.rs` (the model, the markers), its hooks in `arm-a64/src/exec.rs`
(fetch, loads, stores, the markers), `cpu.rs` (interrupts, the JIT bypassed), `mmu.rs` (the walk's
descriptor addresses, TLBIs), the three JITs (they leave the markers to the interpreter);
`bcm2837::Machine::enable_timing` and `timing_command`; `cli/src/pi3.rs` (`--timing`,
`--timing-paused`), the `timing` script command (`cli/src/serial_board.rs`); `tools/sbc-timing.c`
(the guest's side). Tests: `arm-a64/tests/timing.rs` (assembled programs: issue width, latencies,
a DRAM pointer chase, the prefetcher, virtual time, the markers), the unit tests in `timing.rs`
(the decoder's registers and units, LRU, DRAM bandwidth, the predictor), and
`timing_markers_time_only_the_marked_part` in `bcm2837/src/machine.rs`.

## Measuring a program

While the model is on, the interpreter runs every instruction (no JIT): about 2.6 times the plain
interpreter's host time, which is itself ~15 times the JIT's. Time only what you measure:

- **`--timing-paused`**: the model is there but off, and the JIT runs, until something turns it on:
  - the script's `timing on`, `timing off`, `timing reset` (the counts start again) and
    `timing report` (prints them);
  - or the guest's own markers, the same four as `HINT #124` .. `#127`. A real Arm core executes
    these as NOPs, so the same binary runs on the board. `tools/sbc-timing.c` has them as C
    functions (also as a shared library for Python's `ctypes`) and as a command:

    ```c
    sbc_timing_reset(); sbc_timing_on();
    run_inference();
    sbc_timing_off(); sbc_timing_report();
    ```

  While off, the model keeps its caches and counts (warm, but it has not seen what ran meanwhile).
- **`--timing`**: the model is on from the start.

```sh
# boot and load with the JIT, time only the marked part (the report on stderr at each
# sbc_timing_report() and at exit)
sbc-emu run --board pi3b --model zero2w --sd my.img --timing-paused
```

A snapshot works too: boot with the JIT, `save` at the prompt, and `--restore` it with
`--timing` or `--timing-paused` for each measurement (the caches, TLBs and predictors start cold).

On the Zero 2 W with the BusyBox initramfs, a 40,000-iteration shell loop between a script's
`timing on` and `timing off` after a JIT boot: the boot to the prompt took 1.4 s of host time; the
loop 0.82 s of modelled time (the same as restored from a snapshot taken at the prompt), 671
million instructions, 48 s of host CPU time (18 s interpreted without the model).

Compare runs that start from the same snapshot: a machine that reached the prompt another way
(booted under the model, other background work) is in another state. On the Zero 2 W with the
BusyBox initramfs, a 200,000-iteration shell loop took 4.14 s of modelled time restored from a
snapshot, 4.75 s with the whole boot under the model; each repeats exactly.

Memory use (RSS, `/proc/meminfo`) does not depend on the model: the guest runs the same software
in the same 512 MiB either way.

## What is modelled

| Part | Model | Source |
|---|---|---|
| Issue | in order, two per cycle when the units allow: two integer ALUs, one multiplier, one divider, one load/store unit, one branch unit, two 64-bit FP/NEON lanes (a 128-bit operation takes both) | Cortex-A53 TRM; LLVM `AArch64SchedA53.td` |
| Latencies | ALU 1 (2 with a shifted or extended operand), multiply 3 (32-bit) / 4 (64-bit, the unit busy 2 cycles), divide 8 / 12, load-to-use 3 (4 for FP/NEON registers, 3 + n for LDn structures), FP add/multiply/convert 4, FMLA 8 with the accumulator forwarded after 4, NEON integer 3, NEON multiply 4, FP divide and square root as LLVM measured (13–22 cycles, the unit busy most of it) | LLVM's A53 model after its forwarding adjustments; integer divide and NEON integer latencies are estimates |
| Branches | gshare (4096 two-bit counters, 8 bits of history; a counter not used yet predicts backward taken, forward not), an 8-entry return stack, an indirect target table; a mispredicted branch refills in 8 cycles | the A53's predictor is not documented in this detail; LLVM says 9 cycles |
| L1 | per core: data 32 KiB 4-way, instruction 32 KiB 2-way, 64-byte lines, LRU; 3 demand line fills in flight; the next instruction line is fetched along | the BCM2837 device tree (`d-cache-sets`, `i-cache-sets`) |
| Prefetch | a stride prefetcher on L1 data misses (4 streams, 5 lines ahead, 6 prefetches in flight); PRFM fills the line | estimate |
| L2 | 512 KiB 16-way shared by the cores, 12 cycles past the L1 | geometry from the device tree; latency an estimate |
| DRAM | 110 ns past the L2; 2.5 GB/s shared by the cores, as 256 ns buckets: a request waits for the first bucket with room | estimates for the LPDDR2 |
| Coherence | a store drops the line from the other cores' L1s; a line another core holds modified comes at L2 speed | |
| TLBs | 10-entry micro-TLBs for fetch and data, a 512-entry 4-way main TLB (block mappings in 16 entries of their own), a 64-entry walk cache; a walk reads the guest's real descriptors through the L2; TLBIs drop the entries | Cortex-A53 TRM |
| Other | an exception or interrupt and ERET 24 cycles; DMB/DSB wait for outstanding misses (+4/+8); ISB 8; a device read 80 ns, a device write 4 cycles | estimates |

All of these are `arm_a64::timing::Params` (`Params::cortex_a53(mhz)`), except the pipeline
latencies, which are in `classify`.

## Not modelled

- 32-bit (AArch32) programs: one nanosecond per instruction, as without the model.
- The write buffer and store merging (a store miss takes a fill buffer, like a load), and the
  A53's write-streaming mode (long runs of whole-line stores stop allocating): `memset` and
  `memcpy` destinations are read from DRAM first here, which costs bandwidth the board saves.
- The VideoCore's memory traffic (display scan-out, the GPU), which shares the DRAM on the board.
- The cores take turns in rounds of 20 µs of virtual time (`SBC_QUANTUM`), so contention for the
  L2 and DRAM is right on average over a round, not at every cycle.
- The PMU: `perf stat` in the guest does not see the model's counters yet (`sbc_timing_report()`
  and the report at exit have them).
- The other boards' cores (Cortex-A55, A57, A72, A76, A78AE) are out of order or different; the
  model is the A53's. The caches and DRAM part could be reused with their parameters.

## Calibration (to do, needs a board)

On a real Zero 2 W, and on the emulated one with `--timing`, the same programs:

1. memory latency at growing working sets (lmbench `lat_mem_rd`, or a pointer chase): gives the L1,
   L2 and DRAM latencies and the TLB's reach;
2. read and copy bandwidth (tinymembench, STREAM), one core and four: the DRAM bandwidth, the fill
   buffers and the prefetcher;
3. small loops of one instruction class each (dependent and independent): issue rules and
   latencies;
4. `perf stat -e cycles,instructions,L1-dcache-load-misses,branch-misses` on the workloads that
   matter (the inference models), against the model's report.

Then adjust `Params` until 1–3 agree, and report the remaining error on 4.
