# The V3D 3D GPU

The BCM2711's VideoCore VI 3D block (V3D 4.2.14) is modelled in the `v3d` crate, well enough
for the stock Raspberry Pi OS kernel driver (`v3d`) and Mesa's userspace drivers (`v3d` for
OpenGL ES 3.1 / OpenGL 2.1, `v3dv` for Vulkan 1.3) to run unmodified. Display output goes through
the separately modelled vc4 KMS pipeline (HVS, pixel valve, HDMI), as on the real board.

There is no public hardware specification for V3D 4.x. The model is derived from the code that
drives the hardware:

- the kernel driver (`drivers/gpu/drm/v3d`): registers, MMU, job submission, interrupts;
- Mesa's `src/broadcom/cle/v3d_packet.xml`: every control-list packet and state record
  (`tools/gen_v3d_packets.py` generates `v3d/src/packets.rs` from it);
- Mesa's QPU packer/disassembler (`src/broadcom/qpu`): the 64-bit instruction encoding;
- Mesa's compiler (`src/broadcom/compiler`): the instruction semantics it relies on (signal
  latencies, flags, TMU/TLB/VPM protocols, payload registers, varyings);
- Mesa's gallium and Vulkan drivers: memory layouts, tile sizes, mip chains, TFU and CSD setup.

## What is modelled

| Part | Model |
|---|---|
| Hub / core registers | identification (4.2 rev 14, 1 core, 8 QPUs, TFU, MMU), interrupts (one line, SPI 74), caches (flushes complete at once), performance-counter registers |
| MMU | single-level page table of 4 KiB entries (64 KiB/1 MiB pages are filled as 4 KiB entries by the driver), 32-bit virtual space to RAM |
| Jobs | binning (CT0), rendering (CT1), TFU and CSD start when the kernel writes the kick register; results are computed then, the done interrupt follows after the host time the job took (`SBC_GPU_TIME` scales it; 0 = at once) |
| Control lists | branches and sub-lists, all state packets of `v3d_packet.xml`, draws (arrays, indexed with restart, instanced, indirect), base vertex/instance |
| Vertex pipeline | attribute fetch (float, half, fixed, byte/short/int, 2_10_10_10, normalised, integer, instance divisors, default values), coordinate and vertex shaders on the VPM layout Mesa compiles for |
| Primitives | points, lines, line loops/strips, triangles, strips, fans (GL and D3D provoking vertex), culling by facing, clipping against the near/far planes and a ±16k-pixel guard band (polygon clipping in clip space, varyings interpolated there) |
| Binning | per-tile primitive lists (kept on the host, keyed by the tile allocation address the render job names; a restored snapshot re-bins) |
| Rasterization | 1/256-pixel fixed point, top-left fill rule, 2×2 quads, 4× MSAA coverage, wide lines, points with point coordinates, scissor/clip window, polygon offset |
| Fragment shading | 16-lane QPU threads of four quads; payload W / centroid W / Z, perspective-correct, noperspective and flat varyings through `ldvary`, implicit point/line varyings, primitive ID |
| Per-sample ops | early and late depth (32F/24/16) and stencil tests with front/back state, occlusion queries, blending (all factors, add/sub/rsub/min/max/mul), colour write masks, TLB reads (framebuffer fetch) |
| Tile buffer | per render target internal type (8-bit unorm, 8/16/32-bit integers, f16, f32), clears, loads and stores to raster, LT, UB-linear and UIF (XOR) layouts with format conversion (RGBA8, sRGB, 565, 4444, 5551, 10_10_10_2, 11_11_10F, f16/f32/int formats, D32F, D24S8, D16, S8), R/B swap, Y flip, MSAA resolve |
| QPU | the V3D 4.2 instruction set: add/mul ALU ops with input unpacks and output packs, conditions, flag push/update, branches with delay slots and uniform-stream branches, thread switches (last-thread-switch protocol), signals (`ldunif*`, `ldtmu`, `ldvary`, `ldtlb*`, `wrtmuc`, small immediates, rotate), SFU ops, VPM loads/stores, multiply via MULTOP/UMUL24 |
| TMU | texture lookups (1D/2D/3D/cube/arrays, nearest/bilinear/trilinear, all wrap modes and border colours, LOD from quad derivatives or explicit, bias, offsets, gather, shadow compare, swizzles, sRGB, 16- and 32-bit returns); uncompressed formats, ETC2/EAC, BC1-3; general memory loads, stores and atomics |
| TFU | retiling copies and mipmap generation (2×2 box filter) |
| CSD | compute dispatch: workgroups, supergroups, 16-invocation batches, payload registers, barriers |

Not modelled: ASTC textures, transform feedback, geometry/tessellation shaders (V3D 4.2 has
them but Mesa only uses them for GL 3.2+ features), the multisample flag stack ops, dithering.
Performance counters read 0.

## Evaluation

All checks run in the guest, on the stock Raspberry Pi OS Lite image with Mesa 26.2 from its
repositories (`scripts/raspios-gpu-setup.txt`, `scripts/raspios-gpu-devtools.txt` prepare a
persistent copy of the image with `--sd-persist`).

**Pixel comparison against Mesa's software renderers** (`tests/gpu/`, `scripts/gpu-gltest.txt`;
start `tools/gpu_server.py` on the host first): the same scenes are rendered on the emulated
V3D and on llvmpipe (OpenGL ES) or lavapipe (Vulkan) in the same guest, then compared pixel by
pixel. A scene passes when fewer than 1% of its pixels differ by more than 12/255 in any channel.

**kmscube** (`scripts/gpu-kmscube.txt`): the rotating, lit cube on HDMI at 60 fps.

**glmark2-es2-drm** (`scripts/gpu-glmark2.txt`): the full benchmark at 1920×1080 on HDMI.
glmark2's own `--validate` is not used as ground truth: its 2023.01 references fail in the same
places on llvmpipe in this guest (`scripts/gpu-glmark2-validate.txt` runs both).

**Vulkan** (`vulkaninfo`, `tests/gpu/vktest.c`).

**The Mesa that Ubuntu's snaps use** (`tests/gpu/run-snap-mesa.sh`): Ubuntu 26.04 runs GNOME on
its own Mesa (26.0) but Firefox, a snap, on the `mesa-2404` snap's Mesa 25.2. The same scenes
run in the Ubuntu guest against that Mesa and its llvmpipe; `tests/gpu/build.sh` builds the
program in the Pi OS guest first (Ubuntu Desktop has no compiler), and
`tests/gpu/dump-snap-mesa.sh` dumps that Mesa's QPU code for a scene (`V3D_DEBUG=qpu,fs`). Its
compiler puts real work in all three branch delay slots, which caught the emulator running only
two of them (scatter128 failed, Firefox lost rectangles and drew stray glyphs).

Firefox's text found another. Glyphs went missing on text-heavy pages (GitHub's): they reached
the atlas and the text shader sampled them, but some never reached the page tiles. Mesa grows a
control list by branching to a new buffer wherever the allocator puts it, and the list
walker stopped at the first address past the list's end, so a list chained through a buffer
above its end lost the draws after it (the later glyphs of a frame) and one starting above its
end was skipped. A list now ends where its address meets the end address, as on the hardware
(`bin::tests`: a list continued in a lower buffer, and one continued through a higher buffer).
That alone is enough to drop glyphs, and it happens: counted in December 2026, opening a dense
text page or a GitHub repository page in Firefox makes three or four such lists, cut after 0, 686
or 2048 packets by the old check. The same change (November 2026, before 0.1.0) also stopped
render jobs from replaying another job's stale tile lists, which could lose or garble draws as
well; which of the two the November reports saw was not separated. With both fixed, those pages
give the same pixels as Firefox on llvmpipe and with its Software WebRender.

Firefox draws text with subpixel (colour) antialiasing on the V3D, as on a real Pi 4. WebRender
needs dual-source blending for it (`GL_EXT_blend_func_extended`, which the `text_dual_source`
scene covers), and Mesa's v3d driver always offers it on V3D 4.2; the emulator has no say in
that. `RUST_LOG=webrender=info` shows Firefox's choice, `default_font_render_mode: Subpixel`,
on the V3D as with llvmpipe ([docs/raspberry-pi-4.md](raspberry-pi-4.md#ubuntu-desktop) has the
measurements). Where WebRender cannot find an opaque background behind a text run it draws that
run in grayscale on any GPU.

Firefox also found what no scene did: the TMU cached each texture setup by the address of its
records for the whole job, but Mesa's PBO uploads (a buffer-texture view per `glTexSubImage2D`
from a pixel buffer, drawn into the glyph atlas) free and reuse that memory within one job, so
later uploads read the first one's size and buffer and glyphs came out blank. Cached setups are
now checked against the records' bytes. `SBC_V3D_DRAWS=1` also lists each distinct texture setup
(format, size, tiling, swizzle, how it is sampled), which is how that showed up.

## Results (November 2026, Raspberry Pi OS Lite trixie, kernel 6.18.50, Mesa 26.2.6)

### Pixel comparison against llvmpipe / lavapipe (128×128 scenes)

| Scene | API | Result |
|---|---|---|
| clear, tri_color, flat, depth, blend | GLES 3.1 | pass (max channel difference 0–1) |
| tex_nearest, tex_linear_mip (TFU mipmaps, trilinear, repeat/mirror) | GLES 3.1 | pass (max 5) |
| cube (lit, perspective, depth, culling) | GLES 3.1 | pass (max 1) |
| stencil, scissor, discard_fragcoord (gl_FragCoord, gl_FrontFacing) | GLES 3.1 | pass (max 0) |
| points_lines (6-pixel points, lines) | GLES 3.1 | pass (0.01% of pixels differ: line end pixels) |
| instanced_indexed (instancing, gl_VertexID, primitive restart) | GLES 3.1 | pass (max 1) |
| derivatives_math (dFdx/dFdy, sin, exp2, log2, pow, inversesqrt) | GLES 3.1 | pass (max 1) |
| cubemap, rgba16f_target (render to f16, sample back) | GLES 3.1 | pass |
| compute (shared memory, barrier, SSBO) | GLES 3.1 | exact (256 of 256 values) |
| text_dual_source, text_const_color, text_r8_alpha, tex_bgra (glyph masks: dual-source and constant-colour blending, R8 and BGRA textures, texture swizzles) | GLES 3.1 | pass (max 1) |
| depth_ids, instanced_int, vs_fetch, tex_array, scatter128 (WebRender's habits: front-to-back depth ids 2^-22 apart, integer instance attributes, vertex texelFetch from RGBA32F/RGBA32I, array textures, 1-pixel points into RGBA32F/RGBA32I) | GLES 3.1 | pass (max 1) |
| glyph_copies, big_tex_layout, render_big_targets, row_uploads, many_instances, partial_update, small_cache, cache_grow (a 1024x4 RGBA32F/RGBA32I data texture copied into a bigger one by copy-image and by blit, as WebRender's GPU cache grows; partial tile updates with scissored colour and depth clears; 1024x1 and 1024x2 LT-tiled data textures written by points and read by a vertex shader; 1024 instanced quads fetching their rectangles by gl_InstanceID; single- and multi-row PBO uploads into 1024-wide RGBA32F/RGBA32I textures, as WebRender updates its GPU cache; staged glyphs copied into atlases by copy-image, framebuffer blit and CopyTexSubImage; 2048² and 1024x4096 R8/RG8/RGBA8 textures read across their whole XOR-tiled area, after CPU upload and after rendering into them) | GLES 3.1 | pass (max 0–1) |
| atlas_pbo (pixel-unpack uploads with row length and skips into 1024² RGBA8 and 2048² R8 atlases) | GLES 3.1 | texelFetch and RGBA8 exact; R8 with LINEAR at texel centres differs: llvmpipe returns the average of two neighbours there, V3D the texel |
| vk_depth_tris (depth test, push constants) | Vulkan 1.1 | pass (max 1) |
| vk_texture_blend (staging upload, vkCmdBlitImage mipmaps, trilinear, blending) | Vulkan 1.1 | pass (max 4) |
| vk compute (shared memory, barrier, storage buffer) | Vulkan 1.1 | exact (1024 of 1024 values) |

### kmscube

The cube rotates, lit, on HDMI: 60 fps when GPU time is not charged (`SBC_GPU_TIME=0`), 30 fps
with it (each 1080p frame takes about 24 ms of host time, so every other vblank is missed). A
snapshot taken mid-run restores and the run continues to its last frame.

### Vulkan

`vulkaninfo` lists `V3D 4.2.14.0` (driver `V3DV Mesa`, Vulkan 1.3, conformance version 1.3.8.3)
next to lavapipe. Through VK_KHR_display, v3dv finds the HDMI monitor (`sbc-emu HDMI 1920x1080`,
13 modes, one plane), and `tests/gpu/vkdisp.c` (`scripts/gpu-vkdisp.txt`) presents 1500 frames
from a FIFO swapchain on it: v3dv allocates the images on vc4, clears them on the V3D, and vc4
scans them out. `vkcube --wsi display` (vulkan-tools 1.4.304) segfaults in the client during
instance setup on this image, before any GPU work, even with only the v3dv driver and the
device-select layer turned off; the same Vulkan calls work from the small test program, so it
is not part of the evaluation.

### glmark2-es2-drm 2023.01 at 1920×1080 (all scenes, default durations)

glmark2 score **12**. The frame rates are guest-time rates: each GPU job's done interrupt is held back
by the host time the job took, so they show how fast the interpreted GPU is on the host
(here an Apple-silicon Mac), not how fast a real Pi 4 is. This table was measured with the GPU
on one host thread, before [parallel rendering](#parallel-rendering).

![glmark2 scenes on the emulated V3D](img/glmark2-1080p.png)

| Scene | Options | FPS | Frame time |
|---|---|---|---|
| build | `use-vbo=false` | 45 | 22.487 ms |
| build | `use-vbo=true` | 45 | 22.445 ms |
| texture | `texture-filter=nearest` | 20 | 52.561 ms |
| texture | `texture-filter=linear` | 14 | 72.126 ms |
| texture | `texture-filter=mipmap` | 13 | 80.173 ms |
| shading | `shading=gouraud` | 29 | 35.565 ms |
| shading | `shading=blinn-phong-inf` | 16 | 66.194 ms |
| shading | `shading=phong` | 10 | 107.283 ms |
| shading | `shading=cel` | 9 | 117.356 ms |
| bump | `bump-render=high-poly` | 10 | 106.374 ms |
| bump | `bump-render=normals` | 19 | 55.441 ms |
| bump | `bump-render=height` | 13 | 78.955 ms |
| effect2d | `kernel=0,1,0;1,-4,1;0,1,0;` | 2 | 551.312 ms |
| effect2d | `kernel=1,1,1,1,1;1,1,1,1,1;1,1,1,1,1;` | 3 | 488.422 ms |
| pulsar | `light=false:quads=5:texture=false` | 16 | 65.404 ms |
| desktop | `blur-radius=5:effect=blur:passes=1:separable=true:windows=4` | 1 | 1969.127 ms |
| desktop | `effect=shadow:windows=4` | 2 | 620.023 ms |
| buffer | `columns=200:interleave=false:update-dispersion=0.9:update-fraction=0.5:update-method=map` | 9 | 117.919 ms |
| buffer | `columns=200:interleave=false:update-dispersion=0.9:update-fraction=0.5:update-method=subdata` | 9 | 117.324 ms |
| buffer | `columns=200:interleave=true:update-dispersion=0.9:update-fraction=0.5:update-method=map` | 9 | 114.830 ms |
| ideas | `speed=duration` | 11 | 96.026 ms |
| jellyfish | `<default>` | 3 | 450.617 ms |
| terrain | `<default>` | 1 | 3593.874 ms |
| shadow | `<default>` | 5 | 202.282 ms |
| refract | `<default>` | 2 | 997.737 ms |
| conditionals | `fragment-steps=0:vertex-steps=0` | 24 | 43.394 ms |
| conditionals | `fragment-steps=5:vertex-steps=0` | 9 | 124.901 ms |
| conditionals | `fragment-steps=0:vertex-steps=5` | 23 | 43.956 ms |
| function | `fragment-complexity=low:fragment-steps=5` | 16 | 66.116 ms |
| function | `fragment-complexity=medium:fragment-steps=5` | 10 | 106.698 ms |
| loop | `fragment-loop=false:fragment-steps=5:vertex-steps=5` | 15 | 66.686 ms |
| loop | `fragment-steps=5:fragment-uniform=false:vertex-steps=5` | 16 | 66.449 ms |
| loop | `fragment-steps=5:fragment-uniform=true:vertex-steps=5` | 11 | 96.275 ms |

### Parallel rendering

The V3D's QPUs shade several tiles at once, and the tiles of a render job are independent, so
the model renders them on several host threads (`SBC_V3D_THREADS`; default: the host's cores
minus two, at most 16; the browser build stays on one thread):

- **Tiles:** consecutive supertiles of the render control list are queued, then each worker
  takes the next tile with its own tile buffer, shader thread and instruction cache. A tile
  starts from the tile buffer as it was before the tiles were queued. Serially it would start
  from what the previous tile left, but Mesa either loads each tile or clears it with the
  previous tile's store, so the result is the same.
- **Vertices:** the vertex shader (render job) and the coordinate shader (bin job) of a
  draw run in 128-vertex chunks on all workers. The shader runs 16 vertices at a time, each
  batch on its own, so the outputs are those of one serial run.
- **Thread indices:** shaders that run at the same time get distinct thread indices (TIDX:
  2 × worker for fragment shaders, 2 × worker + 1 for vertex and coordinate shaders). Mesa
  places register spills in a scratch slot per thread index, sized for 4 threads × 8 QPUs.
- **Atomics:** TMU atomics and other read-modify-write operations take a lock, so atomic
  counters stay atomic across workers.

**Check:** the GL scenes above render to byte-identical images with 1 and 16 threads, and in
`--threads multi`. `atlas_pbo` fails in all three for its known reason.

glmark2-es2-drm at 1024×768 (5 s per scene, from the browser demo snapshot, Apple M5 Max with
18 cores):

| Scene | 1 thread | 16 threads |
|---|---|---|
| build | 71 fps | 286 fps |
| texture (linear) | 27 fps | 223 fps |
| shading (phong) | 19 fps | 125 fps |
| bump (high-poly) | 14 fps | 60 fps |
| effect2d (3×3 kernel) | 6 fps | 48 fps |
| desktop (shadow) | 5 fps | 39 fps |
| jellyfish | 5 fps | 41 fps |
| shadow | 11 fps | 76 fps |
| refract | 487 ms/frame | 135 ms/frame |
| terrain | 1140 ms/frame | 433 ms/frame |

**What limits it now:** QPU instructions (interpreted) and texture fetch and filtering, on
every worker. Terrain and refract also bin a lot of geometry, and the binning after the
coordinate shader is still serial.

### QPU fast path

Profiling glmark2 on one render thread (`samply`, November 2026) showed where the time of a
render job went before this change. In `shading:shading=phong`, 69% of the GPU's host time was
the QPU interpreter (52% fragment shaders, 17% vertex and coordinate shaders), 14% binning,
7% rasterization, 5% tile loads and stores, 4% TLB writes and blending, under 1% texturing.
In `jellyfish`, 46% was the TMU (texture fetch and filtering), 31% the QPU interpreter, 10% TLB
writes and blending, 10% rasterization. Within the interpreter, little more than a third was
the lane arithmetic itself; the rest was overhead per instruction:

- the decoded `Inst` (about 50 bytes of fields) was copied out of the instruction cache and
  spilled field by field in the large loop function, on every instruction (21% of interpreter
  time in Phong);
- an add-ALU `nop` (a third of all instructions) was not in the lane-parallel fast path, so it
  ran the general path's per-lane loop, with a `match` on the op and flag computation per lane;
  so did every instruction that pushed or updated flags;
- each operand was copied (64 bytes each) through a mux decode, every result went through the
  general register-write function, and delayed writes were kept in a vector scanned with
  `remove`.

Glmark2's shaders are almost entirely plain ALU work: 73% of the Phong scene's instructions have
no flag updates, conditions, packing, magic-register writes or signals other than uniform loads
and small immediates, and branches and multiply sequences are rare.

So the instruction cache (`Code`) now keeps a pre-decoded form of each instruction next to the
decoded one, made once when the instruction is first fetched (`qpu::Pre`): its operand sources
resolved to a register, accumulator or the small immediate, its destinations resolved to a plain
register or accumulator write where possible, which signals it has, and whether the fast path
runs it. `Thread::exec_fast` runs instructions whose add and mul ops are among the lane-parallel
ones (float and integer arithmetic, conversions, SFU ops, moves, VPM loads and stores, the
no-ops, and `fcmp`), including flag pushes and updates (computed with one loop per op over the
16 lanes), conditions, packing and every signal except rotation; it reads operands in place,
writes plain registers directly, and uses the general path's code for magic registers and
signals, in the same order. Everything else (branches, `multop`/`umul24`, `setmsf`, the
lane-dependent ops such as `fdx`, rotates) stays on the general path. Delayed writes (the C
coefficient of `ldvary`, SFU results through the magic registers) all have a latency of one
instruction, so they are now a list for "the end of this instruction" and one for "the end of
the next".

This is portable Rust: the WebAssembly build runs the same code. `SBC_V3D_QPU_FAST=0` sends every
instruction to the general path. A unit test (`fast_path_matches_general_path`) runs random
instruction words that the fast path takes on random register contents (denormals, NaNs,
infinities, signed zeros, integers), through both paths, and compares registers, flags, VPM,
uniform pointers, TMU and TLB accesses; the two can only differ in the sign or payload of a NaN
(the compiler may commute a float addition differently in the two loops).

**Check:** the GL scenes give byte-identical images to the interpreter before the change, on 1
and 16 threads, and so do the scenes under the Ubuntu snap's Mesa (`tests/gpu/run-snap-mesa.sh`).
`atlas_pbo` fails as before.

glmark2-es2-drm at 1024×768 from the browser demo snapshot, one render thread
(`SBC_V3D_THREADS=1`), Apple M5 Max; host time per render job and glmark2's frame rate
(guest time), before and after (median of runs alternated between the two builds):

| Scene | render job, before | after | change | frame time, before | after |
|---|---|---|---|---|---|
| build | 13.7 ms | 11.6 ms | −15% | 13.7 ms | 11.6 ms |
| texture (linear) | 26.0 ms | 22.5 ms | −13% | 26.0 ms | 22.6 ms |
| shading (phong) | 52.9 ms | 36.4 ms | −31% | 53.1 ms | 36.6 ms |
| effect2d (3×3 kernel) | 61.5 ms | 53.2 ms | −13% | 61.6 ms | 53.3 ms |
| jellyfish | 216.0 ms | 188.1 ms | −13% | 216.3 ms | 188.6 ms |
| terrain | 422.0 ms | 373.1 ms | −12% | 1112.9 ms | 1017.5 ms |
| conditionals (`fragment-steps=5:vertex-steps=0`) | 59.8 ms | 36.4 ms | −39% | 60.0 ms | 36.5 ms |
| loop (`fragment-steps=5:fragment-uniform=true:vertex-steps=5`) | 59.5 ms | 36.1 ms | −39% | 59.7 ms | 36.2 ms |
| desktop (shadow) | 103.5 ms | 95.3 ms | −8% | 234.3 ms | 215.3 ms |
| refract | 255.5 ms | 212.0 ms | −17% | 477.8 ms | 458.8 ms |

(Terrain, desktop and refract render more than one job per frame; their bin jobs fell by about
as much as their render jobs, since the coordinate shaders run on the same fast path.)

The full benchmark at 1920×1080 (`scripts/gpu-glmark2.txt`, default threads: 16 on this host)
scores **117** with the fast path, from 2 fps (terrain) to 258 fps (build).

The QPU part of a Phong frame fell from about 43 ms to 23 ms (fragment shaders 33 to 18 ms,
vertex and coordinate shaders 10 to 6 ms); in jellyfish the fragment shaders fell from 68 to
44 ms per frame while texturing stayed at about 100 ms.

**Where the time goes now** (Phong, one thread): QPU fragment shaders 41%, binning and vertex
setup outside the shaders 20% (allocation per batch of 16 vertices and per vertex output, and
the clipping arithmetic), vertex and coordinate shaders 13%, rasterization 11%, tile loads and
stores 8%, TLB writes and blending 5%. Jellyfish: TMU 51%, fragment shaders 22%, TLB writes and
blending 13%, rasterization 11%. Within the fast path, about half of the time is now the lane
arithmetic; the rest is dispatch (the op `match`, operand and destination selection, signal
handling, the per-instruction bookkeeping of thread switches, branches and delayed writes).
A native code generator (AArch64, with each 16-lane register as four NEON q-registers) could
remove most of that and keep values in registers across instructions: it would roughly halve
the QPU time again in ALU-bound scenes (perhaps 20–25% of a Phong frame), much less in
texture-bound ones, where the TMU is the next target.

### Job capture and replay

`SBC_V3D_CAPTURE=FILE` writes the GPU jobs to a file as they start: each job's registers and
everything the GPU's MMU maps at that moment (each distinct 4 KiB page once).
`SBC_V3D_CAPTURE_SKIP=N` leaves out the first N jobs and `SBC_V3D_CAPTURE_JOBS=M` keeps M
(default 64). `v3d-replay` runs the captured jobs again on the host, each on the memory it
started from, and prints the host time and CPU time per job kind and a hash of the memory every
job left:

```sh
SBC_V3D_CAPTURE=out/phong.cap SBC_V3D_CAPTURE_SKIP=60 SBC_V3D_CAPTURE_JOBS=12 \
  sbc-emu run --sd cache/os/raspios-gpu-demo.img --restore web/assets/gpu-demo.snap --hdmi-mode 1024x768 \
  --script SCRIPT      # types glmark2-es2-drm --run-forever -b shading:shading=phong on the serial console
cargo run --release -p v3d --example v3d-replay -- out/phong.cap 5 [-v]
```

The hash makes it a check as well: two builds, `SBC_V3D_JIT=0` and 1, or 1 and 16 threads that
render the same give the same hash. The CPU time is the measure to use on a shared host: under
load the wall-clock time of a job varies by a factor of two, its CPU time by a few percent.
Captures of 12 jobs (6 frames) of the scenes below are 15–60 MB.

**Where the time went** (November 2026, before the changes below): one render thread, the share
of each job's host time (`samply` on the replay; "QPU" is the fast-path interpreter, TMU the
texture unit, "tiles" tile buffer loads, stores and clears, "other" mostly per-draw setup):

| Scene | QPU FS | QPU VS/CS | TMU | binning | raster + depth | TLB / blend | tiles | other |
|---|---|---|---|---|---|---|---|---|
| build | 9% | 18% | 0% | 24% | 25% | 8% | 14% | 1% |
| texture (linear) | 17% | 0% | 59% | 0% | 10% | 8% | 6% | 0% |
| shading (phong) | 45% | 14% | 0% | 16% | 14% | 7% | 4% | 1% |
| bump (high-poly) | 22% | 21% | 0% | 33% | 15% | 5% | 3% | 1% |
| effect2d (3×3) | 28% | 0% | 60% | 0% | 5% | 6% | 1% | 0% |
| desktop (shadow) | 14% | 0% | 56% | 0% | 11% | 12% | 8% | 0% |
| jellyfish | 23% | 0% | 52% | 1% | 11% | 12% | 1% | 0% |
| shadow | 13% | 6% | 8% | 10% | 10% | 5% | 47% | 1% |
| conditionals (FS 5 steps) | 60% | 2% | 0% | 3% | 17% | 12% | 5% | 0% |
| loop (FS uniform) | 59% | 3% | 0% | 3% | 17% | 13% | 5% | 0% |
| refract | 13% | 9% | 13% | 16% | 12% | 4% | 27% | 6% |
| terrain | 17% | 4% | 67% | 7% | 1% | 1% | 2% | 1% |

With 16 threads the bin jobs, which run on one thread, weigh more: in bump (high-poly), terrain,
refract and shadow they take as long as the render jobs or longer.

### Texturing fast path

Nearly every texture glmark2 and the desktop sample is the same kind: 2D, RGBA8, UIF tiling,
filtered to 16-bit results. `tmu::rgba8_2d` runs those lookups (any number of mip levels; no
offsets, depth compare, gather, sRGB or array layers) with the general path's arithmetic in the
same order, with what is the same for every lane worked out once per request, texels read as
words through the translation cache and their channels from a table. The half conversions
(`qpu::f16_to_f32`, `f32_to_f16`) are now branch-light (after F. Giesen) and checked against
the old ones on every half and every single. Texture-bound jobs take 25–33% less CPU time
(texture, effect2d, desktop, jellyfish, terrain: the "before" and "JIT off" columns below),
with the same memory hashes.

### QPU shader JIT

`v3d/src/jit.rs` turns runs of QPU instructions into code through the shared `simd-jit` crate
(16-lane vectors and lane masks; AArch64 NEON natively, WebAssembly SIMD in the browser), which
the Raspberry Pi 3's VideoCore IV uses too. The lowering follows `Thread::alu` instruction by
instruction: operands read first, uniform signals, the add and then the mul ALU's writes (with
conditions and 16-bit packing), flag pushes and updates, result signals, and the one-instruction
delay of SFU results (to r4) and of `ldvary`'s C coefficient (to r5).

**Hosts.** The JIT runs on 64-bit ARM hosts (macOS, Linux) and in the browser build. On x86-64
hosts there is no JIT (`simd_jit::available()` is false) and the QPU runs on the interpreter;
the texturing fast path, the half conversions and the other changes in this section apply there
too. On an Intel i9-12900F the replays' render jobs (one thread) took 29–35% less time with them
in texture-bound scenes (effect2d, texture, desktop) and 5% less in phong, with the same memory
hashes. Every other timing in this section is from Apple silicon (M5 Max).

- **State.** The block works on the thread's registers as one array (rf0..63, r0..r5, the
  MULTOP carry: `qpu::Regs`) and on flags A and B. Uniforms the block reads (`ldunif`,
  `ldunifrf`, `wrtmuc`, TLBU/TMUAU writes) are fetched before it runs, as are its varyings
  (`Env::ldvary` reads only the lanes' positions and its own count), the TMU results its
  `ldtmu`s take (queued by requests made before the block) and the fragment coordinates.
- **Writes outside the QPU** (TMU, TLB, VPM, other magic registers) are block outputs, replayed
  in order after the block through the interpreter's own `write_reg`, with the uniform pointer
  where it would have been.
- **Block ends.** A block may have one thread switch and then ends at its second delay slot
  (where the program can end); a branch ends it with its three delay slots, decided after the
  block on flag A as it was at the branch (uniform-stream reloads included). A block ends before
  an `ldtmu` whose request it made itself, `ldvpm` (a per-lane VPM address), `ldtlb`,
  `ldunifa`, `setmsf`, rotation by r5, writes to UNIFA or the barrier, and the 16-bit-pair
  operations. A block starts only where nothing is pending (branch or thread-end delay slots,
  delayed writes).
- Blocks are compiled once per run of instruction words (a cache shared by all render workers
  and jobs, looked up under a read lock so the workers do not wait for each other) and found
  per worker through the instruction cache. Half conversions are made of
  integer operations and one float addition, so they need no per-lane helper call.

`SBC_V3D_JIT=0` turns it off; `SBC_V3D_JIT_STATS=1` counts block runs by what ended them (shown
by `v3d-replay`). Over 90% of the QPU instructions of nearly all scenes run in blocks, 5 to 25
instructions a block.

**Checks:** `cargo test -p v3d` runs 20,000 random blocks (random instruction words the lowering
takes, a third ending with a branch and its delay slots, many with a thread switch) on random
registers, flags, VPM and TMU queues, through the interpreter, through the block's IR (`eval`)
and through its native code, and compares registers, flags, uniform pointer, TMU, VPM, delayed
writes, thread-switch and branch state, and every TMU and TLB access in order. It also runs
3,000 random whole programs (`jit_check::check_programs`: 4–63 instructions, 12% of them
branches of every kind, with and without uniform reloads, so loops; random multisample flags
and TMU queue depths) with and without the JIT, in up to four runs each with random instruction
budgets, and compares the same after every run: blocks are entered at branch targets and after
other blocks, programs are cut off and resumed in the middle, and they stop on barriers and
faults. `tmu::tests` compares the RGBA8 fast path with the general path on random textures,
samplers and coordinates (huge, NaN and infinite ones too).
`node tools/wasm-v3d-jit-check.mjs` runs the blocks and a quarter as many programs in the
browser build (and the crate's own random blocks; there, as WebAssembly leaves the payload of a
NaN made by float arithmetic to the host, any NaN equals any NaN). The replays of all twelve captures give the same memory hashes with the JIT on
and off, and as before these changes. The GL and Vulkan scenes (`tests/gpu/gltest.c`,
`vktest.c`) give byte-identical images with the JIT on and off and on 1 and 16 threads, and so
do the scenes under the Ubuntu snap's Mesa 25.2 (`tests/gpu/run-snap-mesa.sh`); `atlas_pbo`
fails in both as before, everything else passes. `kmscube` runs at 60 fps. (These runs typed the
test sources into the guest over the serial console instead of fetching them from
`tools/gpu_server.py`; the comparison runs in the guest either way.)

**Results.** Host time of 6 frames' bin and render jobs in the replays (one thread: CPU time; 16
threads: wall-clock time; Apple M5 Max, load average 8–15 from other work), before these changes
(origin/main), and with them, the JIT off and on:

| Scene | 1 thread: before | JIT off | JIT on | 16 threads: before | JIT off | JIT on |
|---|---|---|---|---|---|---|
| build | 127 ms | 118 ms | 105 ms (-17%) | 40 ms | 37 ms | 33 ms (-15%) |
| texture (linear) | 237 ms | 177 ms | 170 ms (-28%) | 28 ms | 22 ms | 21 ms (-26%) |
| shading (phong) | 337 ms | 302 ms | 204 ms (-39%) | 79 ms | 68 ms | 63 ms (-20%) |
| bump (high-poly) | 545 ms | 483 ms | 385 ms (-29%) | 200 ms | 180 ms | 176 ms (-12%) |
| effect2d (3×3) | 1136 ms | 780 ms | 642 ms (-43%) | 115 ms | 79 ms | 73 ms (-37%) |
| desktop (shadow) | 532 ms | 384 ms | 369 ms (-31%) | 55 ms | 41 ms | 40 ms (-27%) |
| jellyfish | 1337 ms | 981 ms | 819 ms (-39%) | 156 ms | 121 ms | 108 ms (-31%) |
| shadow | 282 ms | 277 ms | 262 ms (-7%) | 48 ms | 45 ms | 44 ms (-8%) |
| conditionals (FS 5 steps) | 269 ms | 258 ms | 151 ms (-44%) | 38 ms | 38 ms | 30 ms (-21%) |
| loop (FS uniform) | 273 ms | 272 ms | 187 ms (-32%) | 38 ms | 38 ms | 32 ms (-14%) |
| refract | 948 ms | 851 ms | 747 ms (-21%) | 211 ms | 193 ms | 186 ms (-11%) |
| terrain | 1185 ms | 804 ms | 676 ms (-43%) | 146 ms | 114 ms | 103 ms (-30%) |

On 16 threads the bin jobs, which run on one thread, are a large part of bump, refract, shadow
and terrain, so the gain there is smaller.

glmark2-es2-drm 2023.01 at 1920×1080 (`scripts/gpu-glmark2.txt` on the Raspberry Pi OS image),
the same build with `SBC_V3D_JIT=0` and 1, guest-time frame rates as above. One render thread
(`SBC_V3D_THREADS=1`) and 16; a job's done interrupt is held back by at most 250 ms of its host
time, so frame times near 250 ms on one thread are that cap, not the GPU's speed. The 1-thread
runs were made with the build before the block-cache lookup (`jit::block_for` lowered each block
again for each job; on one thread that costs little); load average 8–20 from other work:

| Scene | Options | 1 thread, JIT off | 1 thread, JIT on | 16 threads, JIT off | 16 threads, JIT on |
|---|---|---|---|---|---|
| build | `use-vbo=false` | 57 fps | 56 fps | 246 fps | 274 fps |
| build | `use-vbo=true` | 57 fps | 53 fps | 236 fps | 276 fps |
| texture | `texture-filter=nearest` | 29 fps | 29 fps | 195 fps | 218 fps |
| texture | `texture-filter=linear` | 23 fps | 23 fps | 166 fps | 186 fps |
| texture | `texture-filter=mipmap` | 21 fps | 21 fps | 135 fps | 175 fps |
| shading | `shading=gouraud` | 38 fps | 41 fps | 162 fps | 183 fps |
| shading | `shading=blinn-phong-inf` | 26 fps | 31 fps | 131 fps | 165 fps |
| shading | `shading=phong` | 18 fps | 27 fps | 98 fps | 152 fps |
| shading | `shading=cel` | 17 fps | 27 fps | 94 fps | 154 fps |
| bump | `bump-render=high-poly` | 16 fps | 20 fps | 48 fps | 65 fps |
| bump | `bump-render=normals` | 32 fps | 38 fps | 153 fps | 249 fps |
| bump | `bump-render=height` | 22 fps | 27 fps | 145 fps | 189 fps |
| effect2d | `kernel=0,1,0;1,-4,1;0,1,0;` | 244 ms | 244 ms | 28 fps | 38 fps |
| effect2d | `kernel=1,1,1,1,1;1,1,1,1,1;1,1,1,1,1;` | 244 ms | 244 ms | 12 fps | 16 fps |
| pulsar | `light=false:quads=5:texture=false` | 21 fps | 21 fps | 119 fps | 143 fps |
| desktop | `blur-radius=5:effect=blur:passes=1:separable=true:windows=4` | 1185 ms | 1155 ms | 157 ms | 127 ms |
| desktop | `effect=shadow:windows=4` | 399 ms | 391 ms | 20 fps | 25 fps |
| buffer | `columns=200:interleave=false:update-dispersion=0.9:update-fraction=0.5:update-method=map` | 13 fps | 14 fps | 54 fps | 69 fps |
| buffer | `columns=200:interleave=false:update-dispersion=0.9:update-fraction=0.5:update-method=subdata` | 13 fps | 14 fps | 55 fps | 68 fps |
| buffer | `columns=200:interleave=true:update-dispersion=0.9:update-fraction=0.5:update-method=map` | 13 fps | 15 fps | 61 fps | 79 fps |
| ideas | `speed=duration` | 16 fps | 17 fps | 84 fps | 108 fps |
| jellyfish | `<default>` | 241 ms | 236 ms | 26 fps | 36 fps |
| terrain | `<default>` | 1466 ms | 1385 ms | 902 ms | 666 ms |
| shadow | `<default>` | 175 ms | 166 ms | 39 fps | 51 fps |
| refract | `<default>` | 616 ms | 600 ms | 256 ms | 233 ms |
| conditionals | `fragment-steps=0:vertex-steps=0` | 29 fps | 33 fps | 146 fps | 196 fps |
| conditionals | `fragment-steps=5:vertex-steps=0` | 15 fps | 28 fps | 100 fps | 184 fps |
| conditionals | `fragment-steps=0:vertex-steps=5` | 29 fps | 33 fps | 147 fps | 200 fps |
| function | `fragment-complexity=low:fragment-steps=5` | 22 fps | 30 fps | 125 fps | 193 fps |
| function | `fragment-complexity=medium:fragment-steps=5` | 15 fps | 22 fps | 93 fps | 168 fps |
| loop | `fragment-loop=false:fragment-steps=5:vertex-steps=5` | 22 fps | 29 fps | 120 fps | 192 fps |
| loop | `fragment-steps=5:fragment-uniform=false:vertex-steps=5` | 22 fps | 31 fps | 123 fps | 193 fps |
| loop | `fragment-steps=5:fragment-uniform=true:vertex-steps=5` | 15 fps | 22 fps | 93 fps | 159 fps |
| **Score** |  | **18** | **21** | **98** | **132** |

Not all of the 16-thread gain from 98 to 132 is the JIT's: the host's load (from other work)
differed between the runs. Two more runs of the same build, the JIT-off one on a quieter host
than the JIT-on one, scored 123 (off) and 133 (on). The JIT itself is worth somewhere between
those two pairs, 123 → 133 and 98 → 132; scenes that are mostly
shader code gain clearly in both (phong 131 → 158 fps, cel 124 → 161, conditionals with 5
fragment steps 135 → 189, function medium 138 → 178).

In the browser build (`tools/wasm-gpu-bench.mjs`, Node 26, 1024×768, one thread, `SBC_V3D_JIT=0`
and 1): kmscube 45 / 44 fps (vsync-bound), the horse (build) 39 / 44 fps, Phong 15 / 24 fps,
jellyfish 3.8 / 4.3 fps.

**Where the time goes now** (one render thread; "QPU code" is the blocks' code, "block setup"
fetching their uniforms, varyings and TMU results and replaying their writes):

| Scene | QPU code | block setup | QPU interpreter | TMU | binning | raster + depth | TLB / blend | tiles | other |
|---|---|---|---|---|---|---|---|---|---|
| build | 3% | 5% | 4% | 0% | 25% | 28% | 12% | 22% | 2% |
| texture (linear) | 7% | 6% | 1% | 49% | 0% | 15% | 12% | 10% | 0% |
| shading (phong) | 24% | 10% | 4% | 0% | 21% | 23% | 11% | 7% | 2% |
| bump (high-poly) | 14% | 8% | 4% | 0% | 38% | 24% | 6% | 4% | 2% |
| effect2d (3×3) | 9% | 10% | 1% | 58% | 0% | 10% | 9% | 2% | 0% |
| desktop (shadow) | 4% | 6% | 1% | 43% | 0% | 17% | 17% | 11% | 0% |
| jellyfish | 6% | 9% | 2% | 42% | 1% | 18% | 20% | 2% | 0% |
| shadow | 3% | 4% | 2% | 9% | 8% | 13% | 5% | 55% | 0% |
| conditionals (FS 5 steps) | 17% | 6% | 3% | 0% | 5% | 33% | 23% | 12% | 1% |
| loop (FS uniform) | 10% | 30% | 4% | 0% | 4% | 25% | 18% | 8% | 0% |
| refract | 4% | 4% | 2% | 11% | 17% | 14% | 4% | 34% | 9% |
| terrain | 8% | 5% | 1% | 66% | 11% | 2% | 2% | 3% | 1% |
Rasterization, binning and tile stores are now the largest parts in the ALU-bound scenes; the
TMU in the texture-bound ones (its general path for depth textures in shadow and refract).
Vertex shaders' VPM loads (`ldvpm`, a per-lane row address) end blocks.

## In the browser

`web/gpu.html` runs the 3D demos in the WebAssembly build: it restores a snapshot of Raspberry
Pi OS with Mesa, logged in on the HDMI console with every demo already run once (so the program
files, Mesa and the shader cache are in the guest's page cache), and types each demo's command
on the USB keyboard. The V3D model is the same Rust code as natively; in WebAssembly the job
timing uses `performance.now()` through the `sbc_host_now_ms` import.

```sh
cp -c cache/os/raspios-gpu.img cache/os/raspios-gpu-demo.img   # frozen: the snapshot refers to it
                                                                # (-c clones on macOS; on Linux: cp --reflink=auto)
sbc-emu run --sd cache/os/raspios-gpu-demo.img --hdmi-mode 1024x768 --script scripts/gpu-demo-snapshot.txt
ln -s ../../cache/os/raspios-gpu-demo.img web/assets/raspios-gpu.img
tools/wasm-build.sh && tools/serve.py     # http://127.0.0.1:8791/gpu.html  (?demo=cube starts one at once)
```

The demos never read the SD card once the snapshot is restored: the programs, Mesa and the shader
cache are all in the guest's memory. So the public site serves the snapshot alone, and the page
gives the guest a card that reads as zeros (other commands may fail; the page says so).

The snapshot script keeps it small: it stops services the demos do not need, empties the page
cache, runs each demo once (and reads whole the two files only the HDMI console's path needs),
then writes the free memory with zeros, which the snapshot skips. That leaves about 300 MB of the
guest's 1 GiB, which `tools/snap-zstd.sh` recompresses with zstd to 63 MB (deflate at its best:
82 MB; xz: 55 MB, but four times slower to unpack); the browser build restores it in about a
second. Before this the snapshot held everything since first boot: 454 MB, 120 MB compressed.

It is too big for the repository and is made from an 8 GiB image CI cannot build, so it is a
release asset (`web-gpu-demo-1`), pinned by checksum in `tools/site-build.sh`. The site build
first runs `kmscube` on it with the new build (`SBC_SNAP=… SBC_SD=/nonexistent node
tools/wasm-gpu-bench.mjs 3 cube`), so a build that can no longer restore it fails before it is
published, and serves it in parts under GitHub Pages' 100 MB file limit, listed in
`gpu-demo.snap.json`. To update it: make a new snapshot as above, `tools/snap-zstd.sh` it, check
it without the card (the bench must report 0 MB read with every demo; with the card and
`SBC_DISKLOG=1` it lists the sectors read, which `debugfs`'s `icheck` and `ncheck` turn into
file names), upload it to a new release and change the URL and checksum.

`--hdmi-mode WxH` plugs in a monitor whose preferred mode is 1920×1080, 1280×720, 1024×768,
800×600 or 640×480; the console, `kmscube` and `glmark2` use it. The demos use 1024×768: at
800×600 `glmark2-es2-drm` fails to set up its canvas. Snapshots keep the monitor's EDID, so a
restored guest that re-probes the connector keeps its mode.

`tools/wasm-gpu-bench.mjs` runs the same snapshot in Node (V8, as in Chrome), types each demo and
reports its frame rate; `tools/browser-check.mjs URL PREFIX SECS...` drives headless Chrome over
the DevTools protocol and saves screenshots. At 1024×768 (Node 26, M5, one thread):

| Demo | WebAssembly | native |
|---|---|---|
| `kmscube` | 43 fps | 60 fps (vsync) |
| `glmark2` build (horse) | 36 fps | 56–65 fps |
| `shading:shading=phong` | 11 fps | 18 fps |
| `jellyfish` | 2.5 fps | 4–6 fps |
| `desktop:effect=shadow` | 4 fps | 4–5 fps |

The QPU interpreter resolves each ALU operation's operand unpacking once per instruction and
then runs a plain loop over the 16 lanes, with branch-free denormal flushing, so the compiler
vectorises it (NEON natively, SIMD128 in the WebAssembly build). That cut the
render time of a Phong frame from 81 ms to 56 ms natively and raised the browser's Phong rate
from 4.4 to 7.1 fps (at 1080p). The glmark2 table above was measured before that change.
Texture-heavy scenes (jellyfish, refract, terrain) spend their time in texture fetch and
filtering instead.

## Debugging aids

- `SBC_V3D_LOG=1`: one line per bin job, the first vertex shader output of each draw, the first
  tile buffer writes and stores.
- `SBC_V3D_TRACE=N`: trace the next N QPU instructions (decoded op, flags, lane-0 register
  changes); compare with Mesa's own disassembly from `V3D_DEBUG=qpu,vir` in the guest
  (`scripts/gpu-shaders.txt`).
- `SBC_V3D_DRAWS=1`: one line per distinct draw state (render-target types, blend factors and
  equations, depth and stencil, early Z, fragment shader address) and per distinct tile store
  format: what an application asks of the GPU, without tracing every draw.
- `SBC_GPU_TIME=X`: scale the guest time GPU jobs take (default 1: their host time; 0: instant).
- `SBC_V3D_QPU_FAST=0`: run every QPU instruction on the interpreter's general path instead of
  the pre-decoded fast path (see [QPU fast path](#qpu-fast-path)); the images are the same.
- `SBC_V3D_JIT=0`: no QPU shader JIT (see [QPU shader JIT](#qpu-shader-jit)); the images are
  the same. `SBC_V3D_JIT_STATS=1`: block runs counted by what ended each block.
- `SBC_V3D_CAPTURE=FILE` (with `SBC_V3D_CAPTURE_SKIP`, `SBC_V3D_CAPTURE_JOBS`): write the GPU
  jobs for `v3d-replay` ([Job capture and replay](#job-capture-and-replay)).
- `SBC_V3D_THREADS=N`: host threads for rendering (1: everything on one thread, as before
  [parallel rendering](#parallel-rendering); useful to tell a threading problem from another).
