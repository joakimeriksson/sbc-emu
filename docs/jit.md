# The JIT

Each CPU core is an interpreter with a block JIT that compiles hot code for the host. The JIT is
on by default; `--no-jit` runs the interpreter alone, and `?jit=0` does the same
on a browser page.

| Core | AArch64 (macOS, Linux) | x86-64 Linux | WebAssembly (browser) |
|---|---|---|---|
| `arm-a64` (Pi 4, Orange Pi 5, Jetson Nano) | `jit.rs` | `jit_x64.rs` | `jit_wasm.rs` |
| `arm-a32` (Orange Pi One, Tinker Board) | `jit.rs`, `jit_t32.rs` | `jit_x64.rs` | `jit_wasm.rs` |
| `riscv64` (Orange Pi RV) | `jit_a64.rs` | `jit_x64.rs` | `jit_wasm.rs` |
| `riscv-rv32` (ESP32-S31) | `jit.rs` | `jit/x64.rs` | `jit.rs` |

On x86-64 macOS no backend is built and the cores interpret. The Jetson Nano's GPU shaders have a
JIT of their own, to WebAssembly in the browser only ([jetson-nano-gpu.md](jetson-nano-gpu.md#shader-jit-browser)).

## The A64 JIT on AArch64 hosts

`arm-a64/src/jit.rs`. Guest and host share the A64 instruction set, so integer and FP/SIMD
data-processing instructions are emitted as themselves with guest registers renamed to the host
registers that cache them — the host computes exactly the architected result, flags included.
Inside a block guest X registers and SP live in host x0–x8/x22–x28 and V registers in v16–v31
(loaded on first use, written back before exits and interpreter calls); the guest NZCV and FPSR
stay in the host's, also across linked branches and the dispatcher. A block continues past short
forward conditional skips (their taken side leaves through a side exit after the block). Loads and
stores probe the core's micro-TLB inline (about 10 host instructions: the entry holds PA − VA, the
access is `ldr rt, [x21, x14]`); the slow path after the block first refills the micro-TLB through
a shared stub and only then calls the interpreter; system instructions, exception generation and
ERET call the interpreter and end the block. FP/SIMD instructions run natively only
after the interpreter has proven it implements them (so extensions the emulated Cortex-A72 lacks
stay undefined); a reserved encoding the interpreter took would reach the host CPU as SIGILL, so
`arm-a64/tests/simd_decode.rs` checks its FP/SIMD decode against LLVM's disassembler. Exclusives
and acquire/release accesses at a misaligned address go to the interpreter, which raises the
Alignment fault (the host's own LDAR/STLR and exclusives would raise SIGBUS). Blocks are keyed by virtual and physical PC, EL, SPSel and FP enable, and are
discarded on `IC IVAU`/`IC IALLU` (CTR_EL0.DIC = 0 obliges software to issue them). `IC IVAU`
drops the code of the one physical page its address maps to, whatever access the mapping allows
(an execute-only alias included, or one EL0 cannot use at all: no permission fault); at EL0 an
address that does not translate takes the Data Abort the hardware takes (ISS.CM = 1: Linux maps
the page and runs it again), at EL1 and above it drops all compiled code. Its address may carry
a TBI tag; with SCTLR_EL1.UCI = 0 it (and DC CVAU, CVAC, CIVAC) traps at EL0 first. DC CVAP and
CVADP are UNDEFINED (no FEAT_DPB: ID_AA64ISAR1_EL1 reads 0 on every board). Other cores hear of
an `IC IVAU` only while one of them may hold code from the page: `code_pages` has a bit per page
for each core, covering the code of the JIT it holds and of its 32-bit JIT. The core sets it
before either JIT reads bytes from the page and clears it when it drops its code there (only
the core itself writes its bit, so no core can erase another's mark); where a JIT changes
hands, the lane follows the code (PSCI CPU_ON keeps the core's lane with its JIT, as does each
core a snapshot load rebuilds). Going onto threads, every core drops the code it compiled on one
thread: the core that keeps the shared JIT flushes it, and each core its 32-bit JIT (code compiled
on one thread has no host barriers for DSB/DMB and no acquire/release for LDAR/STLR). A
loop that cleans a page line by line passes it on once, not 64 times (with a thread per core:
until the other cores have applied the first). With SCTLR_EL1.UCT = 0, EL0's CTR_EL0 reads
trap. With SCTLR_EL1.DZE = 0, EL0's DC ZVA traps too (EC 0x18) and DCZID_EL0.DZP reads 1 there;
the native backends zero natively only in blocks compiled with DZE set (whether EL0's DC ZVA
traps is part of the block key, so clearing DZE selects other blocks, and they hand DC ZVA to
the interpreter, as the WebAssembly backend always does). Not modelled: HCR_EL2.TDZ and TGE
(and SCTLR_EL2.DZE: no FEAT_VHE), HCR_EL2's cache-maintenance traps (TPU, TOCU, TPCP), and
cache-maintenance encodings the cores lack (the MTE `DC G*VA` forms), which are no-ops instead of
UNDEFINED. Every CPU test runs with it too:
`SBC_JIT=1 cargo test -p arm-a64`. `--no-jit` turns it off.

A block is compiled once it has run `hot` times in the interpreter (8 natively, 1024 in the
browser; `SBC_JIT_HOT=n` sets it). This counting is shared by all three back ends (AArch64,
x86-64, WebAssembly). The counts live in a fixed table of 32,768 sets of two entries, indexed by
a multiplicative hash of the virtual PC; each entry holds one block and its own count, which
stops at `hot`. A block that is not in its set starts at 1 in a free entry (or one aged to 0),
else in a compiled block's entry (that block, invalidated and run again, then has to earn `hot`
runs again), else in the entry with the lower count (the first on a tie), so code that runs once never gets
a count it did not earn. The entry ahead stays while newcomers take turns in the other one. An
aging step lowers the entry that stays by one every 9 to 24 newcomers to the set (16.5 on
average; where each step falls is pseudo-random, so it cannot fall into step with a periodic
stream of newcomers). What this guarantees:

- a block that stopped running at count `c` gives its entry up after `c` aging steps (16.5 ×
  `c` newcomers on average, at most 24 × `c`). Two blocks that then run in turn in that set are
  compiled after about `hot + 8c` runs each, at most `hot + 12c`: for the largest `c`, about 64
  runs at `hot` = 8 (at most 92) and 9,400 at 1024 (at most 13,300). If the other entry is free
  or holds a compiled block, they are compiled after `hot` runs;
- a block that keeps running gets the entry that stays when it is the first newcomer after an
  aging step, and then climbs as long as fewer newcomers than an aging period (16.5 on
  average) come between its runs. With newcomers arriving at random this takes a few times
  `hot` runs (median 57 runs at `hot` = 8 with 14 one-off blocks per run); a stream in step
  with the block's runs cannot keep it out for good either, because the steps fall at random
  places in it;
- nothing is aged by time or by other sets' traffic, so the threshold does not depend on how
  much other code runs.

The limit is the number of evenly used uncompiled blocks per set: a rotation of up to 17 blocks
in one set is compiled (18 slowly), 20 or more are not. Loops over up to about 400,000 evenly used blocks at
contiguous addresses are compiled (at most 15 per set); at 500,000, 60% of them. At scattered
addresses some sets hold 17 or more blocks from about 200,000 blocks on (a simulation compiled
199,596 of 200,000, 286,098 of 300,000 and 304,564 of 400,000). The direct-mapped table before
it compiled contiguous working sets of up to 65,536 blocks, and above that only the blocks
alone in their slot. It reset a count on every collision: two busybox functions 0x40004
apart, run in turn by a shell loop, then reset each other for good and stayed in the
interpreter. `arm-a64/tests/jit_hot.rs` checks colliding blocks (up to 16 in one set), a block
that stopped running (at hot 8 and 1024, in the full table), a compiled block's entry,
recompiling an invalidated block at once (also after a newcomer, when the set has a free
entry), working sets of up to 150,000 evenly used blocks,
one-off code next to a loop, and a block with a periodic stream of one-off blocks in its set
in every phase.

The 32-bit core (`arm-a32`, all its back ends) counts the same way, with a copy of
`count_hot` in its own `jit.rs`: 8,192 sets of two entries per core, `hot` = 8 natively and
256 in the browser ([orangepi-one.md](orangepi-one.md#the-jit), tests in
`arm-a32/tests/jit_hot.rs`). A change to one copy belongs in the other too.

What makes it fast (Raspberry Pi OS cold boot to `login:`, measured step by step on an M5 host
with `--no-display`; single runs, some next to other jobs, so ±10%):

| Step | `login:` after |
|---|---|
| block JIT, single-entry micro-TLBs, every block returns to the machine loop | 150 s |
| 64-entry direct-mapped micro-TLBs (fetch/read/write, in the interpreter and inline in compiled code); PAC/BTI hints, barriers, `MRS SP_EL0` native | 78 s |
| block chaining: block exits jump through a shared dispatcher (fetch micro-TLB + front cache) into the next compiled block while `instret < chain_until` (the machine's next device deadline) | 76 s |
| SIMD&FP loads/stores, PRFM and `MRS TPIDR_*` native; MRS and data-cache operations no longer end blocks | 68 s |
| direct linking: an exit to a constant target on the same page branches straight into that block (patched in when it is compiled; same-page links die with the page, so they never need unlinking) | 53 s |
| four cores, Bluetooth and USB devices added since (the measurements below start here) | 56.5 s |
| a fetch micro-TLB miss is filled where the compiled code is looked up (it used to send one instruction to the interpreter); a block that is not hot yet runs in the interpreter to its end, and only block starts count towards compiling (mid-block PCs no longer become overlapping blocks: 2.4 → 1.65 M compiles) | 52.8 s |
| 256-entry micro-TLBs (fetch misses 110 M → 33 M; more would push `Cpu` fields that compiled code reaches by immediate offsets out of range) | 46.5 s |
| native FMOV between X/W and D/S registers, LDNP/STNP, DC ZVA (64-byte zeroing), DUP from a general register, one-register LD1/ST1 (the most frequent instructions compiled blocks still handed to the interpreter) | 42.4 s |
| ADMA2 on the SD card (the driver moved every sector through the data port, 4 bytes per load) | 36.9 s |
| main in November 2026 (V3D, display and device work since; the next row's baseline) | 29.6 s |
| guest registers cached in host registers (16 X, 16 V) instead of loaded and stored around every instruction; load/store slow paths out of line; the micro-TLBs 2-way set associative with a hashed index (python3's data and its mmap heap shared a direct-mapped slot: ~10 M interpreter fallbacks per second); an enter stub instead of a prologue per block, with instret and the RAM base in host registers and NZCV live across linked blocks | 26.4 s (17.5 s with `--threads multi`) |
| main on 20 November 2026 (the Orange Pi 5 work since; the next row's baseline, measured next to it) | 24.1 s (16.4 s) |
| FPSR live in the host register across blocks (each `MRS`/`MSR FPSR` costs 3–4 ns on Apple cores; blocks with FP saved and restored it at every boundary); micro-TLB entries hold PA − VA and the set index is the page number's low bits, so pages P and P + 1 never share a set and a page-crossing access needs no separate check (about 10 host instructions per load instead of 17); a miss refills the entry through a shared stub (`h_tlb`, no interpreter) and retries; interpreter calls through a shared stub (a call site went from ~37 instructions to ~6); blocks continue past short forward conditional branches; direct branches into another page linked too, behind a check that the fetch micro-TLB still maps the target page to the same physical page (42% of dispatcher entries in python3) | 19.0 s (13.5 s) |

AdvSIMD structure loads and stores run natively too: LD1-LD4/ST1-ST4 of one to four registers,
of one lane, and LD1R-LD4R, with no offset or post-indexed by the size or by Xm. One micro-TLB
probe covers the whole access (up to 64 bytes; one that crosses a page goes to the interpreter);
LD1/ST1 of whole registers become LDR/LDP (STR/STP) of Q or D registers on the cache registers, the
others the host's own instruction (through scratch v0-v3 when they name several registers). Before,
only one-register LD1/ST1 were native: ncnn's YOLOv8n on the Jetson Nano's CPU (`ld1 {v0.4s-v3.4s},
[x8], #64` in every kernel) handed 491 M instructions to the interpreter in 12 frames, 89 M after
(the rest are system instructions, and structure accesses across a page); a frame took about 2.8 s
of host time and now takes 0.46 s (the guest's own clock, 1 ns per instruction, says 0.29 s in both).
`arm-a64/tests/jit_neon_ldst.rs` checks every encoding of both groups against the interpreter
(also at EL0, under V-register pressure, next to a read-only page and with a reservation held).
Neither the interpreter nor the JIT checks SCTLR.A alignment or big-endian data accesses (SCTLR.EE,
E0E) on ordinary loads and stores; supporting either means a compile-time condition in `emit_ldst`
and `emit_vstruct` too (they emit the host's little-endian accesses with no alignment check).

Blocks average about 5 guest instructions; a chain now runs about 100 before it returns to the
machine loop. A chain stops at the budget/deadline and whenever an interpreted instruction may need
the machine's attention (`chain_stop`: device access, MSR, cache/TLB maintenance, exceptions, ERET).

Debugging switches: `SBC_JIT_VERIFY=1` re-runs every block in the interpreter from the same state
(stores rolled back; blocks whose code changed before an `IC`, or that touched a device, are
skipped) and reports the first mismatch; `SBC_JIT_PROFILE=1` prints the instruction words compiled
blocks still hand to the interpreter; `SBC_JIT_CHAIN=0` turns chaining and linking off;
`SBC_JIT_SUPERBLOCK=0` ends blocks at every conditional branch;
`SBC_JIT_MAP=FILE` writes the host address, size and guest PC of every compiled block (to attribute
host profiler samples, e.g. from `samply`); `SBC_JIT_DUMP=<pc>[,<pc>...]` writes the guest and host
instruction words of the blocks at those PCs to `jit-<pc>.guest`/`.host`;
`SBC_JIT_WATCH=<page>` traces compiles and invalidations on one physical page.

## The A64 JIT on x86-64 Linux hosts

`arm-a64/src/jit_x64.rs` translates A64 to x86-64 (x86 cannot run A64 instructions as
themselves). It shares the driver in `jit.rs` (block map and front cache, hotness counters,
direct links as patched `jmp rel32`, invalidation by IC IALLU/IVAU, verify mode, the fallback
profile) and has its own dispatcher and stubs. Native: integer data processing, branches,
loads and stores of every addressing form through the micro-TLB (way 0 inline, way 1, the refill
and the interpreter out of line), exclusives and acquire/release, DC ZVA, FMOV/DUP/UMOV/SMOV
between the register files, constant MOVI, the thread-pointer MRS, and the byte-vector NEON that
glibc's string functions use (CMEQ, CMHS, vector logic, UMAXP/UMINP, SHRN) with SSE2. Everything
else goes to the interpreter one instruction at a time; FP/SIMD registers and FPSR stay in `Cpu`.

Guest registers: rbx = `Cpu`, r13 = guest RAM, r14 = instret, r15 = NZCV; rbp, rsi, rdi and r8–r12
cache guest X registers and SP inside a block. NZCV is kept in x86 form with the carry inverted
(N = SF, Z = ZF, V = OF, C = NOT CF: SUB/CMP give it directly, ADD/CMN add a CMC, logical S forms an
STC), so every A64 condition is one x86 condition code and SBC is a plain SBB. Within a block the
flags stay in EFLAGS until code that would clobber them; then `lahf; seto al` saves them to r15,
and `add al, 0x7f; sahf` brings them back for a consumer. With a host thread per core, full
DMB/DSB become MFENCE, STLR an XCHG and store-exclusive a LOCK CMPXCHG.

Known gaps: FP/SIMD arithmetic beyond the operations above runs in the interpreter; only eight
host registers cache guest registers; x86-64 macOS is not wired up. The interpreter stub leaves
to the dispatcher by dropping its return address (`add rsp, 8` and a jump), which a CET user
shadow stack would refuse on `ret`; Linux enables those only for binaries marked for them, and
this one is not.

Tests: `jit_x64.rs` checks its encoder against llvm-mc; `arm-a64/tests/jit_diff.rs` runs random
instruction sequences (half with the MMU on and a scrambled mapping) on the JIT and the
interpreter and compares registers, flags, V registers, memory and instruction counts; every
arm-a64 test also runs with `SBC_JIT=1`. On an i9-12900F (one host thread unless noted):

| | interpreter | JIT |
|---|---|---|
| Raspberry Pi OS Lite to `raspberrypi login:` | 522 s | 44.4 s (30.3 s with `--threads multi`) |
| Pi 4, Pi kernel + BusyBox initramfs to `pi4#` | 18.7 s | 1.7 s |
| Orange Pi 5, Debian kernel + initramfs to `orangepi5#` | 18.2 s | 1.1 s |
| Jetson Nano, kernel + initramfs to `TEGRA210_BOOT_OK` | 20.6 s | 2.0 s |
| shell loop (300,000 iterations) + `md5sum` of 64 MiB, Pi 4 / Orange Pi 5 / Jetson Nano | 106 / 105 / 101 s | 5.5 / 4.8 / 5.2 s |

## In the browser

`arm-a64/src/jit_wasm.rs` compiles a hot **region** into its own small WebAssembly module
(imports the emulator's memory and function table, exports one function) which the worker
instantiates and installs in the table. A region is the hot entry block plus the basic blocks
reachable through constant branches on the same page (up to 24), in address order. A branch forward
goes straight to its block; one backward goes through a `loop` + `br_table` dispatch, so loops and
local control flow stay inside the function instead of going back to Rust (WebAssembly code cannot be patched, so this replaces the native JIT's direct links).
Exits leaving the region return to a chaining loop in `jit_step` that calls the next block from the
front cache. Each compiled region takes a slot in the function table and keeps its module alive
until the next flush, also after `IC IVAU` dropped it, so the JIT flushes after 32,768 compiles,
live or dropped (`Jit::max_blocks`): a guest that keeps rewriting code cannot grow the table
without bound. Slots are freed only by the flush, which also empties the front cache. The count
is the page's (all slots A64 blocks took since the last flush), so a JIT dropped without a flush
(turned off and on, a machine restarted) still counts until the next one. Translated natively: integer data processing (incl. extended-register add/sub,
CCMP/CCMN, variable shifts, REV/RBIT/CLZ, ADC/SBC, multiplies and divides), flags, conditional
select, branches, integer and V-register loads/stores (inline micro-TLB probe, direct RAM access),
exclusives and ordered accesses, `DC ZVA`, NOP-class hints, barriers, PRFM, DAIF and
thread-pointer/`SP_EL0` reads, and the FP and Advanced SIMD compilers use most
(`arm-a64/src/jit_wasm_fp.rs`); everything else calls the interpreter for one instruction.

Guest registers live in wasm locals within a region: a general register that changes is written to
`Cpu` at once too, a V register where its basic block ends or the interpreter runs an instruction.
Each region is generated twice: the first pass shows which locals every block leaves valid, the
second starts each block with what all ways into it have, so a loop does not read its registers
again. NZCV is worked out when something reads it, from the operands of the last comparison, and not
stored on the way to code that sets it before reading it.

FP: wasm has no exception flags, so compiled code raises none; a program that touches FPSR turns
compiled arithmetic off for the rest of the run and gets exact flags from the interpreter (numpy
does; audio programs and most others do not). FPCR.FZ is done by flushing operands and results,
other rounding modes and default NaNs run in the interpreter, and so does the kernel's arithmetic.
NaN results are Arm's, on x86-64 hosts too (checked, the interpreter when they would not be).
`sbc_jit_fused(1)` before the board boots lets FMADD and FMLA use relaxed SIMD's multiply-add; the
page has to check first that it is there and fused (`tools/wasm-relaxed-simd.mjs`). Without it
single-precision FMADD goes through doubles (the same bits), FMLA and double FMADD through the
interpreter. Execution counting before compilation is the native JIT's ([above](#the-a64-jit-on-aarch64-hosts)),
with `hot` = 1024: a block is compiled after 1,024 runs, or after about 9,400 (at most 13,300)
when it and another block that runs in turn with it share their set with a block that stopped
running.

On by default (`pi4.html?jit=0` or `gpu.html?jit=0` turns it off). Raspberry Pi OS cold boot to `login:` in the
browser build (`tools/wasm-smoke-sd.mjs`, Node 26, M5, runs alone):

| Step | `login:` after |
|---|---|
| block per module, every block back to the machine loop | 313 s |
| direct-mapped hot counters, chaining loop in `jit_step` | 252 s |
| more native instructions (hints, CCMP, extended add, shifts, ADC, MULH, ...) | 229 s |
| regions (loop + `br_table` per page-local control flow) | 160 s |

The interpreter alone takes about 360 s; the busybox kernel comes up after 1.9 s (13.5 s
interpreted). Checks:

- `node tools/wasm-jit-selftest.mjs` runs A64 snippets through the wasm build with the JIT off and
  on and compares registers and flags, then rewrites and invalidates a function 100,000 times
  (the table grows by 32,768 slots; 100,003 when dropped blocks did not count);
- `node tools/wasm-a64-jit-diff.mjs [cases] [seed]` runs random programs (integer, FP, SIMD, loads,
  stores, branches, loops; denormals, infinities and NaNs among the values) in the interpreter and
  compiled, with and without FZ, fused multiply-add and Arm-like host NaNs: every register, NZCV and
  the memory must match;
- `SBC_JIT=1 SBC_JIT_VERIFY=1 node tools/wasm-smoke.mjs 30` (or `wasm-smoke-sd.mjs IMAGE SECS`)
  re-runs every compiled block in the interpreter (stores are rolled back) and prints the first
  mismatch, with the block's code; `SBC_JIT_PROFILE=1 node tools/wasm-smoke-sd.mjs ...` lists the
  instructions compiled code still hands to the interpreter, `SBC_JIT_HOT=n` sets the compile
  threshold and `SBC_WASM=path` picks another build (for before/after comparisons).

The Tinker Board S runs in the same build: `web/tinker.html` boots the unmodified Armbian SD
image (served like the Pi's, `tools/wasm-build.sh` links it from the fixture) or Debian's
kernel with a BusyBox initramfs; HDMI is drawn on a canvas, and input is the serial console
until the board has USB. Its 32-bit core has a WebAssembly backend of its own
(`arm-a32/src/jit_wasm.rs`): the native A32/T32 JIT's instruction coverage, compiled per region
as above, with the guest flags in wasm locals. In Node 26 on an M5:

| | interpreter | JIT |
|---|---|---|
| Debian kernel to the BusyBox shell (`tools/wasm-smoke-tinker.mjs`) | 241 s (16 MIPS) | 5.7 s |
| Armbian to `login:` (`tools/wasm-smoke-tinker.mjs 1500 --sd IMAGE`) | | 257 s (native: 218 s; both wait about 2 minutes for systemd's random seed) |

`node tools/wasm-a32-jit-diff.mjs` runs `arm-a32/tests/jit_diff.rs`'s random A32 and Thumb cases,
straight-line and in loops, through the wasm backend against the interpreter.

## The 32-bit Arm JIT on x86-64 Linux hosts

On x86-64 Linux, `arm-a32/src/jit_x64.rs` compiles the Orange Pi One's and the Tinker Board's
A32/T32 code to x86-64. It translates the same regions and instructions as the WebAssembly backend
(and so the same set as the native AArch64 one; VFP, NEON, exclusives and system instructions go
to the interpreter one instruction at a time), with the Thumb decoding and region scan shared in
`jit_decode.rs`. Guest registers stay in `Cpu::r` and are used as memory operands. The guest NZCV
lives in r14 as an image of the host's EFLAGS bits (N = SF, Z = ZF, C = CF, V = OF): ADDS/ADCS
keep the host flags as they are; x86 subtracts produce a borrow, so SUBS/SBCS/RSBS/RSCS complement
CF first and SBC/RSC feed the inverted carry in as the borrow; logical operations with S take N and
Z from the result and C from the shifter. Branches inside a region are direct jumps while the
budget lasts, and region exits chain through a dispatcher like the AArch64 one. The encoder's
output is checked against `llvm-mc` in its unit tests; `arm-a32/tests/jit_diff.rs` (random code,
straight-line and in loops) and `jit_flags.rs` (every condition under every NZCV value, the
add/subtract and shifter-carry edges) compare it with the interpreter.

On an i9-12900F (pinned to the P-cores, the direct-boot fixtures; the interpreter one run, the JIT
the best of three; the shell prompt comes after the same idle waits in both):

| | Orange Pi One, interpreter | JIT | Tinker Board S, interpreter | JIT |
|---|---|---|---|---|
| kernel to the shell prompt | 37.0 s | 4.2 s | 108.3 s | 4.2 s |
| BusyBox `while` loop, 200 000 rounds | 117.2 s | 4.8 s | 138.6 s | 5.3 s |
| `md5sum /bin/busybox` 20 times | 6.1 s | 0.35 s | 5.9 s | 0.30 s |

The unmodified Armbian images pass `scripts/orangepi-one-armbian.txt` (a Thumb-2 kernel, to the
first-login wizard) and `scripts/tinkerboard-armbian.txt` in about 6.5 minutes each on the same
host (about two of those minutes are systemd waiting for its random seed).

## The RV64 JIT (Orange Pi RV)

`riscv64/src/jit.rs` drives a separate JIT for the RISC-V core with three code generators: RV64 to
AArch64 (`jit_a64.rs`), RV64 to x86-64 on Linux (`jit_x64.rs`, which follows the AArch64 one
instruction for instruction) and RV64 to WebAssembly (`jit_wasm.rs`). Its regions are keyed by physical
address and shared by the four harts, stay valid until `fence.i` (then are compared with the bytes
they were compiled from), and probe a per-mode micro-TLB for loads and stores. Natively, regions
are linked through a per-hart jump cache and keep the guest registers they use most in host
registers. Four busy shell loops run 16 times faster than in the interpreter (about 2.2 G RISC-V
instructions per second on an M5). The design, its tests and timings are in
[orangepi-rv.md](orangepi-rv.md#the-jit).

## The RV32 JIT (ESP32-S31)

`riscv-rv32/src/jit.rs`. The RV32 core runs decoded blocks (`block.rs`) in every privilege mode
and compiles hot ones, in regions of the blocks their branches reach on the same virtual page, to
AArch64 (macOS, Linux), to x86-64 on Linux (`jit/x64.rs`, the AArch64 backend's code shape
instruction for instruction) and to WebAssembly in the browser. Integer, multiply/divide,
bit-manipulation and control-transfer instructions become host code; loads and stores call
helpers that do the interpreter's translation and bus access exactly, and everything else calls
the interpreter for one instruction. The block interpreter stays the reference:
`riscv-rv32/tests/blocks_differential.rs` runs random programs (self-modifying code, device
accesses, traps, interrupts) with compiled blocks and stepping, and compares the whole state.
`RV32_JIT=0` turns it off. The ESP32-S31's time goes mostly to its device models, so the JIT
