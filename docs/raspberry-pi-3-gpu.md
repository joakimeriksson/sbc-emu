# Raspberry Pi 3: VideoCore IV 3D GPU

The BCM2837's 3D GPU, "V3D 2.1" to Mesa, modelled in `vc4-3d/` from Broadcom's *VideoCore IV 3D
Architecture Reference Guide* (2013) and the Mesa and Linux sources (Mesa's `vc4` Gallium driver,
its copy of the kernel's validator in `src/gallium/drivers/vc4/kernel/`, Linux's `vc4_regs.h`).
This is milestone 7 of the [plan](rpi3-plan.md). Linux's `vc4` binds the V3D as one component of
its DRM device, together with the HVS, pixel valves and HDMI (milestone 4): on the unmodified Pi OS
image (`dtoverlay=vc4-kms-v3d`) `vc4-drm` binds `3fc00000.v3d`, Mesa 26.2 reports
`VC4 V3D 2.1 / OpenGL ES 2.0`, and kmscube, the GLES 2 scenes of the GL suite, glmark2 and the
OpenGL ES applications of Raspberry Pi OS with desktop (labwc), Chromium among them, run on it
([results](#results-in-the-guest)).

## What is modelled

| Block | Model |
|---|---|
| Registers (`0x7ec0_0000`, ARM `0x3fc0_0000`, GPU interrupt 10) | IDENT0..2 (`V3D 2.1`: 3 slices of 4 QPUs, 2 TMUs per slice, 12 KiB VPM), INTCTL/INTENA/INTDIS (frame done, binner flush done, binner out of memory as a level, overflow-memory used), CT0/CT1 control-list threads (a job starts when CTnEA is written; CTnCA moves to the end address), BFC/RFC counters, PCS, BPCA/BPCS, BPOA/BPOS overflow memory, user QPU programs (SRQPC/SRQUA/SRQCS), cache controls, performance counter registers (read 0), QPU host interrupts (DBQITE/DBQITC) |
| Binning thread (CT0) and tile binner | `TILE_BINNING_MODE_CONFIG` (64x64 tiles, 32x32 in 4x multisample mode), state packets, GL and NV shader records (extended strides too), indexed (8/16-bit) and array primitives in all seven modes; vertices through the coordinate shader; clipping against the near and far planes (from the clipper Z scale) and the 12.4 guard band; face culling; each primitive into the lists of the tiles its bounding box touches, after the state packets each list has not seen; lists in the initial blocks, then blocks from the tile allocation memory, then the kernel's overflow memory: when that is gone too the binner waits with OUTOMEM up until BPOS is written again; `FLUSH` ends every list with a return |
| Rendering thread (CT1) | `TILE_RENDERING_MODE_CONFIG`, `CLEAR_COLORS`, tile coordinates (loads happen there, as on the hardware), branches and sub-lists, the semaphore with the binner, `STORE_TILE_BUFFER_GENERAL`/`LOAD_TILE_BUFFER_GENERAL` (colour RGBA8888 or BGR565, Z+stencil, Z, VG mask; raster, T or LT; sample 0 or resolved), `STORE_MS_TILE_BUFFER(_AND_EOF)`, full-resolution loads and stores (the raw per-sample layout Mesa's `txf_ms` lowering reads), clears on store unless disabled |
| Setup and rasterizer | 12.4 screen positions plus the viewport offset, top-left fill rule at pixel centres (four rotated-grid samples in 4x mode), the clip window, depth offset (factor and units), Zs to 24 bits, 1/Wc for perspective; lines and points as quads with their line and sprite coordinates as the hardware varyings Mesa expects |
| Fragment shading and the tile buffer (TLB) | four 2x2 quads per program run; the W and Z payload in ra15/rb15; varyings as the varying unit gives them (the shader multiplies by W and adds C from r5); flat shading flags; TLB Z writes with the depth test and Z updates from the configuration bits; stencil setup words (front, back, both, write masks) with all eight ops and functions; colour writes to all samples or sample by sample; colour, coverage and VG-mask loads into r4; the multisample mask; the reverse-facing flag; conditional writes for discards |
| QPU | 16 lanes; every add and multiply operation; register files A and B, accumulators r0–r5 (r5 by quad or replicated), the uniform stream and its address register, small immediates and the multiply pipe's vector rotation, 32-bit and per-element load immediates, semaphores, the mutex, branches (relative, absolute, by register; all and any conditions; three delay slots; link), program end with its two delay slots, thread switches (no-ops: each program runs to its end), flags from either pipe, regfile-A pack (16-bit float or integer, 8-bit, saturating) and unpack, multiply-pipe colour pack, r4 unpack; SFU (recip, rsqrt, exp2, log2 into r4); float edge cases as [VC4C](https://github.com/doe300/VC4C/blob/60c45367f58ac2dccd1d98c5a234e8a0509aaf8e/src/asm/OpCodes.cpp)'s emulator models them (from its hardware measurements in `OpCodes.h`; some rules, such as which NaN wins when both operands are NaN, are its own choices): a zero operand makes `fmul` +0, NaN and Inf included ("multiplication with zero beats any NaN/Inf considerations"; Mesa's `sqrt` is `rcp(rsq(x))` with Newton steps, so `sqrt(0)` comes out 0); `fmin`, `fmax`, `fminabs` and `fmaxabs`: a positive NaN above +Inf and a negative one below -Inf (not skipped), operands not flushed, two zeros equal (`fmin` returns the first, `fmax` the second), two denormals compared by absolute value; other operations flush denormals; the float adder, the conversions and the 32-bit saturating pack as the hardware gives them (see [float arithmetic](#float-arithmetic): `fadd`, `fsub` and `itof` truncate, a NaN operand of `fadd`, `fsub` or `fmul` counts as an infinity, a zero sum is +0, `ftoi` out of range gives 0, pack 8 saturates by C); every add operation's results and flags and the multiply operations' results as VC4C's [table measured on a Pi](https://github.com/doe300/VC4C/blob/60c45367f58ac2dccd1d98c5a234e8a0509aaf8e/test/opcode_test.h) has them (see [flags](#flags)) |
| TMU | requests by coordinate writes with the configuration words taken from the uniform stream (P0, P1, P2/P3), direct memory reads (S only); RGBA8888, RGBX8888, RGBA4444, RGBA5551, RGB565, luminance, alpha, luminance-alpha, ETC1, S8/S16, RGBA32R; T, LT and raster layouts; mip levels below the base with power-of-two sizes; repeat, clamp, mirror, border (colour from R); nearest, bilinear and the four mipmap filters with the LOD from each quad, bias or explicit LOD; cube maps (face from the major axis, face stride from P2) |
| VPM | generic reads and writes (32-bit, 16/8-bit laned, horizontal and vertical); for vertex batches the vertex cache DMA loads the attributes one vertex per column and the shaders' outputs are read back from their own rows; VPM DMA loads and stores (32-bit) for user programs |
| User QPU programs | the queue (16 deep), twelve QPUs in turns, semaphores and the mutex between programs, completion counts |

Vertices are shaded once per job and cached (the hardware shades again for each tile; the
results are the same). The tile lists' primitive records are this model's own encoding (`bin.rs`
describes it): only the rendering thread reads them, and nothing in Linux or Mesa looks inside.

### Flags

The reference guide says only that `sf` sets Z, N and C from the add pipe's result (from the
multiply pipe's when the add pipe does nothing), not what they mean for each operation. VC4C's
[`test/opcode_test.h`](https://github.com/doe300/VC4C/blob/60c45367f58ac2dccd1d98c5a234e8a0509aaf8e/test/opcode_test.h) is a table
of results and flags measured on a Pi for every add operation, all pairs of 15 operands (±0, a
NaN of each sign, denormals, ±1, 2 and large values). The model (`qpu::add_flags_float` and
`qpu::add_carry`, the JIT the same) gives the table's results and flags for every entry (since the
float adder and the conversions follow the hardware: [float arithmetic](#float-arithmetic)), and
the multiply pipe's results (its flags in the table came from the add pipe). `vc4-3d/src/tests/flags.rs`
checks that with the JIT and without, from the table copied into `vc4-3d/src/tests/vc4c_hw.rs`
(`tools/vc4c-opcode-table.py`; VC4C's MIT notice is in that file):

- `fadd`, `fsub`, `itof`: from the result as a float: Z for zero, N below zero, C above zero
  (measured; a NaN operand's infinity sets C or N).
- Every other add operation: Z when all 32 bits are zero, N from bit 31 (measured: `fmin` of -0
  and -0 sets N, not Z). A `fmin`/`fmax` result can be a denormal, which sets neither Z nor N.
- C: add carry and subtract borrow; shifts, the last bit shifted out (`shl` bit 32); integer
  `min` and `max`, the first operand greater (signed); `fminabs` and `fmaxabs`, the first absolute
  value greater with NaN above Inf; `fmin` and `fmax`, the first operand greater: a positive NaN
  above everything and a negative one below, two zeros or denormals by absolute value, otherwise
  as floats with -0 equal to +0. The table has these for its operands; for what it lacks the
  rules are VC4C's emulator's (`checkMinMaxCarry`, the denormal rule and the shifts in
  `OpCodes.cpp`): shift amounts other than 0, 1 and 31; Inf and FLT_MAX (so "NaN above Inf" is
  VC4C's); negative denormals; NaNs with other payloads (two NaNs compare as signed integers, so
  of two negative NaNs the one with the larger payload counts as the greater).
  `vc4-3d/src/tests/flags.rs` also checks the four float and the integer min and max and the
  shifts against a translation of VC4C's emulator, results and flags, over every pair of edge
  values (zeros, denormals, FLT_MIN, 1, 2, FLT_MAX, Inf, NaNs with payloads, both signs).
- The rest (`ror`, the bitwise operations, `clz`, `ftoi`, `v8adds`, `v8subs`) leave C clear.

What this changes in Mesa's vc4 code (`src/gallium/drivers/vc4`): it reads C only after `add`
and `sub` (`uadd_with_carry`), so none of the C rules matter to it. Z and N do, and not only for
`sign()` or `fcsel` on a `fmin`, `fmax` or `fabs` (`fmaxabs x, x`) result: a float compare is
`fsub.sf a, b` (`ntq_emit_comparison`), and `qir_opt_algebraic` turns `fsub x, 0`, `fadd x, 0`
and `fadd 0, x` into an `fmov` that keeps its `sf` (`replace_with_mov`), which is emitted as
`fmax x, x` (`vc4_qpu_emit.c`; the 8- and 16-bit float unpacks are `fmov`s too). So every compare
of a float with a constant 0.0 now sets its flags by `fmax`'s bit rule: `x < 0.0` is true for
x = -0 and -NaN, `x == 0.0` false for -0 and for a denormal, `sign(min(-0.0, 0.0))` is -1. That
is what the table measured (`fmax(-0, -0)` gives -0 with N, not Z). `fadd` and `fsub` make no
-0 of zeros (-0 + -0 is +0, measured), so such a compare sees a -0 only where the program made
one otherwise (a negation, `fmul` of a negative number and a tiny one, a negative sum below
FLT_MIN).

### Float arithmetic

The reference guide says nothing of rounding, NaNs or signed zeros. VC4C's table (above) settles
these rules; each holds for every entry of the table, with the JIT and without
(`flags_match_the_hardware_table`, `sat32_matches_the_hardware_table`,
`mul_pipe_matches_the_hardware_table`), and VC4C's emulator (`src/asm/OpCodes.cpp`,
`FlushDenormsAndRoundToZero`, `packLiteral`) models the same:

- `fadd` and `fsub` truncate: the exact sum of the operands (denormals taken as zeros) is cut to
  24 bits toward zero. 1 + -2^-95 is 0x3f7fffff, 2 + -2^-95 0x3fffffff; all 44 inexact sums of
  the table are the truncated ones, 22 of them one step nearer zero than IEEE's. The
  model takes IEEE's sum and its exact rounding error (Knuth's TwoSum: five more additions) and
  steps back one unit where the sum rounded away from zero.
- A NaN operand counts as an infinity of its sign: NaN + 1 = +Inf, -NaN + 1 = -Inf, NaN + -NaN
  = -Inf and -NaN + NaN = +Inf (the second operand's NaN when both are), 1 - NaN = -Inf (`fsub`
  flips the second operand's sign, its NaN's too).
- A zero sum is +0: -0 + -0 and -0 - 0 give +0, where IEEE gives -0.
- `itof` truncates: 0x7fffffff gives 0x4effffff (2^31 - 128), IEEE 0x4f000000.
- `ftoi` (toward zero, as before) gives 0 out of range: NaN, -NaN, 1.6e29 and -1.6e29 give 0
  (measured), so do every |x| of 2^31 and more and the infinities (VC4C's emulator); ±FLT_MAX gives
  0x80000000 (VC4C's emulator and its conversion tests: "somehow FLT_MIN and FLT_MAX are converted
  to INT_MIN").
- `fmul`: a NaN operand counts as an infinity too, the product's sign: NaN x 1 = +Inf,
  NaN x -NaN = -Inf; a zero or denormal operand still makes +0 (measured, NaN x 0 included). The
  table's products are exact or overflow (to an infinity, as rounding to nearest gives), so its
  rounding is not known: the model rounds to nearest.
- The regfile-A 32-bit saturating pack (pack 8) saturates a signed overflow of `add` or `sub` by
  C, as the reference guide words it ("saturate (signed) 32-bit number (given overflow/carry
  flags)"): 0x80000000 if C is set, 0x7fffffff if not. For `add` that is the clamp of the exact
  sum; for `sub`, whose C is its borrow, the other end: 0x80000000 - 1 gives 0x7fffffff,
  0 - 0x80000000 gives 0x80000000 (all 72 overflows of the table's `add` and `sub` pairs).

Not in the table, and so left as they were (`fadd_fsub_edges_truncate`, `itof_ftoi_edges` and
`fmul_nan_edges` check them with edge values and 20000 random pairs, against references computed
another way): an `fadd` overflow gives an infinity where rounding to nearest does (truncation as
IEEE defines it would give FLT_MAX; the hardware's `fmul` overflows to infinity); Inf + -Inf is
IEEE's NaN (VC4C's emulator too; if the hardware takes Inf as it takes NaN it would give the
second operand's infinity); a negative sum below FLT_MIN is flushed to -0 (VC4C's emulator gives
+0); `ftoi` of -2^31 gives 0x80000000 (VC4C's emulator gives 0, its conversion tests
0x80000000) and of numbers near FLT_MAX 0.

What it changes in rendering: these are one-unit changes in the last place, so they show at
edges and thresholds. Against the previous model, frame by frame through `vc4-replay` of glmark2's
scenes (1 s of each at 1920x1080, captured in the guest): build 0.0005% of the pixels differ
(by at most 3), texture 0.003% (1), shading 0.001% (5), bump 0.0003% (3), effect2d 0.18% (1),
desktop 0.04% (2), jellyfish 0.017% (11 pixels by more than 12), shadow 0.0002% (2 by more than
12), refract 0.03% (31 by more than 12), terrain 3.2% (mostly by 1; 392 pixels by more than 12, at
most 164). The GLES 2 scenes against llvmpipe: see [results](#results-in-the-guest).

## Jobs, time and threads

A job runs when the kernel writes CTnEA, either in that register write (one-thread mode, the
browser; deterministic) or, with `--threads multi`, on a GPU thread of its own while the cores run
on. A binning job's lists are laid out in memory by the device itself (it owns the overflow
registers), so the out-of-memory wait works in both modes. The done interrupt comes after the
host time the job took, scaled by `SBC_GPU_TIME` (default 1) and capped at 50 ms (well inside the
kernel's hang check), or as soon as the GPU thread has finished. While a job runs on the GPU
thread, CTnCA reads move, so the kernel's hang check sees progress. Snapshots keep the registers,
pending interrupts, the clear values and a binning job waiting for memory (or finished on the GPU
thread but not collected yet). When the firmware switches the V3D's power domain off (vc4
runtime-suspends the block 40 ms after its last job, and its GPU reset power-cycles it), the
block is reset as on the hardware: the overflow memory is forgotten and OUTOMEM is pending again
for the next client.

The binner keeps a job's tile lists on the host until the job ends, so one job may bin at most
the tile allocation memory (the part of it in RAM: the size is the guest's) plus 16 MiB (all the
overflow memory Linux's vc4 has to give). A job
that needs more stops binning there and waits with OUTOMEM up for ever, taking any overflow memory
it is given, as the hardware does once the kernel has none left; the kernel's hang check then
resets the GPU. Dropping the machine waits for a job still on the GPU thread (it writes guest
RAM).

### Parallel rendering

The VideoCore IV's twelve QPUs shade several tiles at once, and the binning job has already
written every tile's list, so the tiles of a rendering job are independent. The model renders them
on several host threads, as the [Pi 4's V3D model](gpu.md#parallel-rendering) does
(`vc4-3d/src/par.rs`; `SBC_VC4_THREADS`, default the host's cores minus two, at most 16; the
browser build stays on one thread). The QPUs run through the [JIT](#qpu-jit).

- **Tiles:** the rendering list the kernel builds is walked first: each tile's packets (its
  loads, tile coordinates, the branch into its list, its stores) up to the store that clears the
  whole tile buffer become one work item; the tiles between two other packets (the configuration,
  clear colours) are queued and rendered together, each worker taking the next tile with its own
  tile buffer, fragment-shader QPU, view of guest memory and instruction cache. On one thread a
  tile starts from the buffer the previous tile's last store cleared; a worker clears its buffer
  before each tile, which is the same (the first tile of the queue starts from the buffer as it
  is). A tile list that stops the job (a halt, a bad packet) is found before the tiles are
  handed out, and nothing after it is rendered, as on one thread. A tile list with a packet that
  changes more than its own tile (the frame or tile buffer configuration, clear colours, tile
  coordinates, loads, stores) would carry that into the next tile on one thread, so a queue
  with such a list is rendered on one thread; the binner's lists have only primitives and GL
  state. A semaphore wait in a tile list takes the semaphore when the job ends (nothing raises
  it during a rendering job, so the order does not matter).
- **Vertices:** before the tiles are rendered, their lists are scanned for the vertices they use,
  and all workers run the vertex shader over them in 128-vertex chunks (8 batches of 16) into a
  cache the render workers share. A binning job does the same for the coordinate shader over all
  its draws before binning them (the binning itself stays on one thread); it collects at most
  4M vertex indices (repeats dropped), and binning shades whatever is left as it goes. A vertex's outputs do
  not depend on the other vertices of its batch, so this gives the same outputs as one thread,
  which shades vertices as the primitives ask for them.
- **No thread indices or shared VPM:** unlike the V3D 4.2, the VideoCore IV has no per-thread
  scratch memory (Mesa's `vc4` compiler does not spill to memory), each vertex batch gets a VPM of
  its own, and the GL pipeline's shaders use no semaphores; user QPU programs (which do) are not
  part of this and still run in turns. The TMU and the uniform streams are per QPU, as before.
- **Capture:** a job being captured (`SBC_VC4_CAPTURE`) runs on one thread, so the capture
  records each page as it was before the job.

**Check:** a unit test (`threads_render_the_same`) renders five scenes (depth-tested Gouraud
quads with Z stores; additive blending over loaded tiles; mipmapped textures, points, lines and a
clipped triangle; 4x multisampling with stencil; a tile list that halts) with 1, 2, 5 and 16
threads and compares all of memory byte for byte. In the guest, see [results](#results-in-the-guest).

### QPU fast path and caches

As in the Pi 4's model, the instruction cache keeps a pre-decoded flag with each instruction: an
ALU instruction without pack, unpack or vector rotation (most of what Mesa emits outside colour
packing and texture results) runs a lean path (`Qpu::alu_fast`) that reads registers in place and
writes plain registers directly; the rest takes the general path. `SBC_VC4_QPU_FAST=0` sends
everything to the general path; a test (`fast_path_matches_general_path`) runs random fast-path
instructions on random registers (special floats included) through both and compares registers,
flags, uniforms and the VPM. Texture setups (the decoded configuration words and the mip levels'
addresses and layouts) are cached per host thread by their configuration words (the VideoCore IV
keeps no texture state in memory, so an entry never goes stale), the shaded-vertex cache hashes
with a multiplicative hash instead of SipHash, and the T and LT addressing uses shifts.

### QPU JIT

Runs of QPU instructions become native code (AArch64 with NEON, on 64-bit ARM macOS and Linux)
or WebAssembly with 128-bit SIMD in the browser, through `simd-jit/`, a JIT crate meant to be
shared with the Pi 4's V3D 4.2 (whose front end is on another branch; `v3d/` does not use it
yet), adapted from the Jetson Nano's shader JIT, `maxwell-shader/src/jit`.
`vc4-3d/src/jit.rs` lowers each instruction to the crate's IR exactly as `Qpu::alu` runs it:
both pipes' operations with the QPU's denormal flushing and NaN rules, unpack and pack (16-bit
float and integer halves, bytes, saturation, colour packs), small immediates and the multiply
pipe's rotation by a constant, conditions, flags from either pipe (carries included), the SFU
into r4, per-element load immediates. A block's registers are read once and written once at its
end, flags likewise, and equal values are made once; a flush of a value that cannot be denormal
is dropped (before that, flushes were half of a fragment shader's IR).

A block takes ALU instructions and load immediates, including what the hardware hands over in
order. That is fetched just before the block runs, in the order the interpreter would fetch it:
uniforms, varyings (their C coefficients into r5), pixel coordinates and multisample flags, VPM
reads, TMU results and colour, coverage and alpha-mask loads into r4. Writes outside the QPU
(TMU, TLB, VPM and its setups, the uniforms address, the host interrupt, the mutex) are outputs
of the block, which the interpreter's `write` performs after it, in order. After such a write a
block takes no fetch that the write may change: after a TMU write no uniform or TMU result, after
a VPM write no VPM read, after a TLB write no tile-buffer or coverage load. A program end is in a
block only together with its two delay slots, and the program stops with that block. A block ends
before a branch, a semaphore, a mutex read, a write to r5 (its replication moves data between
lanes) or a rotation by r5. Those, and branch delay slots, run in the interpreter. In glmark2's
scenes 99–100% of the QPU instructions run in blocks (phong: 82 a block; effect2d's
texture-heavy shader: 9; terrain: 15). Blocks are compiled once per run of instruction words (a
global cache) and found by address in each worker's cache. A worker keeps its blocks from job to
job and compares their words with memory again once per job. When a worker's slot holds another
block (its table is direct-mapped by address), the global cache is asked by address first: it
keeps the words the lowering read there, and if memory still holds them the block is the same,
so only new code is lowered; compiling holds no lock. The global cache starts again after 16384
blocks; native code is freed with the last block in its 4 MiB chunk (none is held by the cache
or a worker any more). In the browser a dropped block's function-table slot is reused only after
the CPU JIT's next reset, which frees every slot. `SBC_VC4_JIT=0` turns it off.

**Checks:** `cargo test -p simd-jit` (random IR blocks, compiled natively, against the IR's
evaluation; every half both ways; the host's FPCR ignored), `cargo test -p vc4-3d jit` (random
QPU programs of every operation, pack, unpack, signal, condition, fetch and write outside the QPU
that the JIT takes, with instructions it leaves to the interpreter between them, run with the
JIT and with the interpreter from the same random state; every register, accumulator and flag,
the uniform pointer, the TMU's queues, the VPM and its setups, memory and the environment's
sequences must match. The environment's answers follow a sequence that every TLB write changes,
so a write or a fetch out of order shows. Then random programs with branches (conditional,
forward and backward, any instructions in their delay slots), r5 writes and rotations by r5, run
with a random instruction budget: blocks start after branches and at their targets, with a
branch pending, and runs stop inside loops. Code changed between jobs is not run again, and a
block that loses its slot to another is found again without lowering its run.)
`node tools/wasm-qpu-jit-check.mjs` runs both in the browser build. In the replays below, every
frame is the same with the JIT and without, on 1, 3 and 16 threads and in the browser build, and
so are every job's statistics at a given thread count (the QPU instruction counts differ between
thread counts: one thread shades a few vertices ahead to fill its batches).

## Tests

`cargo test -p vc4-3d` (the QPU JIT's tests in [its section](#qpu-jit)) and `cargo test -p bcm2837`
(`v3d_on_the_bus`, `v3d_power_domain_off_resets_it`):

- QPU: every add and multiply operation against Rust references, flags and all conditions
  (integer carry and borrow, float sign), every add operation's results and flags, the 32-bit
  saturating pack's results and the multiply operations' results against VC4C's table measured
  on a Pi and the min/max and shift flags against VC4C's emulator, with the JIT and without
  ([flags](#flags)); `fadd`, `fsub`, `itof`, `ftoi` and `fmul` beyond the table, edge values and
  random ones against references computed another way ([float arithmetic](#float-arithmetic)),
  packs and unpacks (16-bit float and integer halves,
  bytes, saturation, colour packs), small immediates and rotations, load immediates, the uniform
  stream and its reset, the SFU, r5 replication, branches (delay slots, link, all/any), program end,
  the TMU (direct reads and a texture, a bounded result FIFO), VPM generic access, two user programs that hand data over
  with a semaphore and VPM DMA, the disassembler.
- Layouts: T, LT and raster addressing against Mesa's `t_utile_address`, bijectivity for all
  sizes, tile-buffer stores and loads in every layout, BGR565.
- TMU: T-tiled nearest with repeat, bilinear with clamp, bilinear at huge coordinates, 565/4444/alpha expansion, mip level
  placement, ETC1, cube faces.
- End to end, through the registers as Linux drives them, with hand-assembled coordinate, vertex
  and fragment shaders, shader records and binning lists as Mesa writes them and rendering lists
  as the kernel builds them: clears in raster/T/LT; a pixel-aligned rectangle covering exactly its
  pixels (fill rule); indexed strips, fans and back-face culling; Gouraud and perspective-correct
  varyings; nearest texture mapping (each texel exactly); depth test in both draw orders with the
  stored Z; additive blending through the colour load; stencil marking and masking; a triangle far
  outside the guard band covering a 2x3-tile frame, near-plane clipping, w < 0; points and wide
  lines; 4x multisampling resolved; the out-of-memory wait with the kernel's overflow chunks; a job
  binning past all the overflow memory (it stops at the budget and keeps waiting); NV shader state
  (pre-shaded vertices without varyings); point sizes and line widths of 1e30, infinity and NaN,
  and a fragment shader reading 40 varyings (no overflow in debug builds); done interrupts after
  host time; jobs on the GPU thread (`--threads multi`) and stopping them; a snapshot while waiting
  for memory; identification as Mesa reads it; capture and replay; the same memory, byte for byte,
  with 1, 2, 5 and 16 render threads (`threads_render_the_same`), also with tile lists that change
  the clear colours and wait on the semaphore (`tile_lists_with_job_state`); the QPU fast path
  against the general path.
- The binning pre-pass: thousands of large draws of the same vertices, and more distinct
  vertices than its bound (`draws_hold_a_bounded_index_list`).
- The machine: the registers at 0x3fc0_0000, a job writing RAM through the 0xc000_0000 alias, the
  interrupt at the ARM-side controller and its acknowledgement, a snapshot round trip.

## Debugging

- `SBC_VC4_LOG=1`: a line per job (primitives, fragments, host time).
- `SBC_VC4_CL=1`: every control-list packet both threads execute (tile lists included).
- `SBC_VC4_TRACE=N`: the first N QPU instructions, disassembled.
- `SBC_VC4_DUMP=dir`: each finished frame as a PPM.
- `SBC_VC4_THREADS=N`: host threads for a job's tiles and vertices (default: cores − 2, at most 16).
- `SBC_VC4_QPU_FAST=0`: every QPU instruction on the general interpreter path.
- `SBC_VC4_IEEE_ADD=1`: `fadd`, `fsub` and `itof` round to nearest instead of truncating
  ([cost](#what-the-hardwares-float-rules-cost)).
- `SBC_VC4_JIT=0`: the QPUs interpreted (no JIT); `SBC_VC4_JIT_DUMP=1`: each block the JIT
  compiles, its instructions and the size of its IR and code.
- `SBC_VC4_CAPTURE=dir`: every job with the RAM pages it touches (as they were before it ran) in
  `dir/jobs.bin`; `vc4-replay dir/jobs.bin [first] [count]` (`cargo run --release -p vc4-3d
  --bin vc4-replay`) runs them again on the host in milliseconds, with the options above. This is
  how guest captures (once Mesa runs in the guest) become host tests.

## Performance

A 1920x1080 frame of 7680 Gouraud-shaded, depth-tested triangles with 4x overdraw (8.3 M
fragments, 10 M QPU instructions of 16 lanes; `cargo test --release -p vc4-3d -- --ignored bench
--nocapture`): about 310 ms of host time before the work below, 237 ms on one thread with the QPU
fast path, 50 ms with 16 threads (Apple M5 Max, 18 cores, shared with other jobs: load 9–13).

**Replays** of glmark2's scenes captured in the guest (1 s of each at 1920x1080,
`SBC_VC4_CAPTURE`, then `vc4-replay` with `SBC_VC4_THREADS=1` and `16`; whole replay including
page restores, best of two, host load 16–17). Every frame, and every job's primitive and
fragment counts, are the same with 1 and 16 threads. The QPU instruction counts are not: one
thread shades a few vertices ahead of those used, to fill its 16-vertex batches (the build
scene: 8,021,534 instructions on one thread, 7,649,251 on 16):

| Scene | jobs | 1 thread | 16 threads | |
|---|---|---|---|---|
| build | 54 | 706 ms | 297 ms | 2.4x |
| texture (linear) | 32 | 704 ms | 168 ms | 4.2x |
| shading (phong) | 21 | 727 ms | 191 ms | 3.8x |
| bump (high-poly) | 21 | 797 ms | 285 ms | 2.8x |
| effect2d (3×3 kernel) | 11 | 1195 ms | 173 ms | 6.9x |
| desktop (shadow) | 38 | 1253 ms | 239 ms | 5.3x |
| jellyfish | 13 | 1087 ms | 199 ms | 5.5x |
| shadow | 47 | 769 ms | 243 ms | 3.2x |
| refract | 57 | 855 ms | 212 ms | 4.0x |
| terrain | 276 | 4186 ms | 510 ms | 8.2x |

The scenes with little work per frame (build, bump, shadow) gain least: their binning (after
the coordinate shader) and the tile stores between jobs stay on one thread, and short jobs pay
for starting the workers. A 1080p rendering job alone scales 8–10x (terrain's 1177 ms to
113 ms, a 1080p job of 3.2 M fragments 263 ms to 35 ms).

**Where the time goes now**, one thread, by scene (samply on the replays):

| Scene | QPU (fragment) | QPU (vertex, coordinate) | TMU | tile loads/stores | rasterization, TLB, varyings | binning, vertex cache |
|---|---|---|---|---|---|---|
| shading (phong) | 56% | 7% | – | 10% | 13% | 9% |
| effect2d | 48% | – | 39% | 4% | 9% | – |
| jellyfish | 44% | 2% | 27% | 4% | 21% | 1% |
| terrain | 35% | 2% | 53% | 2% | 5% | 2% |
| build | 12% | 12% | – | 33% | 23% | 11% |

(build's tile stores were measured before they went a utile row at a time, which took its replay
from 706 to 478 ms on one thread.) The fast path takes 63% (effect2d) to 96% (phong) of the ALU
instructions; the rest are colour packs and texture-result unpacks on the general path.

### What the QPU JIT gained

The same replays with the JIT (`SBC_VC4_JIT=0` against the default; best of two, alternating,
host load 10–13; `vc4-replay` of this build). Every frame is the same in all four runs of each
scene, and so are every job's statistics with the JIT and without at the same thread count:

| Scene | 1 thread, interpreted | 1 thread, JIT | | 16 threads, interpreted | 16 threads, JIT | |
|---|---|---|---|---|---|---|
| build | 647 ms | 571 ms | 1.13x | 262 ms | 250 ms | 1.05x |
| texture (linear) | 676 ms | 537 ms | 1.26x | 156 ms | 144 ms | 1.09x |
| shading (phong) | 687 ms | 422 ms | 1.63x | 167 ms | 129 ms | 1.29x |
| bump (high-poly) | 746 ms | 554 ms | 1.35x | 251 ms | 260 ms | 0.96x |
| effect2d (3×3 kernel) | 1284 ms | 753 ms | 1.71x | 134 ms | 104 ms | 1.30x |
| desktop (shadow) | 1152 ms | 864 ms | 1.33x | 192 ms | 159 ms | 1.21x |
| jellyfish | 967 ms | 631 ms | 1.53x | 162 ms | 115 ms | 1.40x |
| shadow | 649 ms | 507 ms | 1.28x | 216 ms | 195 ms | 1.11x |
| refract | 793 ms | 573 ms | 1.38x | 199 ms | 176 ms | 1.13x |
| terrain | 4028 ms | 2978 ms | 1.35x | 523 ms | 398 ms | 1.31x |

On one thread this is what the estimate expected for the ALU-bound and texture-heavy scenes
(1.6–1.7x for phong and effect2d), and in the scenes with little shading the binning, the tile
stores and the rasterizer were and remain most of a frame. With 16 threads the serial parts
(binning, the tile stores between jobs, starting the workers) weigh more. The browser build, in
Node (V8, as Chrome), one thread, `tools/wasm-vc4-replay.mjs` on the same captures (frames
identical):

| Scene | interpreted | JIT | |
|---|---|---|---|
| build | 868 ms | 758 ms | 1.15x |
| texture (linear) | 969 ms | 811 ms | 1.20x |
| shading (phong) | 841 ms | 449 ms | 1.87x |
| bump (high-poly) | 938 ms | 620 ms | 1.51x |
| effect2d (3×3 kernel) | 1727 ms | 1223 ms | 1.41x |
| desktop (shadow) | 3122 ms | 2303 ms | 1.36x (run again on its own: the first round overlapped a build) |
| jellyfish | 1527 ms | 1046 ms | 1.46x |
| shadow | 1007 ms | 802 ms | 1.25x |
| refract | 1155 ms | 798 ms | 1.45x |
| terrain | 6494 ms | 5068 ms | 1.28x |

### What the hardware's float rules cost

The truncating `fadd`/`fsub` ([float arithmetic](#float-arithmetic)) is IEEE's sum, its exact
error (five more additions) and a step back, then the NaN operands: about 20 IR operations
where IEEE's sum took 4. Phong's fragment shader (92 instructions) went from 623 IR nodes and
4.6 KB of AArch64 code to 1479 and 8.7 KB. The glmark2 replays above (captured again; `vc4-replay`
of the build before against this one, two pairs alternating, the mean of each; host load 8–11):

| Scene | 1 thread, before | after | | 16 threads, before | after | |
|---|---|---|---|---|---|---|
| build | 857 ms | 900 ms | +5% | 262 ms | 249 ms | −5% |
| texture (linear) | 826 ms | 830 ms | 0% | 104 ms | 109 ms | +5% |
| shading (phong) | 981 ms | 1356 ms | +38% | 218 ms | 244 ms | +12% |
| bump (high-poly) | 1220 ms | 1489 ms | +22% | 395 ms | 412 ms | +4% |
| effect2d (3×3 kernel) | 6922 ms | 6459 ms | (−7%: noise) | 446 ms | 451 ms | +1% |
| desktop (shadow) | 3107 ms | 3043 ms | −2% | 333 ms | 341 ms | +2% |
| jellyfish | 3946 ms | 4270 ms | +8% | 422 ms | 450 ms | +7% |
| shadow | 868 ms | 942 ms | +9% | 186 ms | 188 ms | +1% |
| refract | 2175 ms | 2470 ms | +14% | 398 ms | 425 ms | +7% |
| terrain | 8446 ms | 8870 ms | +5% | 688 ms | 726 ms | +6% |

The 1080p benchmark frame: 34.7 ms before, 36.6 ms after (16 threads). In the browser build
(Node, `tools/wasm-vc4-replay.mjs`) phong's JIT replay went from 1257 ms to 1464–1776 ms and
jellyfish's from 4934 ms to 5157–5238 ms. A native round-toward-zero add would need FPCR's
rounding mode switched around it on AArch64 (WebAssembly has none): measured on the same Mac a
switch costs about 8 ns, against about 1.5 ns for the four additions, so the composed add is
the cheaper way.

**`SBC_VC4_IEEE_ADD=1`** trades the last bit for that time: `fadd`, `fsub` and `itof` round to
nearest (IEEE) instead of truncating, in the interpreter and the JIT; every other rule stays the
hardware's (a NaN operand an infinity, zero sums +0, `ftoi` out of range 0, `fmul`'s NaN rule,
pack 8 saturating by C). It is read from the environment once; a QPU takes the mode when a program
starts and the JIT keeps the blocks of the two modes apart (keyed by the mode). The browser build
has no environment: it exports `sbc_vc4_ieee_add(on)` (`tools/wasm-vc4-replay.mjs` calls it under
`SBC_VC4_IEEE_ADD=1`), which the pages do not call yet. On the captures above, one thread, two
pairs (host load 12–14; the times are higher than in the table, the ratios are what counts):

| Scene | main (IEEE, no NaN rules) | hardware rules (default) | `SBC_VC4_IEEE_ADD=1` |
|---|---|---|---|
| shading (phong) | 1693, 1699 ms | 2362, 2279 ms (+37%) | 1930, 2057 ms (+18%) |
| bump (high-poly) | 2098, 2126 ms | 2634, 2622 ms (+24%) | 2350, 2367 ms (+12%) |

What stays is the NaN rules' cost, which the switch keeps. With the switch the GLES 2 scenes'
frames and the GLES2 compositor's (the desktop capture) are the same as before the hardware rules,
pixel for pixel.

**Fewer NaN rules.** The lowering (`jit.rs`, `Lower::known`) keeps, for each IR value and each
register through the block's writes, whether it can be a NaN (and whether it can be an
infinity), and leaves the NaN rule out for an operand that cannot: an `fmul` result (never a NaN
under these rules), an `itof` result, a constant, small immediate or load immediate that is no
NaN (the per-element signed ones are not: -1 is 0xffffffff), a move of such a value (`or x, x`,
`fmax x, x`, `v8min x, x`), and an `fadd`/`fsub` of two values that are no NaN, one of them
finite. Everything else is unknown: what a block reads from registers it did not write,
uniforms, varyings, the TMU's and the SFU's results, tile-buffer loads, any unpack or pack; a
conditional write keeps only what both values have in common. `fold` already makes each value's
NaN test once per block; the test is now one float compare (`x == x`), made on the operand as
read (also for `fsub`, which flips the sign after), a square's infinity is +Inf, and `x + x`
tests x once. `jit_known_not_nan_does_not_overclaim` checks a register known clean and then
loaded with a NaN uniform, a conditional NaN write and the per-element -1 (the random program
check found that one). Phong's fragment shader: 623 IR nodes on main; with the hardware's rules
1479 before this, 1315 with the analysis, 1229 with the shared tests, 1210 with the one-compare
test (931 with the switch, 1200 before). What remains is the truncation itself (about 10 IR
operations on each `fadd`/`fsub`: TwoSum, the step back, the +0) and the NaN rules on operands
that come from varyings, uniforms or the SFU (34 of phong's 60 `fmul` keep theirs). One thread,
two pairs (host load 7–9), the means:

| Scene | main | hardware rules, before | after | `SBC_VC4_IEEE_ADD=1`, after |
|---|---|---|---|---|
| shading (phong) | 955 ms | 1337 ms (+40%) | 1251 ms (+31%) | 1079 ms (+13%) |
| bump (high-poly) | 1180 ms | 1429 ms (+21%) | 1379 ms (+17%) | 1263 ms (+7%) |
| refract | 1808 ms | 2143 ms (+19%) | 2065 ms (+14%) | 1929 ms (+7%) |
| terrain | 5950 ms | 6342 ms (+7%) | 6307 ms (+6%) | 6013 ms (+1%) |

The frames are the same as before the analysis, with the JIT and without, and with the switch
the same as main's (every capture above, pixel for pixel).

## Results in the guest

Raspberry Pi OS Lite (trixie, kernel 6.18.50, Mesa 26.2.6) with Mesa, kmscube, glmark2 and gcc
(the GPU image of `scripts/raspios-gpu-setup.txt`, copy-on-write), HDMI at 1920x1080 through vc4 KMS.

**Bring-up and kmscube** (`scripts/rpi3-v3d.txt`, from the first boot, saves `out/rpi3-v3d.snap`):
`vc4-drm soc:gpu: bound 3fc00000.v3d (ops vc4_v3d_ops [vc4])`; `eglinfo` on GBM: `OpenGL ES
profile renderer: VC4 V3D 2.1`, `OpenGL ES 2.0 Mesa 26.2.6`; kmscube's lit cube on HDMI,
600 frames at 58.8 fps. That is a guest-time rate that follows the host's speed: each frame's
done interrupt waits for the host time its jobs took (about 14 ms per 1080p frame on an otherwise
idle M-series Mac; 32 fps on the same Mac with other builds running). With `SBC_GPU_TIME=0` the
interrupts come at once and the rate no longer depends on the host.

![kmscube on the emulated VideoCore IV](img/rpi3-kmscube.png)

**The GLES 2 scenes of the GL suite** (`tests/gpu/gles2test.c`, 128x128) on the V3D against
llvmpipe in the same guest, a scene at a time (`tools/serial_test_script.py` writes the script:
the source goes in over the serial console, it is built with gcc in the guest):

| Scene | Result |
|---|---|
| clear, blend_modes, tex_nearest, tex_formats, tex_etc1, stencil, scissor, polygon_offset, branches | pass, exact |
| colormask, discard_fragcoord, vs_math, near_clip, loop_fragdepth | pass (max difference 1–2) |
| tri_color, depth, blend, cube, points_lines, indexed, cubemap, fbo_texture | pass (under 0.2% of pixels differ: edges) |
| tex_linear_mip | pass (0.12% of pixels, max 17: filtering at level transitions) |
| many_tris | differs (22% of pixels): 20000 sub-pixel triangles; the image matches a model of the hardware's 12.4 snapping to 3 of 16384 pixels, llvmpipe snaps to 1/256 pixel |
| derivatives_math | not run: Mesa's vc4 does not offer `GL_OES_standard_derivatives` |

With the truncating `fadd` ([float arithmetic](#float-arithmetic)) the same: of the 32 frames two
change, by one level (fbo_texture 1 pixel; loop_fragdepth 71 pixels, its mean difference from
llvmpipe 0.252 before, 0.251 after); the table above holds as it is.

The guest runs found three model bugs, all fixed with unit tests: the configuration's "clockwise"
bit means clockwise with y up (kmscube showed the cube's back faces), a conditional instruction sets
the flags only in the lanes where it executes (Mesa's loops ended after one pass), and ETC1's
differential base colours wrap as Mesa's decoder does.

**glmark2-es2-drm** (`scripts/rpi3-glmark2.txt`, 2023.01, 1920x1080 on HDMI, all scenes at their
default durations): every scene runs to its end, `GL_RENDERER: VC4 V3D 2.1`, **glmark2 Score: 21**.
The frame rates are guest-time rates: a job's done interrupt waits for the host time it took, but
at most 50 ms (well inside the kernel's hang check), so scenes whose frames take longer report about
20 fps (most of the shading scenes; their real host cost is higher). build 57 fps; texture 31/24/23;
gouraud 41; ideas 25; pulsar 26; desktop blur 2, shadow 10; terrain 3; refract 5; shadow 14;
jellyfish 21. The pictures were not compared against a reference (glmark2's own `--validate`
references do not match llvmpipe either, as on the Pi 4).

**On several host threads** (the [parallel rendering](#parallel-rendering)): the GLES 2 scenes
above give byte-identical images (the same checksum over all of them) with the default threads,
with `SBC_VC4_THREADS=1` and with `--threads multi`, and still 23 of 24 against llvmpipe. glmark2
frame by frame through `vc4-replay`: see [Performance](#performance). Frame rates with 1 thread
and with the default (16 here), `--threads multi` so the guest's clock is the host's and nothing
caps a job's time: the table in [raspberry-pi-3.md](raspberry-pi-3.md#3d-gpu-speed)
(`scripts/rpi3-glmark2-scenes.txt`, the Pi 4's scenes, 5 s each).

**The desktop** (`scripts/rpi3-desktop.txt`): Raspberry Pi OS with desktop (trixie 2026-10-06,
labwc, Mesa 26.2.2; `scripts/raspios-desktop-fixture.sh` makes the working image, with a cloud-init
user as Raspberry Pi Imager would, and `scripts/rpi3-desktop-setup.txt` adds mesa-utils and
glmark2-es2-wayland on its first boot) on the 3B+ with 1 GiB, HDMI at 1920x1080. It boots to the
labwc desktop (the panel, the wallpaper, the Wastebasket) without changes to the image. **labwc
composes in software on a Pi 3**, emulated or real: Pi OS's `labwc-pi` sets `WLR_RENDERER=pixman`
on every Pi whose GPU has no MMU (`raspi-config nonint gpu_has_mmu` is true only on a Pi 4 or 5),
so on a Pi 3 the V3D draws the applications that use OpenGL ES, not the desktop itself; the HVS
scans the composed frame out. On that desktop the script checks:

- `eglinfo -p wayland`: `OpenGL ES profile renderer: VC4 V3D 2.1`;
- es2gears in a window, on the vc4 render node (on llvmpipe it holds none): the red gear's face
  is drawn (`c11800`; llvmpipe in the same guest gives `c21800`, so the colour alone does not tell
  them apart);
- glmark2-es2-wayland, 800x600 in a window: build 157 fps, texture 336, shading (phong) 119,
  desktop (shadow) 97, score 176 (`--threads multi`, host load 6–8; guest-time rates, as above);
- Chromium 154 with its defaults on Pi OS (GPU rasterization and compositing on vc4; its GPU
  process holds `renderD128`): the window, its light-blue tab strip (`d3e3fd`) and the page;
- labwc restarted with its GLES2 renderer (`WLR_RENDERER=gles2` in
  `~/.config/labwc/environment`, what the Pi 4 runs): the desktop composed on the V3D is the
  software compositor's (both read back with `grim`, the notifications' corner left out) with no
  pixel off by more than 16, and es2gears draws in it. With IEEE rounding the two were the same
  pixel for pixel; with the hardware's truncating `fadd` 1712 pixels are off by 3 to 13, along
  the wallpaper's and the icons' sharp edges. Only the vertex shaders' `fadd` makes that
  (switching the rule off for them alone gives the old frames): a position whose IEEE sum
  rounds up onto a 12.4 screen position is truncated just below it and `ftoi` snaps it 1/16
  pixel lower, so the textured quad and its bilinear samples move by 1/16 texel (at most 1/16
  of two neighbouring texels' difference, 16). Whether a real Pi 3 composes it so is not known:
  Pi OS composes in software there;
- no vc4 or V3D errors in the kernel log.

Chromium found a QPU bug: its tab strip was black. Skia clips the strip with an analytic rounded
rectangle whose coverage is `clamp(r - length(d), 0, 1)` with `d = 0` inside the shape; Mesa's
`sqrt` is `rcp(rsq(x))` with a Newton-Raphson step on each, which multiplies `rsq(0) = Inf` by 0,
and the model's IEEE `0 x Inf = NaN` then lost the NaN in `fmax(NaN, 0) = 0`: coverage 0. The
model now follows [VC4C](https://github.com/doe300/VC4C/blob/60c45367f58ac2dccd1d98c5a234e8a0509aaf8e/src/asm/OpCodes.cpp)'s emulator of the QPU: a product with a zero operand is +0
whatever the other operand is ("multiplication with zero beats any NaN/Inf considerations"), so
`sqrt(0)` comes out 0 and the strip is drawn; and `fmin`, `fmax`, `fminabs` and `fmaxabs` order NaN
above Inf instead of skipping it (its hardware measurements in `OpCodes.h`; Mesa's CI lists piglit's
`fs-nan-builtin-max`/`-min` as failing on a real Pi 3, which the old `maxNum` behaviour would
pass), with its rules for zeros and denormals. Both in the interpreter and the JIT
(`zero_products_and_nan_ordering`, `sqrt_of_zero_as_mesa_computes_it`). Found with a capture of
Chromium's start (`SBC_VC4_CAPTURE`): 880 jobs; replaying the one that rasterized the strip,
pixel by pixel, pointed at the fragment shader.

Time to the desktop (the panel and the wallpaper on HDMI, from power-on; Apple M5 Max, 18 cores,
shared): one thread (`--threads single`, the default: the four cores in turns) 17.6 s of guest
time, 62 s of host time; the whole script (Chromium, the compositor restart included) 135 s of
guest time, 272 s of host time, 99.6 G instructions, 1.5 GB of host memory (load 20–29).
`--threads multi`: the desktop at 32 s of guest time, 48 s of host time; the whole script 166 s of
guest time, 186 s of host time, 100 G instructions, 2.1 GB (load 20–25). From a fresh
working image (the fixture, then `rpi3-desktop-setup.txt`, now on one thread: the first boot's
serial login at 35 s of guest time, the packages installed by 69 s) the check passes too: the
desktop at 17.4 s of guest time (50 s of host time), the whole script in 135 s (234 s of host
time, load 25–55).

**The plymouth stall** (fixed): on one thread the desktop used to come at 381 s of guest time
(407 s of host time). The initramfs's plymouthd (the splash: `splash` in the image's
`cmdline.txt`) drew its animation without a break from 2.5 s to 367 s of guest time while the
other three cores idled and the initramfs waited in `plymouth --newroot` for an answer. The cause
was the counter: the cores take turns of 20 µs on one host thread, each on its own clock, and each
turn starts at the round's start, so a core could read CNTVCT a few µs behind a value another core
had read in the same round. On hardware the counter is one clock for every core, and Linux's vDSO
relies on that: `clock_gettime` computes `(cycles - cycle_last) & mask` with the 56-bit mask, so a
counter one cycle behind the timekeeper's `cycle_last` gives a delta of 2^56 - 1, and with the
19.2 MHz clocksource's `mult` before NTP adjusts it (873813333, shift 24) that wraps in 64 bits to
365.07 s ahead ((mult mod 256) x 2^32 ns; arm64's vDSO has no overflow guard, x86's has).
plymouthd's event loop takes "now" once and then runs every timer due by then; its frame timer
re-arms itself 20 ms after the real now, still before that "now", so the loop ran frame after
frame (each one tty and VT ioctls: `flush_head` sets the graphics mode and the terminal's input
mode) for 365 s without going back to `epoll_wait`, where the `--newroot` request waited. Found
by sampling the cores over the gdb stub (the task on each core from the run queue's `curr`, the
blocked tasks' kernel stacks from their saved context): the initramfs's `plymouth --newroot` in
`epoll_wait`, `/init` waiting for it, plymouthd in its frame loop; 365.07 s is the stall's length.
Whether it happened depended on where the tick landed against a vDSO read on another core: other
quanta (`SBC_QUANTUM`), `--smp 1`, an extra word on the command line or `plymouth.debug` all
missed it. Now every core reads the counter as at least the latest value any other core has read
(`counter_floor_ns` in `arm-a64`, set by the machine before each turn with
`arm_a64::sysreg::set_counter_floor`; the core's own clock, its turn and its timers stay as they
were), so the counter never runs backwards between cores, also across a snapshot
(`counter_reads_after_restore`; the tests `the_counter_never_runs_backwards_between_cores` and
`a_restore_does_not_take_the_counter_back` in `bcm2837`). With a thread per core the clock
is the host's, the same for all cores, and the stall never happened. The floor is not quite
gone there: one set during one-thread turns (under a debugger, say) stays in effect after a
switch to a thread per core, so a core's counter reads can stand still for at most about one
turn (20 µs) after the switch.

**Where the host time goes** (`sample` on the single-threaded emulator while it waited for the
desktop, before the plymouth fix): a third of it was the script's own `wait-pixel`, which composed
the whole 1920x1080 screen after every slice to look at one pixel. It now looks every 20 ms of
guest time: the same 381 s of guest time to the desktop took 640 s of host time before and 407 s
after. The rest is the CPU JIT's code and its dispatch.

## Not modelled or not verified yet

- Early Z is not used to skip fragments (results are the same: the late test decides).
- BGR565 stores do not dither; the 64-bit (HDR) tile buffer has only its tile size.
- Per-sample Z in 4x mode is the pixel centre's; sample positions are a standard rotated grid.
- TMU: child images, BW1/A4/A1/RGBA64/YUV422R, the cache swizzle; no TMU or SFU latencies (results
  are there at once: correct programs do not notice).
- VPM DMA in 16- and 8-bit modes; VG shader state; the alpha-mask and VG-mask paths are minimal.
- Performance counters read 0.
- Float rules no measurement reaches ([float arithmetic](#float-arithmetic) has them): an
  `fadd`/`fsub` overflow (an infinity where rounding to nearest gives one; IEEE truncation would
  give FLT_MAX), Inf + -Inf (IEEE's NaN), the sign of a negative sum below FLT_MIN (-0; VC4C's
  emulator +0), `ftoi` of -2^31 (0x80000000; VC4C's emulator 0) and near FLT_MAX; how `fmul`
  rounds an inexact product (to nearest here: the table's products are exact or overflow); the
  SFU's results for 0 and negative inputs are IEEE's (1/0 = Inf, rsqrt of a negative number NaN).
- The multiply pipe's flags (`sf` with the add pipe idle) are not verified: VC4C's table took
  them from the add pipe. `fmul` sets them from the result as a float (C above zero) and `mul24`
  and the 8-bit operations Z and N from the bits with C clear; VC4C's emulator has C never set
  for `fmul` (but set for its NaN case) and set on a 32-bit overflow for `mul24`.

## Remaining

- The desktop with labwc's GLES2 renderer is checked for a static desktop and a GL client, not
  for long use: vc4 keeps every buffer in CMA (256 MiB), which is why Pi OS composes in software
  on a Pi 3. Firefox was not tried.
- Faster TMU paths (texel addressing, format decoding and filtering per lane: now the largest
  part of a frame in the textured scenes).
- The QPU JIT: blocks across branches (loops stay in the interpreter), and an x86-64 backend
  (on x86-64 hosts the QPUs are interpreted).
- Binning after the coordinate shader is serial.
