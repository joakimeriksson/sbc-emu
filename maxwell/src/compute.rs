//! The compute class (B1C0): a launch reads its descriptor (QMD) from memory and runs the shader
//! for every workgroup.
use crate::common_host;
use crate::inline::Inline;
use crate::pipe::{self, Common, Pipe, Work};
use crate::threed::Cbuf;
use crate::Memory;
use maxwell_shader::{Exit, Host, Lanes, Program, SurfOp, TexOp};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

pub struct Compute {
    regs: Vec<u32>,
    inline: Inline,
    pub launches: u64,
    /// Volta-and-later descriptors (QMD v3, Tegra234's C7C0) and SM70 programs
    pub sm70: bool,
    /// the last launch's program address, grid and workgroup size (for fault reports)
    pub last: (u64, [u32; 3], [u32; 3]),
}

impl Default for Compute {
    fn default() -> Self {
        Self { regs: vec![0; 0x1000], inline: Inline::default(), launches: 0, sm70: false, last: (0, [0; 3], [0; 3]) }
    }
}

/// The program offset of the last memory instruction a shader ran, for fault reports.
pub fn last_memory_pc() -> u32 {
    maxwell_shader::exec::LAST_MEMORY_PC.load(Ordering::Relaxed)
}

/// What a launch descriptor says.
#[derive(Debug, PartialEq)]
struct Launch {
    entry: u32,
    /// SM70: the program's own address (`entry` is then 0)
    program: Option<u64>,
    /// SM70: a texture's sampler has its number
    linked: bool,
    /// workgroups and threads in each
    groups: [u32; 3],
    threads: [u32; 3],
    shared: usize,
    local: usize,
    cbufs: [Cbuf; 18],
    /// semaphores released at the end: (address, payload, one word)
    releases: Vec<(u64, u32, bool)>,
}

impl Launch {
    fn decode(w: &[u32; 64]) -> Self {
        let mut cbufs = [Cbuf::default(); 18];
        for (k, c) in cbufs.iter_mut().enumerate().take(8).filter(|(k, _)| w[20] >> k & 1 != 0) {
            let (lo, hi) = (w[29 + 2 * k], w[30 + 2 * k]);
            *c = Cbuf { address: ((hi & 0xff) as u64) << 32 | lo as u64, size: hi >> 15 };
        }
        let releases = (0..2)
            .filter(|k| w[6] >> (10 + k) & 1 != 0)
            .map(|k| {
                let r = 23 + 3 * k;
                (((w[r + 1] & 0xff) as u64) << 32 | w[r] as u64, w[r + 2], w[r + 1] >> 31 != 0)
            })
            .collect();
        Self {
            entry: w[8],
            program: None,
            linked: false,
            groups: [w[12], w[13] & 0xffff, w[13] >> 16],
            threads: [w[18] >> 16, w[19] & 0xffff, w[19] >> 16],
            shared: (w[17] & 0x3_ffff) as usize,
            local: ((w[45] & 0xff_ffff) + (w[46] & 0xff_ffff) + (w[47] & 0xff_ffff)) as usize,
            cbufs,
            releases,
        }
    }
}

/// Lanes that run in lockstep: a warp, as CUDA's kernels assume (shuffles, votes, lane ids and
/// warp-synchronous code see all 32 threads at once).
const W: usize = 32;

impl Launch {
    /// A QMD v3 (Ampere's C7C0), as NVIDIA's clc7c0qmd.h lays it out.
    fn decode_v3(w: &[u32; 64]) -> Self {
        let mut cbufs = [Cbuf::default(); 18];
        for (k, c) in cbufs.iter_mut().enumerate().take(8).filter(|(k, _)| w[20] >> k & 1 != 0) {
            let (lo, hi) = (w[32 + 2 * k], w[33 + 2 * k]);
            *c = Cbuf { address: ((hi & 0x1_ffff) as u64) << 32 | lo as u64, size: (hi >> 19) << 4 };
        }
        // (address, payload, one word): release 0 at word 24, release 1 at word 28
        let releases = [24, 28]
            .into_iter()
            .filter(|&r| w[r + 1] >> 23 & 1 != 0)
            .map(|r| (((w[r + 1] & 0xff) as u64) << 32 | w[r] as u64, w[r + 2], w[r + 1] >> 30 == 1))
            .collect();
        Self {
            entry: 0,
            program: Some(((w[49] & 0x1_ffff) as u64) << 32 | w[48] as u64),
            linked: w[11] >> 30 & 1 != 0,
            groups: [w[12], w[13] & 0xffff, w[14] & 0xffff],
            threads: [w[18] >> 16, w[19] & 0xffff, w[19] >> 16],
            shared: (w[17] & 0x3_ffff) as usize,
            local: ((w[23] & 0xff_ffff) + (w[50] & 0xff_ffff)) as usize,
            cbufs,
            releases,
        }
    }
}

/// The largest workgroup (threads), the most local memory of one, and the most instructions (of
/// sixteen threads each) for sixteen threads and in a launch: programs that do not end are stopped.
const MAX_THREADS: u64 = 4096;
const MAX_LOCAL: usize = 1 << 28;
const FUEL: u64 = 400_000_000;
const LAUNCH_FUEL: u64 = 20_000_000_000;

struct Group<'a, 'm, const N: usize> {
    common: &'a mut Common<'m>,
    shared: &'a mut [u8],
    group: [u32; 3],
    /// each lane's thread
    local: [[u32; N]; 3],
    /// where generic addresses reach shared and local memory (`Windows`)
    windows: Windows,
    /// BAR.RED's reduction: (the one being made, the last barrier's)
    barrier: &'a mut (Option<(u8, u32)>, u32),
}

/// The generic address space's shared and local windows (SM70's LD, ST and ATOM): the launch's
/// SET_SHADER_SHARED_MEMORY_WINDOW and SET_SHADER_LOCAL_MEMORY_WINDOW, 16 MiB each (CUDA's
/// `cvta.shared` and `cvta.local` add these bases). A base of 0 is no window.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Windows {
    pub shared: u64,
    pub local: u64,
}

impl Windows {
    const SIZE: u64 = 1 << 24;

    pub fn resolve(&self, addr: u64) -> maxwell_shader::Window {
        let within = |base: u64| (base != 0 && addr.wrapping_sub(base) < Self::SIZE).then(|| (addr - base) as u32);
        if let Some(o) = within(self.shared) {
            maxwell_shader::Window::Shared(o)
        } else if let Some(o) = within(self.local) {
            maxwell_shader::Window::Local(o)
        } else {
            maxwell_shader::Window::Global
        }
    }
}

/// SBC_TRACE_PC=offset[,reg...][;offset[,reg...]...]: print the lanes' predicates and those
/// registers each time a compute shader reaches one of those program offsets (the first 4000
/// times). SBC_TRACE_PROGRAM=address limits it to one program. Run with SBC_SHADER_JIT=0: native
/// blocks do not pass through the trace.
type TraceConfig = (Vec<(u32, Vec<usize>)>, Option<u64>);
fn trace_config() -> &'static Option<TraceConfig> {
    static C: std::sync::OnceLock<Option<TraceConfig>> = std::sync::OnceLock::new();
    C.get_or_init(|| {
        let v = std::env::var("SBC_TRACE_PC").ok()?;
        let points = v
            .split(';')
            .filter_map(|e| {
                let mut it = e.split(',');
                let pc = u32::from_str_radix(it.next()?.trim().trim_start_matches("0x"), 16).ok()?;
                Some((pc, it.filter_map(|r| r.trim().parse().ok()).collect()))
            })
            .collect();
        let program = std::env::var("SBC_TRACE_PROGRAM").ok().and_then(|p| u64::from_str_radix(p.trim_start_matches("0x"), 16).ok());
        Some((points, program))
    })
}

/// The workers the last launch had (for SBC_TRACE_LAUNCHES).
static LAST_WORKERS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// The program of the launch running (for tracing).
static TRACE_PROGRAM: AtomicU64 = AtomicU64::new(0);

impl<const N: usize> Host<N> for Group<'_, '_, N> {
    common_host!(N);

    fn trace(&mut self, addr: u32, inst: &maxwell_shader::isa::Inst, lanes: &Lanes<N>) {
        static HITS: AtomicU64 = AtomicU64::new(0);
        let Some((points, program)) = trace_config() else { return };
        let Some((_, regs)) = points.iter().find(|p| p.0 == addr) else { return };
        if program.is_some_and(|p| p != TRACE_PROGRAM.load(Ordering::Relaxed)) || HITS.fetch_add(1, Ordering::Relaxed) >= 4000 {
            return;
        }
        static CB_DONE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
        // SBC_TRACE_CB=[buffer:]start,end[;...] (hex): constant buffer words there, at the first hit
        if let Ok(v) = std::env::var("SBC_TRACE_CB") {
            if !CB_DONE.swap(true, Ordering::Relaxed) {
                for range in v.split(';') {
                    let (cb, range) = range.split_once(':').unwrap_or(("0", range));
                    let cb = cb.trim().parse().unwrap_or(0);
                    let mut it = range.split(',').filter_map(|x| u32::from_str_radix(x.trim().trim_start_matches("0x"), 16).ok());
                    if let (Some(a), Some(b)) = (it.next(), it.next()) {
                        for o in (a..b).step_by(16) {
                            let w: Vec<String> = (0..4).map(|k| format!("{:08x}", self.cbuf(cb, o + 4 * k))).collect();
                            eprintln!("[trace] c[{cb:#x}][{o:#x}] {}", w.join(" "));
                        }
                    }
                }
            }
        }
        let preds: Vec<String> = lanes.pred.iter().chain(&lanes.upred).map(|p| format!("{p:08x}")).collect();
        eprintln!("[trace] {addr:#x} group {:?} local0 {:?} active {:08x} {:?} P0-7,UP0-7 {}", self.group, [self.local[0][0], self.local[1][0], self.local[2][0]], lanes.active_mask(), inst.op, preds.join(" "));
        for &r in regs {
            let v: Vec<String> = lanes.gpr[r].iter().map(|x| format!("{x:x}")).collect();
            eprintln!("[trace]   R{r} {}", v.join(" "));
        }
    }

    fn sysval(&mut self, sys: u8) -> [u32; N] {
        match sys {
            0x20 => std::array::from_fn(|l| self.local[0][l] | self.local[1][l] << 16 | self.local[2][l] << 26),
            0x21..=0x23 => self.local[sys as usize - 0x21],
            0x25..=0x27 => [self.group[sys as usize - 0x25]; N],
            _ => [0; N],
        }
    }

    fn shared(&mut self) -> &mut [u8] {
        self.shared
    }

    fn window(&self, addr: u64) -> maxwell_shader::Window {
        self.windows.resolve(addr)
    }

    fn barrier_reduce(&mut self, op: u8, v: u32) {
        let acc = &mut self.barrier.0;
        *acc = Some(match *acc {
            None => (op, v),
            Some((_, a)) => (op, match op {
                0 => a + v,
                1 => a & v,
                _ => a | v,
            }),
        });
    }

    fn barrier_result(&mut self) -> u32 {
        self.barrier.1
    }
}

impl Compute {
    fn r(&self, m: u32) -> u32 {
        self.regs[m as usize / 4]
    }

    fn address(&self, m: u32) -> u64 {
        ((self.r(m) & 0xff) as u64) << 32 | self.r(m + 4) as u64
    }

    /// The generic address windows (Volta and later compute classes: SET_SHADER_SHARED_MEMORY_
    /// WINDOW_A/B at 0x2a0, SET_SHADER_LOCAL_MEMORY_WINDOW_A/B at 0x7b0; CUDA 12.6 also puts them in
    /// c[0x0][0x18] and c[0x0][0x20]).
    pub fn windows(&self) -> Windows {
        if !self.sm70 {
            return Windows::default();
        }
        let at = |m: u32| ((self.r(m) & 0x1_ffff) as u64) << 32 | self.r(m + 4) as u64;
        Windows { shared: at(0x2a0), local: at(0x7b0) }
    }

    /// A method; true if memory may have been written (what is cached is stale).
    pub fn method(&mut self, m: u32, v: u32, pipe: &mut Pipe, mem: &mut dyn Memory, now: u64) -> bool {
        if let Some(r) = self.regs.get_mut(m as usize / 4) {
            *r = v;
        }
        if Inline::owns(m) {
            self.inline.method(m, v, mem);
            return m == 0x1b4;
        }
        match m {
            0x21c | 0x1280 => pipe.invalidate_shaders(),
            0x1698 if v & 1 != 0 => pipe.invalidate_shaders(),
            0x2bc if !self.sm70 => {
                self.launch(pipe, mem, now);
                return true;
            }
            // a semaphore
            0x1b0c => {
                let at = self.address(0x1b00);
                if crate::trace_sem() { eprintln!("[sem] compute report {at:#x} = {:#x} (op {v:#x})", self.r(0x1b08)); }
                if v & 3 == 0 && v >> 28 & 1 != 0 {
                    mem.write(at, &self.r(0x1b08).to_le_bytes());
                } else if v & 1 == 0 {
                    let mut b = [0u8; 16];
                    b[..4].copy_from_slice(&self.r(0x1b08).to_le_bytes());
                    b[8..].copy_from_slice(&now.to_le_bytes());
                    mem.write(at, &b);
                }
                return true;
            }
            _ => {}
        }
        false
    }

    fn launch(&mut self, pipe: &mut Pipe, mem: &mut dyn Memory, now: u64) {
        self.launch_at((self.r(0x2b4) as u64) << 8, pipe, mem, now);
    }

    /// Run the descriptor at `qmd`: B1C0's layout, or QMD v3 with `sm70`.
    pub fn launch_at(&mut self, qmd: u64, pipe: &mut Pipe, mem: &mut dyn Memory, now: u64) {
        let mut raw = [0u8; 256];
        mem.read(qmd, &mut raw);
        let words: [u32; 64] = std::array::from_fn(|k| u32::from_le_bytes(raw[4 * k..4 * k + 4].try_into().unwrap()));
        let launch = if self.sm70 { Launch::decode_v3(&words) } else { Launch::decode(&words) };
        self.launches += 1;
        let base = launch.program.unwrap_or_else(|| self.address(0x1608));
        self.last = (base + launch.entry as u64, launch.groups, launch.threads);
        TRACE_PROGRAM.store(self.last.0, Ordering::Relaxed);
        // SBC_TRACE_LAUNCHES: each launch's program and grid (to find a kernel to trace)
        static LAUNCHES: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        let trace = *LAUNCHES.get_or_init(|| std::env::var_os("SBC_TRACE_LAUNCHES").is_some());
        // (the host clock only when tracing: Instant::now panics in the browser, wasm32 has none)
        let started = trace.then(std::time::Instant::now);
        // An empty grid runs nothing, and its program address may be 0: CUDA launches such
        // descriptors only for their semaphore releases (stream ordering, as for a launch with
        // stream attributes in cuda-samples' simpleAttributes).
        if launch.groups.contains(&0) {
            if trace {
                eprintln!("[launch] {} empty grid {:?}: releases only", self.launches, launch.groups);
            }
        } else if let Some(program) = pipe.program(base, launch.entry, mem) {
            let splits = maxwell_shader::exec::split_barriers();
            self.run(&launch, &program, pipe, mem);
            // lanes of a warp that met at a barrier in different places ran on one part after the
            // other: their results may be wrong (said once for each program)
            if maxwell_shader::exec::split_barriers() != splits {
                pipe.fail(format!("SM70 program {:#x}: lanes of a warp met at a barrier in different places (another BAR or other calls) and went on one part after the other", self.last.0));
            }
            if let Some(started) = started {
                let why = if program.any(|op| matches!(op, maxwell_shader::isa::Op::Atom { .. } | maxwell_shader::isa::Op::AtomGen { .. } | maxwell_shader::isa::Op::Suatom { .. })) { " atomics" } else { "" };
                eprintln!(
                    "[launch] {} program {:#x} groups {:?} threads {:?}: {} workers{why}, {:.1} ms, windows {:x?}",
                    self.launches, self.last.0, launch.groups, launch.threads, LAST_WORKERS.load(Ordering::Relaxed), started.elapsed().as_secs_f64() * 1e3, self.windows()
                );
            }
        } else {
            eprintln!("[maxwell] compute launch skipped: no program at {:#x}", self.last.0);
        }
        for (at, payload, short) in launch.releases {
            if crate::trace_sem() { eprintln!("[sem] qmd release {at:#x} = {payload:#x}"); }
            mem.write(at, &payload.to_le_bytes());
            if !short {
                mem.write(at + 8, &now.to_le_bytes());
            }
        }
    }

    fn run(&mut self, launch: &Launch, program: &Program, pipe: &mut Pipe, mem: &mut dyn Memory) {
        // 32-lane warps, as CUDA's kernels assume; in the browser a kernel that cannot see the warp
        // width (no shuffles, votes, lane ids or lane masks) runs in the shader JIT's 16 lanes
        // Volta-and-later programs name bound textures by constant buffer and word
        let tex_cb = if self.sm70 { u32::MAX } else { self.r(0x2608) };
        let narrow = cfg!(target_arch = "wasm32") && narrow(program);
        let windows = self.windows();
        if narrow {
            run_lanes::<16>(launch, program, pipe, mem, self.address(0x1574), self.address(0x155c), tex_cb, windows);
        } else {
            run_lanes::<W>(launch, program, pipe, mem, self.address(0x1574), self.address(0x155c), tex_cb, windows);
        }
    }
}

/// Whether a program may run in 16 lanes, the shader JIT's, instead of a 32-lane warp: it cannot
/// see the warp's width (no shuffles, votes, lane ids or lane masks, and none of SM70's
/// whole-warp operations: tensor-core MMA and LDSM fragments, REDUX, MATCH), and its threads do
/// not talk through shared memory (warp-synchronous code, `s[t] += s[t + 16]` with no barrier,
/// needs the whole warp to run each step before the next).
fn narrow(program: &Program) -> bool {
    use maxwell_shader::isa::Op;
    !shares_memory(program)
        && !program.any(|op| {
            matches!(op, Op::Shfl { .. } | Op::Vote { .. } | Op::S2R { sys: 0x00 | 0x38..=0x3c, .. } | Op::Mma { .. } | Op::Ldsm { .. } | Op::Redux { .. } | Op::Match { .. })
        })
}

/// Whether a workgroup's threads meet through shared memory or wait for each other at barriers.
fn shares_memory(program: &Program) -> bool {
    use maxwell_shader::isa::Op;
    // (generic accesses may reach shared memory through its window)
    // (LDGSTS writes shared memory and LDSM reads it, as STS and LDS do)
    program.any(|op| {
        matches!(
            op,
            Op::Bar | Op::BarRed { .. } | Op::Lds { .. } | Op::Sts { .. } | Op::AtomS { .. } | Op::CasS { .. } | Op::LdGen { .. } | Op::StGen { .. } | Op::AtomGen { .. } | Op::Ldsm { .. } | Op::Ldgsts { .. }
        )
    })
}

/// Run a launch's workgroups in batches of `N` lanes (a warp: 32), on the GPU worker pool unless
/// the shader uses global atomics.
#[allow(clippy::too_many_arguments)]
fn run_lanes<const N: usize>(launch: &Launch, program: &Program, pipe: &mut Pipe, mem: &mut dyn Memory, local_base: u64, shared_base: u64, tex_cb: u32, windows: Windows) {
    let [tx, ty, tz] = launch.threads.map(|t| t.max(1));
    let threads = tx as u64 * ty as u64 * tz as u64;
    if threads > MAX_THREADS {
        pipe.fail(format!("compute workgroup of {threads} threads"));
        return;
    }
    let batches = (threads as usize).div_ceil(N);
    if launch.local > pipe::MAX_LOCAL || launch.local * batches * N > MAX_LOCAL {
        pipe.fail(format!("compute shader with {} bytes of local memory", launch.local));
        return;
    }
    // the descriptor invalidates the caches
    pipe.invalidate_textures();
    pipe.cbufs_changed = true;
    let work = Work::compute(pipe, launch.cbufs, local_base, shared_base, tex_cb, launch.linked);
    // which thread each lane is
    let thread = |batch: usize, lane: usize| {
        let t = (batch * N + lane) as u32;
        [t % tx, t / tx % ty, t / tx / ty]
    };
    let locals: Vec<[[u32; N]; 3]> = (0..batches).map(|b| std::array::from_fn(|k| std::array::from_fn(|l| thread(b, l)[k]))).collect();
    let [gx, gy, gz] = launch.groups;
    let groups = gx as u64 * gy as u64 * gz as u64;
    let atomics = program.any(|op| matches!(op, maxwell_shader::isa::Op::Atom { .. } | maxwell_shader::isa::Op::AtomGen { .. } | maxwell_shader::isa::Op::Suatom { .. }));
    // Warps of a workgroup that neither waits at barriers nor shares memory do not meet: they
    // are run as work of their own, which spreads a launch of few workgroups over more threads.
    let apart = batches > 1 && !shares_memory(program);
    // (each thread has the local memory of a workgroup's threads)
    let per_thread = (launch.local * batches * N).max(1);
    let units = if apart { groups * batches as u64 } else { groups };
    let workers = if atomics && !mem.split_atomics() { 1 } else { pipe::threads().min(usize::try_from(units).unwrap_or(usize::MAX)).min(MAX_LOCAL / per_thread).max(1) };
    pipe.need_workers(workers);
    LAST_WORKERS.store(workers, Ordering::Relaxed);
    let next = AtomicU64::new(0);
    let left_fuel = AtomicU64::new(LAUNCH_FUEL);
    let failed: Mutex<Option<String>> = Mutex::new(None);
    // run work until there is none left; each thread with its own lanes and shared memory
    let one = |worker: &mut pipe::Worker, mem: &mut dyn Memory| {
        // the warps' registers, kept from earlier launches of as many lanes. A launch starts as
        // with new ones: `start` clears the registers the program uses (it reads no others) and
        // the local memory is cleared here.
        let slot = (N == 32) as usize;
        let mut lanes: Vec<Lanes<N>> = worker.warps[slot].take().and_then(|w| w.downcast::<Vec<Lanes<N>>>().ok()).map_or_else(Vec::new, |w| *w);
        lanes.resize_with(batches, Lanes::new);
        for l in &mut lanes {
            l.set_local_size(launch.local);
            l.clear_local();
        }
        let (_, mut common) = worker.parts(&work, mem);
        let mut shared = vec![0u8; launch.shared];
        let mut left: Vec<bool> = vec![false; batches];
        loop {
            let u = next.fetch_add(1, Ordering::Relaxed);
            if u >= units {
                break;
            }
            // a workgroup, or one warp of it
            let (g, warps) = if apart { (u / batches as u64, (u % batches as u64) as usize..(u % batches as u64) as usize + 1) } else { (u, 0..batches) };
            let (x, y, z) = ((g % gx as u64) as u32, (g / gx as u64 % gy as u64) as u32, (g / gx as u64 / gy as u64) as u32);
            shared.fill(0);
            left.fill(false);
            left[warps.clone()].fill(true);
            // the instructions this work may run come out of the launch's before it starts (at
            // most a worker's share of it, so that work running at once cannot take it all)
            let want = (FUEL * warps.len() as u64).min(LAUNCH_FUEL / workers as u64);
            let start = left_fuel.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |f| Some(f.saturating_sub(want))).map_or(0, |f| f.min(want));
            let mut fuel = start;
            for b in warps {
                let n = (threads as usize - b * N).min(N);
                lanes[b].start(program, (1u64 << n).wrapping_sub(1) as u32, 0);
            }
            // everyone to the next barrier, until all are done
            let mut stop = None;
            let mut barrier = (None, 0);
            while stop.is_none() && left.iter().any(|&l| l) {
                // (a BAR.RED's result is there once every warp has reached the barrier)
                if let Some((_, v)) = barrier.0.take() {
                    barrier.1 = v;
                }
                for b in 0..batches {
                    if !left[b] {
                        continue;
                    }
                    let mut host = Group::<N> { common: &mut common, shared: &mut shared[..], group: [x, y, z], local: locals[b], windows, barrier: &mut barrier };
                    match maxwell_shader::run(program, &mut lanes[b], &mut host, &mut fuel) {
                        Exit::Done => left[b] = false,
                        Exit::Barrier => {}
                        e => {
                            stop = Some(format!("compute shader stopped: {e:?}"));
                            break;
                        }
                    }
                }
            }
            // what it did not use goes back
            left_fuel.fetch_add(fuel, Ordering::Relaxed);
            if let Some(e) = stop {
                failed.lock().unwrap().get_or_insert(e);
                next.store(units, Ordering::Relaxed);
                break;
            }
        }
        worker.warps[slot] = Some(Box::new(lanes));
    };
    #[cfg(not(target_arch = "wasm32"))]
    if workers > 1 {
        let pool = &mut pipe.workers[..workers];
        let split = mem.split(workers, &mut |views| {
            let slots: Vec<Mutex<(&mut pipe::Worker, Box<dyn Memory + Send + '_>)>> = pool.iter_mut().zip(views).map(|(w, v)| Mutex::new((w, v))).collect();
            crate::pool::run(workers, &|k| {
                let (w, v) = &mut *slots[k].lock().unwrap();
                one(w, &mut **v);
            });
        });
        if split {
            if let Some(e) = failed.into_inner().unwrap() {
                pipe.fail(e);
            }
            pipe.invalidate_textures();
            pipe.cbufs_changed = true;
            return;
        }
    }
    one(&mut pipe.workers[0], mem);
    if let Some(e) = failed.into_inner().unwrap() {
        pipe.fail(e);
    }
    pipe.invalidate_textures();
    pipe.cbufs_changed = true;
}

/// A known-answer launch through the whole path: the descriptor and program read from memory,
/// four workgroups that each store a word, and the release semaphore; then `between`, and the
/// same launch again with the same compiled program. The browser build runs it
/// (`sbc_gpu_compute_check`, tests/gpu/orin/wasm-check.sh): a launch must not need anything
/// wasm32 lacks (a host clock, threads), and a shader the JIT compiled must survive the CPU's
/// JIT freeing the page's function table (what `between` does there). Err says what differed.
pub fn check_launch(between: &mut dyn FnMut()) -> Result<(), String> {
    struct Ram(Vec<u8>);
    impl Memory for Ram {
        fn read(&self, a: u64, out: &mut [u8]) {
            for (k, b) in out.iter_mut().enumerate() {
                *b = self.0.get(a as usize + k).copied().unwrap_or(0);
            }
        }
        fn write(&mut self, a: u64, data: &[u8]) {
            for (k, &b) in data.iter().enumerate() {
                if let Some(r) = self.0.get_mut(a as usize + k) {
                    *r = b;
                }
            }
        }
    }
    // Maxwell encodings (an instruction's top 16 bits, guard always, fields: position, length, value)
    let word = |top: u64, fields: &[(u32, u32, u64)]| fields.iter().fold(top << 48 | 7 << 16, |w, &(pos, len, v)| w | (v & ((1 << len) - 1)) << pos);
    let code = [
        word(0xf0c8, &[(0, 8, 0), (20, 8, 0x25)]),                                  // r0 = the workgroup's x
        word(0x3848, &[(0, 8, 3), (8, 8, 0), (20, 19, 2)]),                         // r3 = r0 << 2
        word(0x0100, &[(0, 8, 1), (12, 4, 15), (20, 32, 0x5eed_0000)]),             // r1 = 0x5eed0000
        word(0x3810, &[(0, 8, 1), (8, 8, 1), (20, 19, 0)]),                         // r1 += 0 (an ALU op on it)
        word(0xeed8, &[(0, 8, 1), (8, 8, 3), (20, 24, 0x1100), (48, 3, 4)]),        // [r3 + 0x1100] = r1
        0xe300_0000_0007_000f,                                                      // exit
    ];
    const PROGRAM: u64 = 0x400;
    const QMD: u64 = 0x200;
    const SEMAPHORE: u64 = 0x1000;
    let mut mem = Ram(vec![0; 0x2000]);
    // a scheduling word before every three instructions
    let words = code.chunks(3).flat_map(|group| std::iter::once(&0x001f_8000_fc00_07e0u64).chain(group));
    mem.write(PROGRAM, &words.flat_map(|w| w.to_le_bytes()).collect::<Vec<u8>>());
    let mut qmd = [0u32; 64];
    qmd[12] = 4; // workgroups: 4 x 1 x 1
    qmd[13] = 1 | 1 << 16;
    qmd[18] = 1 << 16; // threads: 1 x 1 x 1
    qmd[19] = 1 | 1 << 16;
    qmd[6] = 1 << 10; // release 0: one word
    (qmd[23], qmd[24], qmd[25]) = (SEMAPHORE as u32, 1 << 31, 0xc0ffee);
    mem.write(QMD, &qmd.iter().flat_map(|w| w.to_le_bytes()).collect::<Vec<u8>>());
    let (mut compute, mut pipe) = (Compute::default(), Pipe::default());
    compute.method(0x1608, (PROGRAM >> 32) as u32, &mut pipe, &mut mem, 0);
    compute.method(0x160c, PROGRAM as u32, &mut pipe, &mut mem, 0);
    for launch in 1..=2 {
        if launch == 2 {
            between();
            mem.write(0x1100, &[0; 20]);
            mem.write(SEMAPHORE, &[0; 4]);
        }
        compute.launch_at(QMD, &mut pipe, &mut mem, 1234);
        let read = |a: u64| {
            let mut b = [0; 4];
            mem.read(a, &mut b);
            u32::from_le_bytes(b)
        };
        if !pipe.errors.is_empty() {
            return Err(format!("launch {launch}: {:?}", pipe.errors));
        }
        let stored: Vec<u32> = (0..5).map(|g| read(0x1100 + 4 * g)).collect();
        if stored != [0x5eed_0000, 0x5eed_0000, 0x5eed_0000, 0x5eed_0000, 0] {
            return Err(format!("launch {launch}: stored {stored:x?}"));
        }
        if read(SEMAPHORE) != 0xc0ffee || compute.launches != launch {
            return Err(format!("launch {launch}: semaphore {:#x}, {} launches", read(SEMAPHORE), compute.launches));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_launch_through_memory() {
        check_launch(&mut || {}).unwrap();
    }

    #[test]
    fn descriptors() {
        let mut w = [0u32; 64];
        w[8] = 0x1234;
        w[12] = 7;
        w[13] = 3 << 16 | 5;
        w[17] = 0x200;
        w[18] = 8 << 16;
        w[19] = 2 << 16 | 4;
        w[20] = 1 << 7;
        (w[29 + 14], w[30 + 14]) = (0x8000_0000, 0x800 << 15 | 0x12);
        w[45] = 0x40;
        w[6] = 1 << 10;
        (w[23], w[24], w[25]) = (0x1000, 1 << 31 | 2, 99);
        let l = Launch::decode(&w);
        assert_eq!((l.entry, l.groups, l.threads, l.shared, l.local), (0x1234, [7, 5, 3], [8, 4, 2], 0x200, 0x40));
        assert_eq!(l.cbufs[7], Cbuf { address: 0x12_8000_0000, size: 0x800 });
        assert_eq!(l.releases, [(0x2_0000_1000, 99, true)]);

    }

    /// Memory whose split views share it, as the Tegra's do: 64-bit words, each accessed whole
    /// (an aligned access of up to 8 bytes does not tear).
    use std::sync::atomic::AtomicU64 as Word;
    struct Ram(Vec<Word>);
    struct View<'a>(&'a [Word]);
    impl Memory for View<'_> {
        fn read(&self, a: u64, out: &mut [u8]) {
            let mut k = 0;
            while k < out.len() {
                let at = a as usize + k;
                let (w, o) = (at / 8, at % 8);
                let n = (8 - o).min(out.len() - k);
                out[k..k + n].copy_from_slice(&self.0[w].load(Ordering::Relaxed).to_le_bytes()[o..o + n]);
                k += n;
            }
        }
        fn write(&mut self, a: u64, data: &[u8]) {
            let mut k = 0;
            while k < data.len() {
                let at = a as usize + k;
                let (w, o) = (at / 8, at % 8);
                let n = (8 - o).min(data.len() - k);
                let _ = self.0[w].fetch_update(Ordering::Relaxed, Ordering::Relaxed, |v| {
                    let mut b = v.to_le_bytes();
                    b[o..o + n].copy_from_slice(&data[k..k + n]);
                    Some(u64::from_le_bytes(b))
                });
                k += n;
            }
        }
    }
    impl Memory for Ram {
        fn read(&self, a: u64, out: &mut [u8]) { View(&self.0).read(a, out) }
        fn write(&mut self, a: u64, data: &[u8]) { View(&self.0).write(a, data) }
        fn split(&mut self, n: usize, run: &mut dyn FnMut(Vec<Box<dyn Memory + Send + '_>>)) -> bool {
            let ram = &self.0[..];
            run((0..n).map(|_| Box::new(View(ram)) as Box<dyn Memory + Send + '_>).collect());
            true
        }
    }

    /// An instruction word: the top 16 bits and fields (position, length, value), as in
    /// maxwell-shader's tests; `pred` is the guard (7: always, 0: P0).
    fn word(top: u64, pred: u64, fields: &[(u32, u32, u64)]) -> u64 {
        let mut w = top << 48 | pred << 16;
        for &(pos, len, v) in fields {
            w |= (v & ((1 << len) - 1)) << pos;
        }
        w
    }

    /// Code with scheduling words; instruction n is at `at(n)`.
    fn program(ins: &[u64]) -> Program {
        let exit = 0xe300_0000_0007_000f;
        let mut w = Vec::new();
        for (n, i) in ins.iter().chain([&exit]).enumerate() {
            if n % 3 == 0 {
                w.push(0x001f_8000_fc00_07e0u64);
            }
            w.push(*i);
        }
        Program::decode(&w.iter().flat_map(|x| x.to_le_bytes()).collect::<Vec<u8>>()).unwrap()
    }

    fn at(n: usize) -> u64 {
        (n + n / 3 + 1) as u64 * 8
    }

    fn bra(pred: u64, from: usize, to: usize) -> u64 {
        word(0xe240, pred, &[(0, 5, 15), (20, 24, at(to).wrapping_sub(at(from) + 8) & 0xff_ffff)])
    }

    fn launch(groups: u32) -> Launch {
        Launch { entry: 0, program: None, linked: false, groups: [groups, 1, 1], threads: [1, 1, 1], shared: 0, local: 0, cbufs: [Cbuf::default(); 18], releases: Vec::new() }
    }

    const ST: u64 = 0xeed8;
    const LD: u64 = 0xeed0;

    #[test]
    fn workgroups_that_wait_for_each_other_through_memory() {
        // workgroup 0 counts to 20000, then sets the flag at 0x1000; the others wait for it and
        // store what they saw at 0x1100 + 4 * group. The workgroups' threads share memory, so the
        // waiters see the flag while workgroup 0 runs on another thread.
        let p = program(&[
            word(0xf0c8, 7, &[(0, 8, 0), (20, 8, 0x25)]),                                                // 0: r0 = group
            word(0x3660, 7, &[(3, 3, 0), (0, 3, 7), (8, 8, 0), (20, 19, 0), (39, 3, 7), (49, 3, 5)]),   // 1: p0 = r0 != 0
            bra(0, 2, 9),                                                                                // 2: (p0) bra 9
            word(0x0100, 7, &[(0, 8, 2), (12, 4, 15), (20, 32, 0)]),                                     // 3: r2 = 0
            word(0x3810, 7, &[(0, 8, 2), (8, 8, 2), (20, 19, 1)]),                                       // 4: r2 += 1
            word(0x3660, 7, &[(3, 3, 0), (0, 3, 7), (8, 8, 2), (20, 19, 20000), (39, 3, 7), (49, 3, 1)]), // 5: p0 = r2 < 20000
            bra(0, 6, 4),                                                                                // 6: (p0) bra 4
            word(ST, 7, &[(0, 8, 2), (8, 8, 0xff), (20, 24, 0x1000), (48, 3, 4)]),                       // 7: [0x1000] = r2
            word(0xe300, 7, &[(0, 5, 15)]),                                                              // 8: exit
            word(LD, 7, &[(0, 8, 1), (8, 8, 0xff), (20, 24, 0x1000), (48, 3, 4)]),                       // 9: r1 = [0x1000]
            word(0x3660, 7, &[(3, 3, 0), (0, 3, 7), (8, 8, 1), (20, 19, 0), (39, 3, 7), (49, 3, 2)]),   // 10: p0 = r1 == 0
            bra(0, 11, 9),                                                                               // 11: (p0) bra 9
            word(0x3848, 7, &[(0, 8, 3), (8, 8, 0), (20, 19, 2)]),                                       // 12: r3 = r0 << 2
            word(ST, 7, &[(0, 8, 1), (8, 8, 3), (20, 24, 0x1100), (48, 3, 4)]),                          // 13: [r3 + 0x1100] = r1
        ]);
        let mut pipe = Pipe::default();
        let mut mem = Ram((0..0x400).map(|_| Word::new(0)).collect());
        let groups = 8;
        run_lanes::<W>(&launch(groups), &p, &mut pipe, &mut mem, 0, 0, 0, Windows::default());
        assert!(pipe.errors.is_empty(), "{:?}", pipe.errors);
        let mut b = [0u8; 4];
        mem.read(0x1000, &mut b);
        assert_eq!(b, 20000u32.to_le_bytes());
        for g in 1..groups as u64 {
            mem.read(0x1100 + 4 * g, &mut b);
            assert_eq!(b, 20000u32.to_le_bytes(), "group {g}");
        }
    }

    /// A QMD v3 with an empty grid and no program (what CUDA 12.6 sends after a launch on a
    /// stream with attributes, simpleAttributes): its release is written, nothing runs or faults.
    #[test]
    fn empty_grid_only_releases() {
        let mut w = [0u32; 64];
        (w[4], w[5]) = (0x7f, 0x3e00_0000);
        (w[18], w[19]) = (0x0001_0030, 0x0001_0001);
        (w[24], w[25], w[26]) = (0x1000, 0x4080_0000, 6);
        let mut mem = Ram((0..0x400).map(|_| Word::new(0)).collect());
        mem.write(0x800, &w.iter().flat_map(|x| x.to_le_bytes()).collect::<Vec<u8>>());
        let mut c = Compute { sm70: true, ..Default::default() };
        let mut pipe = Pipe::default();
        c.launch_at(0x800, &mut pipe, &mut mem, 0);
        assert!(pipe.errors.is_empty(), "{:?}", pipe.errors);
        let mut b = [0u8; 4];
        mem.read(0x1000, &mut b);
        assert_eq!(u32::from_le_bytes(b), 6);
    }

    #[test]
    fn sixteen_lanes_only_for_threads_that_do_not_talk() {
        // r1 = 7; [0x1000] = r1: no lane can tell how wide the warp is
        let alone = [word(0x0100, 7, &[(0, 8, 1), (12, 4, 15), (20, 32, 7)]), word(ST, 7, &[(0, 8, 1), (8, 8, 0xff), (20, 24, 0x1000), (48, 3, 4)])];
        assert!(narrow(&program(&alone)));
        // s[r0] = r1; r2 = s[r0 + 64] with no barrier between: warp-synchronous
        let sts = word(0xef58, 7, &[(0, 8, 1), (8, 8, 0), (20, 24, 0), (48, 3, 4)]);
        let lds = word(0xef48, 7, &[(0, 8, 2), (8, 8, 0), (20, 24, 64), (48, 3, 4)]);
        assert!(!narrow(&program(&[sts, lds])));
        // the lane id
        assert!(!narrow(&program(&[word(0xf0c8, 7, &[(0, 8, 0), (20, 8, 0)])])));
        // SM70's whole-warp operations: HMMA.16816.F32 R16, R16, R20, R24 (fragments loaded from
        // global memory, no shared memory), LDSM.16.M88.4 R20, [R16], REDUX.SUM.S32 UR4, R5,
        // MATCH.ANY R0, R5, MATCH.ALL P0, R9, R17
        for w in [
            0x0e0fe40000001820_000000141018723cu128,
            0x000e680000000200_000000001014783b,
            0x000e24000000c200_00000000050473c4,
            0x000e6200000e8000_00000000050073a1,
            0x000e620000000000_00000000110973a1,
        ] {
            assert!(!narrow(&sm70(&[w])), "{w:#x}");
        }
        // and an SM70 store alone may
        assert!(narrow(&sm70(&[0x0001d8000c101908_0000000502007986])));
    }

    /// SM70 code from 128-bit words at address 0, then EXIT.
    fn sm70(code: &[u128]) -> Program {
        let words: Vec<u64> = code.iter().chain([&0x000fea0003800000_000000000000794du128]).flat_map(|w| [*w as u64, (*w >> 64) as u64]).collect();
        Program::decode_sm70_at(0, &mut |a| words.get(a as usize / 8).copied()).unwrap()
    }

    /// CTA 0 stores 64 words, MEMBAR.SC.GPU, then a flag with STG.E.STRONG.GPU; the other CTAs
    /// spin on the flag with LDG.E.STRONG.GPU and copy the words. The CTAs run on different GPU
    /// workers, through memory shared as relaxed atomic words: the MEMBAR and the strong
    /// accesses must order the stores and loads around them on the host too. (ptxas 12.6 for
    /// sm_87 from `membar.gl` and `st/ld.relaxed.gpu.global`, nvdisasm beside each word.)
    /// What guards the ordering is the check of the decoded program (the three fences where
    /// they belong): the run that follows passed every time on an Apple M-series host with the
    /// fences decoded as no-ops too, so it shows that the handoff works, not that it is ordered.
    #[test]
    fn ctas_hand_off_through_a_global_flag() {
        use maxwell_shader::isa::Op;
        let p = sm70(&[
            0x000fe400078e00ff_00000a00ff017624, // IMAD.MOV.U32 R1, RZ, RZ, c[0x0][0x28]
            0x000e220000002500_00000000000479c3, // S2UR UR4, SR_CTAID.X
            0x000fe20000000a00_0000460000087ab9, // ULDC.64 UR8, c[0x0][0x118]
            0x001fda000bf05070_00000004ff007c0c, // ISETP.NE.U32.AND P0, PT, RZ, UR4, PT
            0x000fea0003800000_0000014000000947, // @P0 BRA `(.L_x_1)
            0x000fe200078e00ff_000000ffff007224, // IMAD.MOV.U32 R0, RZ, RZ, RZ
            0x000fe40000000000_0000100000057882, // UMOV UR5, 0x1000
            0x000fe40008000000_0000003f00047c82, // UMOV UR4, URZ
            0x000fe200000001ff_00000007ff057435, // HFMA2.MMA R5, -RZ, RZ, 0, 4.17232513427734375e-07
            0x000fe2000f8e00ff_00000005ff027e24, // .L_x_2: IMAD.U32 R2, RZ, RZ, UR5
            0x000fe2000ff1e03f_0000000405057890, // UIADD3 UR5, UP0, UR5, 0x4, URZ
            0x000fc6000f8e00ff_00000004ff037e24, // IMAD.U32 R3, RZ, RZ, UR4
            0x000fc800087fe43f_000000043f047290, // UIADD3.X UR4, URZ, UR4, URZ, UP0, !UPT
            0x040fe200078e0205_0000000100057424, // IMAD R5, R0.reuse, R5, 0x1
            0x000fc80007ffe0ff_0000000100007810, // IADD3 R0, R0, 0x1, RZ
            0x000fe20003f06070_000000400000780c, // ISETP.GE.U32.AND P0, PT, R0, 0x40, PT
            0x0001d8000c101908_0000000502007986, // STG.E [R2.64], R5
            0x001fea000383ffff_ffffff6000008947, // @!P0 BRA `(.L_x_2)
            0x000fec0000002000_0000000000007992, // MEMBAR.SC.GPU
            0x000fc00000000000_00000000000079ab, // ERRBAR
            0x000fe20000000f00_0000000100057802, // MOV R5, 0x1
            0x000fe2000001ff00_0000000000027805, // CS2R R2, SRZ
            0x000fca0002000000_00000000ff00798f, // CCTL.IVALL
            0x000fe2000c10f908_0014000502007986, // STG.E.STRONG.GPU [R2.64+0x1400], R5
            0x000fea0003800000_000000000000794d, // EXIT
            0x000fcc000001ff00_0000000000027805, // .L_x_1: CS2R R2, SRZ
            0x000ea4000c1ef900_0014000802027981, // LDG.E.STRONG.GPU R2, [R2.64+0x1400]
            0x004fda0003f05070_000000010200780c, // ISETP.NE.U32.AND P0, PT, R2, 0x1, PT
            0x000fea000383ffff_ffffffc000000947, // @P0 BRA `(.L_x_1)
            0x000fe200078e00ff_000000ffff007224, // IMAD.MOV.U32 R0, RZ, RZ, RZ
            0x000fe4000f8e403f_0000180004067891, // ULEA UR6, UR4, 0x1800, 0x8
            0x000fe40000000000_0000100000077882, // UMOV UR7, 0x1000
            0x000fe40008000000_0000003f00047c82, // UMOV UR4, URZ
            0x000fe40008000000_0000003f00057c82, // UMOV UR5, URZ
            0x001fe20008000f00_0000000400037c02, // .L_x_3: MOV R3, UR4
            0x000fca000f8e00ff_00000007ff027e24, // IMAD.U32 R2, RZ, RZ, UR7
            0x000ea2000c1e1900_0000000802037981, // LDG.E R3, [R2.64]
            0x000fe20007ffe0ff_0000000100007810, // IADD3 R0, R0, 0x1, RZ
            0x000fe2000f8e00ff_00000006ff047e24, // IMAD.U32 R4, RZ, RZ, UR6
            0x000fe20008000f00_0000000500057c02, // MOV R5, UR5
            0x000fe2000ff1e03f_0000000407077890, // UIADD3 UR7, UP0, UR7, 0x4, URZ
            0x000fe20003f06070_000000400000780c, // ISETP.GE.U32.AND P0, PT, R0, 0x40, PT
            0x000fe4000ff3e03f_0000000406067890, // UIADD3 UR6, UP1, UR6, 0x4, URZ
            0x000fe400087fe43f_000000043f047290, // UIADD3.X UR4, URZ, UR4, URZ, UP0, !UPT
            0x000fe20008ffe43f_000000053f057290, // UIADD3.X UR5, URZ, UR5, URZ, UP1, !UPT
            0x0041ee000c101908_0000000304007986, // STG.E [R4.64], R3
            0x000fea000383ffff_ffffff3000008947, // @!P0 BRA `(.L_x_3)
        ]);
        // MEMBAR.GPU, a release before the strong store and an acquire after the strong load
        let ops: Vec<Op> = p.insts().iter().map(|i| i.op).collect();
        assert_eq!(ops.iter().filter(|op| matches!(op, Op::Membar)).count(), 3);
        let at = |f: &dyn Fn(&Op) -> bool| ops.iter().position(f).unwrap();
        let store = at(&|op| matches!(op, Op::St { off: 0x1400, .. }));
        let load = at(&|op| matches!(op, Op::Ld { off: 0x1400, .. }));
        assert!(matches!(ops[store - 1], Op::Membar) && matches!(ops[load + 1], Op::Membar));
        // run it, the CTAs on as many workers as there are (the handoff works; see above)
        let groups = 8u64;
        for _ in 0..50 {
            let mut pipe = Pipe::default();
            let mut mem = Ram((0..0x600).map(|_| Word::new(0)).collect());
            run_lanes::<W>(&launch(groups as u32), &p, &mut pipe, &mut mem, 0, 0, 0, Windows::default());
            assert!(pipe.errors.is_empty(), "{:?}", pipe.errors);
            let mut b = [0u8; 4];
            for g in 1..groups {
                for i in 0..64u64 {
                    mem.read(0x1800 + 0x100 * g + 4 * i, &mut b);
                    assert_eq!(u32::from_le_bytes(b), 7 * i as u32 + 1, "CTA {g} word {i}");
                }
            }
        }
    }

}
