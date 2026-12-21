//! A cycle-approximate timing model of an in-order Cortex-A53 cluster (`Cpu::timing`, `--timing`
//! on the Raspberry Pi 3 boards), for measuring how long guest code takes rather than only what it
//! does. Docs: docs/a53-timing.md.
//!
//! Without a model, virtual time is one nanosecond per retired instruction. With one, the
//! interpreter (the JIT is bypassed) charges every instruction what it would cost on the core:
//!
//! - **Issue.** Two instructions per cycle, in order, when their units allow it (two integer
//!   ALUs, one multiplier, one divider, one load/store unit, one branch unit, two 64-bit FP/NEON
//!   lanes, which a 128-bit operation takes both of). An instruction waits for its source
//!   registers (each register keeps the cycle its value is ready; an FP multiply-accumulate's
//!   result reaches a following accumulate earlier), for its unit, and for the front end.
//!   Latencies follow LLVM's Cortex-A53 scheduling model (`AArch64SchedA53.td`) after its
//!   forwarding adjustments; see `classify`.
//! - **Branches.** A gshare predictor for conditional branches, a return stack, an indirect
//!   target table; a mispredicted branch refills the pipeline.
//! - **Memory.** Per core a 32 KiB 4-way L1 data cache and a 32 KiB 2-way L1 instruction cache;
//!   a 512 KiB 16-way L2 shared by the cores (the BCM2837's geometry, from its device tree); 64-byte
//!   lines, LRU. L1 misses take a line-fill buffer (a few in flight); a stride prefetcher fills
//!   ahead of a regular stream. A store invalidates other cores' copies of its line. DRAM has a
//!   latency and a bandwidth shared by the cores (`Dram`). Micro-TLBs and a main TLB per core; a
//!   miss walks the guest's real page tables, each descriptor read through the L2.
//!
//! Exceptions, barriers and device accesses have fixed costs (`Params`). The 32-bit (AArch32)
//! path is not modelled (one ns per instruction there). The numbers in `Params::cortex_a53` are
//! published or measured figures where one exists and estimates otherwise: nothing here is
//! calibrated against a board yet.
//!
//! Virtual time is the cycle at which the last instruction issued, at the board's clock. The time
//! goes into `instret`, which the machines already use as the core's clock (`Cpu::now_ns`), so
//! timers, idle skips and the cores' rounds follow the modelled time unchanged.
use crate::Cpu;
use emu_core::Bus;
use std::cell::UnsafeCell;
use std::sync::Arc;

/// Cache line (bytes)
pub const LINE: u64 = 64;

/// Markers a guest program executes around what it measures: `HINT #124` .. `#127`, unallocated
/// hint encodings that a real Arm core executes as NOPs (the same binary runs on the board). The
/// interpreter notes them in `Cpu::timing_mark`; the JITs leave them to it; the machine acts on
/// them (`bcm2837::Machine::timing_command`).
pub const MARK_ON: u8 = 124;
pub const MARK_OFF: u8 = 125;
pub const MARK_RESET: u8 = 126;
pub const MARK_REPORT: u8 = 127;

/// The `HINT #imm` of a marker, if `i` is one.
pub fn mark_of(i: u32) -> Option<u8> {
    let imm = ((i >> 5) & 0x7f) as u8;
    (i & 0xffff_f01f == 0xd503_201f && (MARK_ON..=MARK_REPORT).contains(&imm)).then_some(imm)
}

/// A cache's shape: `sets` (a power of two) × `ways` lines of `LINE` bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Geom {
    pub sets: u32,
    pub ways: u32,
}

/// What the model charges. Cycles are core clock cycles; `_ns` values are nanoseconds.
#[derive(Clone, Debug, PartialEq)]
pub struct Params {
    /// core clock (MHz): cycles become virtual time at this rate
    pub mhz: u32,
    pub l1d: Geom,
    pub l1i: Geom,
    pub l2: Geom,
    /// from an L1 miss's request to its data when the L2 has the line (cycles)
    pub l2_hit: u64,
    /// added to `l2_hit` when the line comes from DRAM (ns, before any queueing)
    pub dram_ns: u64,
    /// what the DRAM delivers at most, for all cores together (MB/s)
    pub dram_mb_s: u64,
    /// demand L1 data misses in flight at once per core
    pub fill_buffers: usize,
    /// prefetches in flight at once per core
    pub prefetch_slots: usize,
    /// lines the stride prefetcher keeps ahead of a stream
    pub prefetch_depth: u64,
    /// micro-TLB entries (each of fetch and data)
    pub utlb: usize,
    /// main TLB: sets × ways (4 KiB pages)
    pub tlb: Geom,
    /// a micro-TLB miss that the main TLB answers (cycles)
    pub utlb_miss: u64,
    /// page-walk cache entries (non-leaf descriptors)
    pub walk_cache: usize,
    /// a mispredicted branch refills the pipeline (cycles after it issues)
    pub mispredict: u64,
    /// taking an exception or an interrupt, or returning from one (cycles)
    pub exception: u64,
    /// a device (non-RAM) load, until its data is there (ns); stores are posted
    pub device_read_ns: u64,
    pub device_write: u64,
    /// DMB, DSB after the memory system drained; ISB refills the pipeline (cycles)
    pub dmb: u64,
    pub dsb: u64,
    pub isb: u64,
}

impl Params {
    /// The BCM2837's Cortex-A53 cluster at `mhz` (1000 on the Zero 2 W, 1200 on the 3B, 1400 on
    /// the 3B+ and 3A+).
    pub fn cortex_a53(mhz: u32) -> Self {
        Params {
            mhz: mhz.max(1),
            // the board's device tree: d-cache 32 KiB, 128 sets; i-cache 32 KiB, 256 sets; L2
            // 512 KiB, 512 sets; 64-byte lines
            l1d: Geom { sets: 128, ways: 4 },
            l1i: Geom { sets: 256, ways: 2 },
            l2: Geom { sets: 512, ways: 16 },
            // estimates (uncalibrated): an L2 hit ~15 cycles load-to-use with the L1 access; LPDDR2
            // ~110 ns past the L2; ~2.5 GB/s for the cluster
            l2_hit: 12,
            dram_ns: 110,
            dram_mb_s: 2500,
            fill_buffers: 3,
            prefetch_slots: 6,
            prefetch_depth: 5,
            // the A53's 10-entry micro-TLBs and 512-entry 4-way main TLB (TRM); a 64-entry walk cache
            utlb: 10,
            tlb: Geom { sets: 128, ways: 4 },
            utlb_miss: 2,
            walk_cache: 64,
            // LLVM's model says 9; the pipeline has 8 stages
            mispredict: 8,
            exception: 24,
            device_read_ns: 80,
            device_write: 4,
            dmb: 4,
            dsb: 8,
            isb: 8,
        }
    }

    fn ns_to_cycles(&self, ns: u64) -> u64 { (ns * self.mhz as u64).div_ceil(1000) }
}

/// What a core did, for the report (`report`) and for tests.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Stats {
    /// cycles the core ran (to the last instruction's issue; idle time not included)
    pub cycles: u64,
    pub retired: u64,
    /// instructions that issued in the same cycle as the one before
    pub dual_issued: u64,
    pub l1i_access: u64,
    pub l1i_miss: u64,
    pub l1d_access: u64,
    pub l1d_miss: u64,
    pub l2_access: u64,
    pub l2_miss: u64,
    pub dram_bytes: u64,
    pub prefetches: u64,
    pub branches: u64,
    pub mispredicts: u64,
    pub utlb_miss: u64,
    pub tlb_walks: u64,
    pub exceptions: u64,
    /// cycles an instruction waited: for the front end (fetch, refill after a mispredict), for a
    /// value a load brought, for another instruction's result, for a busy unit
    pub stall_fetch: u64,
    pub stall_mem: u64,
    pub stall_dep: u64,
    pub stall_unit: u64,
}

impl std::ops::AddAssign for Stats {
    fn add_assign(&mut self, o: Self) {
        let f = |a: &mut u64, b: u64| *a += b;
        f(&mut self.cycles, o.cycles); f(&mut self.retired, o.retired); f(&mut self.dual_issued, o.dual_issued);
        f(&mut self.l1i_access, o.l1i_access); f(&mut self.l1i_miss, o.l1i_miss); f(&mut self.l1d_access, o.l1d_access);
        f(&mut self.l1d_miss, o.l1d_miss); f(&mut self.l2_access, o.l2_access); f(&mut self.l2_miss, o.l2_miss);
        f(&mut self.dram_bytes, o.dram_bytes); f(&mut self.prefetches, o.prefetches); f(&mut self.branches, o.branches);
        f(&mut self.mispredicts, o.mispredicts); f(&mut self.utlb_miss, o.utlb_miss); f(&mut self.tlb_walks, o.tlb_walks);
        f(&mut self.exceptions, o.exceptions); f(&mut self.stall_fetch, o.stall_fetch); f(&mut self.stall_mem, o.stall_mem);
        f(&mut self.stall_dep, o.stall_dep); f(&mut self.stall_unit, o.stall_unit);
    }
}

/// The per-core report, one line per core and the total.
pub fn report(stats: &[Stats], p: &Params) -> String {
    let pct = |a: u64, b: u64| if b == 0 { 0.0 } else { 100.0 * a as f64 / b as f64 };
    let line = |name: &str, s: &Stats| {
        format!(
            "{name}: {} cycles ({:.3} s at {} MHz), {} instructions, IPC {:.2} ({:.0}% dual); L1I miss {:.2}%, L1D miss {:.2}% of {}, L2 miss {:.1}% of {}, DRAM {:.1} MB, {} prefetches; branches {} mispredicted {:.2}%; TLB walks {}; exceptions {}; stalls: front end {:.0}%, memory {:.0}%, dependencies {:.0}%, units {:.0}%",
            s.cycles, s.cycles as f64 / (p.mhz as f64 * 1e6), p.mhz, s.retired,
            if s.cycles == 0 { 0.0 } else { s.retired as f64 / s.cycles as f64 }, pct(s.dual_issued, s.retired),
            pct(s.l1i_miss, s.l1i_access), pct(s.l1d_miss, s.l1d_access), s.l1d_access, pct(s.l2_miss, s.l2_access), s.l2_access,
            s.dram_bytes as f64 / 1e6, s.prefetches, s.branches, pct(s.mispredicts, s.branches), s.tlb_walks, s.exceptions,
            pct(s.stall_fetch, s.cycles), pct(s.stall_mem, s.cycles), pct(s.stall_dep, s.cycles), pct(s.stall_unit, s.cycles),
        )
    };
    let mut out = String::new();
    let mut total = Stats::default();
    for (k, s) in stats.iter().enumerate() {
        out += &line(&format!("core {k}"), s);
        out.push('\n');
        total += *s;
    }
    if stats.len() > 1 { out += &line("all", &total); out.push('\n'); }
    out
}

// ---------------------------------------------------------------------------- caches

const DIRTY: u8 = 1;
const PREFETCHED: u8 = 2;

/// A set-associative cache of line addresses (physical address / `LINE`), LRU. `ready` keeps,
/// per line, the owner core's cycle at which its data arrives (a fill still in flight).
struct Cache {
    sets: usize,
    ways: usize,
    /// line + 1; 0 = empty
    tag: Vec<u64>,
    lru: Vec<u64>,
    ready: Vec<u64>,
    flags: Vec<u8>,
    clock: u64,
    /// bumped whenever a line goes in or out: a slot remembered with the same value still holds
    /// its line
    gen: u64,
}

impl Cache {
    fn new(g: Geom) -> Self {
        let n = (g.sets * g.ways) as usize;
        assert!(g.sets.is_power_of_two() && g.ways > 0);
        Cache { sets: g.sets as usize, ways: g.ways as usize, tag: vec![0; n], lru: vec![0; n], ready: vec![0; n], flags: vec![0; n], clock: 0, gen: 0 }
    }

    #[inline]
    fn find(&self, line: u64) -> Option<usize> {
        let b = (line as usize & (self.sets - 1)) * self.ways;
        (b..b + self.ways).find(|&i| self.tag[i] == line + 1)
    }

    #[inline]
    fn touch(&mut self, i: usize) {
        self.clock += 1;
        self.lru[i] = self.clock;
    }

    /// Put `line` in (it is not there): returns its slot and the line it evicted, if dirty.
    fn insert(&mut self, line: u64, ready: u64, flags: u8) -> (usize, Option<u64>) {
        let b = (line as usize & (self.sets - 1)) * self.ways;
        let i = (b..b + self.ways).find(|&i| self.tag[i] == 0).unwrap_or_else(|| (b..b + self.ways).min_by_key(|&i| self.lru[i]).unwrap());
        let dirty = (self.tag[i] != 0 && self.flags[i] & DIRTY != 0).then(|| self.tag[i] - 1);
        self.gen += 1;
        self.tag[i] = line + 1;
        self.ready[i] = ready;
        self.flags[i] = flags;
        self.touch(i);
        (i, dirty)
    }

    /// Drop `line`: its flags, if it was there.
    fn remove(&mut self, line: u64) -> Option<u8> {
        let i = self.find(line)?;
        self.gen += 1;
        self.tag[i] = 0;
        Some(self.flags[i])
    }
}

/// DRAM bandwidth: time in buckets of `BUCKET_NS`, each able to carry `cap` bytes. A request
/// goes into the first bucket from its time on that has room; the wait is its queueing delay.
/// Cores take turns on one host thread in rounds of a few µs of virtual time, so a ring of
/// buckets keeps every core's use of the same stretch of time.
struct Dram {
    cap: u64,
    ring: Vec<(u64, u64)>,
}

const BUCKET_NS: u64 = 256;
const BUCKETS: usize = 2048;

impl Dram {
    fn new(mb_s: u64) -> Self {
        // MB/s = bytes per µs
        Dram { cap: (mb_s * BUCKET_NS / 1000).max(LINE), ring: vec![(u64::MAX, 0); BUCKETS] }
    }

    /// `bytes` asked for at `t_ns`: the delay before the transfer can start (ns).
    fn request(&mut self, t_ns: u64, bytes: u64) -> u64 {
        let first = t_ns / BUCKET_NS;
        let mut b = first;
        loop {
            let slot = &mut self.ring[b as usize % BUCKETS];
            if slot.0 != b { *slot = (b, 0); }
            if slot.1 + bytes <= self.cap || b - first >= BUCKETS as u64 / 2 {
                slot.1 += bytes;
                return if b == first { 0 } else { b * BUCKET_NS - t_ns };
            }
            b += 1;
        }
    }
}

/// What the cores share: their L1 caches (so a store can invalidate other cores' copies), the
/// L2 and the DRAM. One per machine (`Cluster::new`), shared by the cores' `Core`s.
pub struct Cluster {
    p: Params,
    l1d: Vec<Cache>,
    l1i: Vec<Cache>,
    l2: Cache,
    dram: Dram,
}

impl Cluster {
    pub fn new(p: Params, cores: usize) -> Shared {
        Arc::new(SharedCell(UnsafeCell::new(Cluster {
            l1d: (0..cores).map(|_| Cache::new(p.l1d)).collect(),
            l1i: (0..cores).map(|_| Cache::new(p.l1i)).collect(),
            l2: Cache::new(p.l2),
            dram: Dram::new(p.dram_mb_s),
            p,
        })))
    }
}

/// The cluster as the cores hold it. No lock (one per instruction was a tenth of the time): a
/// machine with a timing model steps its cores on one host thread, one at a time (the Pi 3 turns
/// `--threads multi` off with `--timing`), and a core borrows the cluster only inside one of its
/// own calls (`Cpu::exec_timed`, `Core::reset_stats`), never across a call into another core.
pub type Shared = Arc<SharedCell>;
pub struct SharedCell(UnsafeCell<Cluster>);
// SAFETY: see `Shared`: the cores using one cluster run on one thread at a time
unsafe impl Sync for SharedCell {}
unsafe impl Send for SharedCell {}

impl SharedCell {
    /// SAFETY: the caller is the only one using the cluster until the borrow ends (`Shared`).
    #[allow(clippy::mut_from_ref)]
    unsafe fn get(&self) -> &mut Cluster { unsafe { &mut *self.0.get() } }
    pub fn params(&self) -> Params { unsafe { self.get() }.p.clone() }
}

// ---------------------------------------------------------------------------- branches

/// Conditional branches: gshare over 4096 two-bit counters with 8 bits of history, a counter not
/// used yet predicting a backward branch taken and a forward one not; indirect branches: the
/// last target per (hashed) address; returns: an 8-entry stack.
struct Predictor {
    pht: Vec<u8>,
    hist: u64,
    ind: Vec<(u64, u64)>,
    ras: [u64; 8],
    top: usize,
}

impl Predictor {
    fn new() -> Self { Predictor { pht: vec![UNUSED; 4096], hist: 0, ind: vec![(u64::MAX, 0); 256], ras: [u64::MAX; 8], top: 0 } }

    /// `taken`: was the prediction right?
    fn cond(&mut self, pc: u64, taken: bool, backward: bool) -> bool {
        let i = (((pc >> 2) ^ (self.hist << 4)) & 4095) as usize;
        let c = match self.pht[i] { UNUSED => if backward { 2 } else { 1 }, c => c };
        self.pht[i] = if taken { (c + 1).min(3) } else { c.saturating_sub(1) };
        self.hist = (self.hist << 1 | taken as u64) & 0xff;
        (c >= 2) == taken
    }

    fn indirect(&mut self, pc: u64, target: u64) -> bool {
        let e = &mut self.ind[((pc >> 2) & 255) as usize];
        let right = *e == (pc, target);
        *e = (pc, target);
        right
    }

    fn call(&mut self, ret: u64) {
        self.top = (self.top + 1) % self.ras.len();
        self.ras[self.top] = ret;
    }

    fn ret(&mut self, target: u64) -> bool {
        let p = self.ras[self.top];
        self.ras[self.top] = u64::MAX;
        self.top = (self.top + self.ras.len() - 1) % self.ras.len();
        p == target
    }
}

/// A predictor counter no branch has used yet
const UNUSED: u8 = u8::MAX;

// ---------------------------------------------------------------------------- TLBs

/// An address-space id for entries that belong to every one (global pages, EL2/EL3).
const GLOBAL: u32 = u32::MAX;

#[derive(Clone, Copy)]
struct TlbEntry {
    /// VA >> shift, plus one (0 = empty)
    key: u64,
    shift: u8,
    asid: u32,
    lru: u64,
}

const TLB_EMPTY: TlbEntry = TlbEntry { key: 0, shift: 12, asid: 0, lru: 0 };

impl TlbEntry {
    #[inline]
    fn hits(&self, va: u64, asid: u32) -> bool { self.key == (va >> self.shift) + 1 && (self.asid == GLOBAL || self.asid == asid) }
}

/// Fully associative micro-TLBs (fetch, data), a set-associative main TLB of 4 KiB pages with
/// a few fully associative entries for blocks, and a walk cache of non-leaf descriptors.
struct Tlbs {
    micro: [Vec<TlbEntry>; 2],
    main: Vec<TlbEntry>,
    sets: usize,
    ways: usize,
    blocks: Vec<TlbEntry>,
    walk: Vec<(u64, u64)>,
    clock: u64,
}

impl Tlbs {
    fn new(p: &Params) -> Self {
        Tlbs {
            micro: [vec![TLB_EMPTY; p.utlb], vec![TLB_EMPTY; p.utlb]],
            main: vec![TLB_EMPTY; (p.tlb.sets * p.tlb.ways) as usize],
            sets: p.tlb.sets as usize,
            ways: p.tlb.ways as usize,
            blocks: vec![TLB_EMPTY; 16],
            walk: vec![(u64::MAX, 0); p.walk_cache.max(1)],
            clock: 0,
        }
    }

    fn flush(&mut self) {
        for t in self.micro.iter_mut() { t.fill(TLB_EMPTY); }
        self.main.fill(TLB_EMPTY);
        self.blocks.fill(TLB_EMPTY);
        self.walk.fill((u64::MAX, 0));
    }

    fn tick(&mut self) -> u64 { self.clock += 1; self.clock }

    fn micro_hit(&mut self, k: usize, va: u64, asid: u32) -> bool {
        let c = self.tick();
        match self.micro[k].iter_mut().find(|e| e.hits(va, asid)) { Some(e) => { e.lru = c; true } None => false }
    }

    fn put(v: &mut [TlbEntry], e: TlbEntry) {
        let i = (0..v.len()).min_by_key(|&i| (v[i].key != 0, v[i].lru)).unwrap();
        v[i] = e;
    }

    /// The main TLB (and the block entries): the mapping's shift if there.
    fn main_hit(&mut self, va: u64, asid: u32) -> Option<u8> {
        let c = self.tick();
        let b = ((va >> 12) as usize & (self.sets - 1)) * self.ways;
        if let Some(e) = self.main[b..b + self.ways].iter_mut().find(|e| e.hits(va, asid)) { e.lru = c; return Some(12); }
        if let Some(e) = self.blocks.iter_mut().find(|e| e.hits(va, asid)) { e.lru = c; return Some(e.shift); }
        None
    }

    fn fill(&mut self, k: usize, va: u64, asid: u32, shift: u8, main: bool) {
        let c = self.tick();
        // the micro-TLBs hold the 4 KiB page; the main TLB the whole mapping
        Self::put(&mut self.micro[k], TlbEntry { key: (va >> 12) + 1, shift: 12, asid, lru: c });
        if !main { return; }
        let e = TlbEntry { key: (va >> shift) + 1, shift, asid, lru: c };
        if shift == 12 {
            let b = ((va >> 12) as usize & (self.sets - 1)) * self.ways;
            Self::put(&mut self.main[b..b + self.ways], e);
        } else {
            Self::put(&mut self.blocks, e);
        }
    }

    /// A non-leaf descriptor at `pa` was read before (and is cached)?
    fn walk_cached(&mut self, pa: u64) -> bool {
        let c = self.tick();
        if let Some(e) = self.walk.iter_mut().find(|e| e.0 == pa) { e.1 = c; return true; }
        let i = (0..self.walk.len()).min_by_key(|&i| self.walk[i].1).unwrap();
        self.walk[i] = (pa, c);
        false
    }
}

// ---------------------------------------------------------------------------- instructions

/// Register numbers in the scoreboard: X0..X30 and SP (31), V0..V31 (32..63), NZCV (64).
const NREG: usize = 65;
const FL: u8 = 64;
const NONE: u8 = u8::MAX;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    Alu,
    Load,
    Store,
    /// DC ZVA: a whole line written without reading it
    Zva,
    /// PRFM: a hint to fill the line
    Prefetch,
    Dmb,
    Dsb,
    Isb,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Br {
    No,
    Direct,
    Call,
    Cond,
    Indirect,
    IndCall,
    Ret,
    Eret,
}

/// Units an instruction takes in its issue cycle.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Units {
    pub alu: u8,
    pub mac: u8,
    pub div: u8,
    pub ldst: u8,
    pub br: u8,
    /// 64-bit FP/NEON lanes: 1 for scalar and 64-bit vectors, 2 for 128-bit ones
    pub fp: u8,
    pub fpds: u8,
}

const ZERO: Units = Units { alu: 0, mac: 0, div: 0, ldst: 0, br: 0, fp: 0, fpds: 0 };
const ALU: Units = Units { alu: 1, ..ZERO };
const MAC: Units = Units { mac: 1, ..ZERO };
const DIV: Units = Units { div: 1, ..ZERO };
const LDST: Units = Units { ldst: 1, ..ZERO };
const BRU: Units = Units { br: 1, ..ZERO };

impl Units {
    fn add(self, o: Units) -> Units {
        Units { alu: self.alu + o.alu, mac: self.mac + o.mac, div: self.div + o.div, ldst: self.ldst + o.ldst, br: self.br + o.br, fp: self.fp + o.fp, fpds: self.fpds + o.fpds }
    }
    /// Both in one cycle?
    fn fits(self, o: Units) -> bool {
        let s = self.add(o);
        s.alu <= 2 && s.mac <= 1 && s.div <= 1 && s.ldst <= 1 && s.br <= 1 && s.fp <= 2 && s.fpds <= 1
    }
}

/// One instruction as the pipeline sees it.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Op {
    pub kind: Kind,
    pub br: Br,
    pub src: [u8; 6],
    pub nsrc: u8,
    /// a source read late (an accumulator): ready at its producer's `acc_lat`
    pub acc: u8,
    pub dst: [u8; 4],
    pub ndst: u8,
    /// a base register written back (pre/post-index)
    pub wb: u8,
    /// cycles from issue to the result
    pub lat: u8,
    /// for a multiply-accumulate: cycles from issue until a following accumulate may use it
    pub acc_lat: u8,
    pub u: Units,
    /// cycles its unit stays busy (divide, square root, a multi-register transfer, a 64-bit
    /// multiply); 0 or 1 = pipelined
    pub busy: u8,
}

impl Op {
    fn new(kind: Kind, lat: u8, u: Units) -> Op {
        Op { kind, br: Br::No, src: [NONE; 6], nsrc: 0, acc: NONE, dst: [NONE; 4], ndst: 0, wb: NONE, lat, acc_lat: 0, u, busy: 0 }
    }
    fn alu(lat: u8) -> Op { Op::new(Kind::Alu, lat, ALU) }
    fn s(mut self, r: u8) -> Op {
        if r != NONE && (self.nsrc as usize) < self.src.len() { self.src[self.nsrc as usize] = r; self.nsrc += 1; }
        self
    }
    fn d(mut self, r: u8) -> Op {
        if r != NONE && (self.ndst as usize) < self.dst.len() { self.dst[self.ndst as usize] = r; self.ndst += 1; }
        self
    }
    fn acc(mut self, r: u8) -> Op { self.acc = r; self }
    fn acc_lat(mut self, l: u8) -> Op { self.acc_lat = l; self }
    fn busy(mut self, b: u8) -> Op { self.busy = b; self }
    fn br(mut self, b: Br) -> Op { self.br = b; self }
}

#[inline]
fn b(i: u32, hi: u32, lo: u32) -> u32 { (i >> lo) & ((1u32 << (hi - lo + 1)) - 1) }
/// a general register where 31 is the zero register
fn x(r: u32) -> u8 { if r == 31 { NONE } else { r as u8 } }
/// a general register where 31 is SP
fn sp(r: u32) -> u8 { r as u8 }
fn v(r: u32) -> u8 { 32 + (r & 31) as u8 }

fn load(lat: u8, regs: u8) -> Op { Op::new(Kind::Load, lat, LDST).busy(regs) }
fn store(occupancy: u8) -> Op { Op::new(Kind::Store, 1, LDST).busy(occupancy) }
fn fp(lat: u8, lanes: u8) -> Op { Op::new(Kind::Alu, lat, Units { fp: lanes, ..ZERO }) }
/// FP divide (LLVM's measured A53 figures: latency, cycles the unit is busy), per 64-bit lane
fn fdiv(dbl: bool, lanes: u8) -> Op {
    let (lat, busy) = if dbl { (22, 19) } else { (13, 10) };
    Op::new(Kind::Alu, lat * lanes, Units { fpds: 1, ..ZERO }).busy(busy * lanes)
}
fn fsqrt(dbl: bool, lanes: u8) -> Op {
    let (lat, busy) = if dbl { (22, 19) } else { (12, 9) };
    Op::new(Kind::Alu, lat * lanes, Units { fpds: 1, ..ZERO }).busy(busy * lanes)
}

/// Integer divide (latency = busy; the A53's divider ends early on small quotients, this is a
/// middle figure)
const DIV_W: u8 = 8;
const DIV_X: u8 = 12;

/// The pipeline's view of an A64 instruction: its registers, latency and units. Encodings as in
/// the Arm ARM's index by encoding (C4.1); anything not recognised is a one-cycle ALU operation.
pub(crate) fn classify(i: u32) -> Op {
    match (i >> 25) & 15 {
        0b1000 | 0b1001 => dp_imm(i),
        0b1010 | 0b1011 => branch_sys(i),
        0b0101 | 0b1101 => dp_reg(i),
        0b0100 | 0b0110 | 0b1100 | 0b1110 => ldst(i),
        0b0111 | 0b1111 => simd_fp(i),
        _ => Op::alu(1),
    }
}

fn dp_imm(i: u32) -> Op {
    let (d, n) = (b(i, 4, 0), b(i, 9, 5));
    let o = Op::alu(1);
    match b(i, 25, 23) {
        0 | 1 => o.d(x(d)),
        2 => {
            // ADD/SUB immediate: SP as source and (not setting flags) destination
            let s = b(i, 29, 29) == 1;
            let o = o.s(sp(n)).d(if s { x(d) } else { sp(d) });
            if s { o.d(FL) } else { o }
        }
        3 => o.s(sp(n)).d(sp(d)),
        4 => {
            let ands = b(i, 30, 29) == 3;
            let o = o.s(x(n)).d(if ands { x(d) } else { sp(d) });
            if ands { o.d(FL) } else { o }
        }
        // MOVK keeps the other bits
        5 => if b(i, 30, 29) == 3 { o.s(x(d)).d(x(d)) } else { o.d(x(d)) },
        // BFM keeps bits of the destination
        6 => { let o = o.s(x(n)).d(x(d)); if b(i, 30, 29) == 1 { o.s(x(d)) } else { o } }
        _ => o.s(x(n)).s(x(b(i, 20, 16))).d(x(d)),
    }
}

fn branch_sys(i: u32) -> Op {
    let br = || Op::new(Kind::Alu, 1, BRU);
    if b(i, 30, 26) == 0b00101 {
        return if b(i, 31, 31) == 1 { br().br(Br::Call).d(30) } else { br().br(Br::Direct) };
    }
    if b(i, 31, 25) == 0b0101010 { return br().br(Br::Cond).s(FL); }
    if matches!(b(i, 30, 25), 0b011010 | 0b011011) { return br().br(Br::Cond).s(x(b(i, 4, 0))); }
    if b(i, 31, 25) == 0b1101011 {
        let n = x(b(i, 9, 5));
        return match b(i, 24, 21) {
            0 => br().br(Br::Indirect).s(n),
            1 => br().br(Br::IndCall).s(n).d(30),
            2 => br().br(Br::Ret).s(n),
            4 | 5 => br().br(Br::Eret),
            _ => br().br(Br::Indirect).s(n),
        };
    }
    // SVC, HVC, SMC, BRK: the exception's cost is charged where it is taken
    if b(i, 31, 24) == 0xd4 { return br(); }
    if b(i, 31, 22) == 0b1101010100 {
        let (l, op0, op1, crn, crm, op2, t) = (b(i, 21, 21), b(i, 20, 19), b(i, 18, 16), b(i, 15, 12), b(i, 11, 8), b(i, 7, 5), b(i, 4, 0));
        if op0 == 0 && crn == 3 && op1 == 3 {
            return match op2 { 4 => Op::new(Kind::Dsb, 1, ALU), 5 => Op::new(Kind::Dmb, 1, ALU), 6 => Op::new(Kind::Isb, 1, ALU), _ => Op::alu(1) };
        }
        if op0 == 0 { return Op::alu(1); }
        if op0 == 1 {
            if op1 == 3 && crn == 7 && crm == 4 && op2 == 1 { return Op::new(Kind::Zva, 1, LDST).s(x(t)); }
            return Op::alu(1).s(x(t));
        }
        return if l == 1 { Op::alu(1).d(x(t)) } else { Op::alu(1).s(x(t)) };
    }
    Op::alu(1)
}

fn dp_reg(i: u32) -> Op {
    let (d, n, m) = (b(i, 4, 0), b(i, 9, 5), b(i, 20, 16));
    if b(i, 28, 28) == 0 {
        // a shifted or extended operand costs a cycle more (LLVM: A53ReadShifted)
        let shifted = b(i, 15, 10) != 0;
        if b(i, 24, 24) == 0 {
            let o = Op::alu(if shifted { 2 } else { 1 }).s(x(n)).s(x(m)).d(x(d));
            return if b(i, 30, 29) == 3 { o.d(FL) } else { o };
        }
        let s = b(i, 29, 29) == 1;
        let o = if b(i, 21, 21) == 0 {
            Op::alu(if shifted { 2 } else { 1 }).s(x(n)).s(x(m)).d(x(d))
        } else {
            Op::alu(2).s(sp(n)).s(x(m)).d(if s { x(d) } else { sp(d) })
        };
        return if s { o.d(FL) } else { o };
    }
    match b(i, 24, 21) {
        0 => { let o = Op::alu(1).s(x(n)).s(x(m)).s(FL).d(x(d)); if b(i, 29, 29) == 1 { o.d(FL) } else { o } }
        2 => { let o = Op::alu(1).s(FL).s(x(n)).d(FL); if b(i, 11, 11) == 0 { o.s(x(m)) } else { o } }
        4 => Op::alu(1).s(FL).s(x(n)).s(x(m)).d(x(d)),
        6 => {
            if b(i, 30, 30) == 1 { return Op::alu(1).s(x(n)).d(x(d)); }
            let opc = b(i, 15, 10);
            if opc >> 1 == 1 {
                let l = if b(i, 31, 31) == 1 { DIV_X } else { DIV_W };
                return Op::new(Kind::Alu, l, DIV).busy(l).s(x(n)).s(x(m)).d(x(d));
            }
            // variable shifts, CRC32
            Op::alu(2).s(x(n)).s(x(m)).d(x(d))
        }
        op2 if op2 & 8 != 0 => {
            // MADD, MSUB, SMADDL, UMADDL, SMULH, UMULH (the multiplier: LLVM's 4 less one cycle
            // of forwarding; a 64-bit product takes the unit two cycles)
            let o31 = b(i, 23, 21);
            let high = o31 == 2 || o31 == 6;
            let (lat, busy) = if high { (5, 2) } else if b(i, 31, 31) == 1 && o31 == 0 { (4, 2) } else { (3, 1) };
            let o = Op::new(Kind::Alu, lat, MAC).busy(busy).s(x(n)).s(x(m)).d(x(d));
            if high { o } else { o.acc(x(b(i, 14, 10))).acc_lat(lat) }
        }
        _ => Op::alu(1).s(x(n)).s(x(m)).d(x(d)),
    }
}

fn ldst(i: u32) -> Op {
    let (t, n) = (b(i, 4, 0), b(i, 9, 5));
    let simd = b(i, 26, 26) == 1;
    let reg = |r: u32| if simd { v(r) } else { x(r) };
    let vlat = if simd { 4 } else { 3 };
    // load/store exclusive and ordered
    if b(i, 29, 24) == 0b001000 {
        let l = b(i, 22, 22) == 1;
        let mut o = if l { load(3, 1).d(x(t)) } else { store(1).s(x(t)) };
        if b(i, 21, 21) == 1 { let t2 = x(b(i, 14, 10)); o = if l { o.d(t2) } else { o.s(t2) }; }
        // STXR's status register
        if !l && b(i, 23, 23) == 0 { o = o.d(x(b(i, 20, 16))); }
        return o.s(sp(n));
    }
    // literal
    if b(i, 29, 27) == 0b011 && b(i, 25, 24) == 0 {
        if !simd && b(i, 31, 30) == 3 { return Op::new(Kind::Prefetch, 1, LDST); }
        return load(vlat, 1).d(reg(t));
    }
    // pair
    if b(i, 29, 27) == 0b101 {
        let l = b(i, 22, 22) == 1;
        let t2 = b(i, 14, 10);
        let mut o = if l { load(vlat, 2).d(reg(t)).d(reg(t2)) } else { store(1).s(reg(t)).s(reg(t2)) }.s(sp(n));
        if matches!(b(i, 24, 23), 1 | 3) { o.wb = sp(n); }
        return o;
    }
    // one register
    if b(i, 29, 27) == 0b111 {
        let (size, opc) = (b(i, 31, 30), b(i, 23, 22));
        if b(i, 24, 24) == 0 && b(i, 21, 21) == 1 && b(i, 11, 10) == 0 {
            // LSE atomics (not on an A53): a load and a store
            return load(3, 2).s(sp(n)).s(x(b(i, 20, 16))).d(x(t));
        }
        if !simd && size == 3 && opc == 2 { return Op::new(Kind::Prefetch, 1, LDST).s(sp(n)); }
        let is_load = if simd { opc & 1 == 1 } else { opc != 0 };
        let mut o = if is_load { load(vlat, 1).d(reg(t)) } else { store(1).s(reg(t)) }.s(sp(n));
        if b(i, 24, 24) == 0 {
            if b(i, 21, 21) == 1 && b(i, 11, 10) == 2 { o = o.s(x(b(i, 20, 16))); }
            else if b(i, 21, 21) == 0 && b(i, 10, 10) == 1 { o.wb = sp(n); }
        }
        return o;
    }
    // Advanced SIMD structures: multiple (LD1..LD4 of whole registers) and single (one lane, or
    // LDnR replicating)
    if b(i, 31, 31) == 0 && matches!(b(i, 29, 24), 0b001100 | 0b001101) {
        let l = b(i, 22, 22) == 1;
        let single = b(i, 24, 24) == 1;
        let (nr, merge) = if single {
            let opc = b(i, 15, 13);
            ((((opc & 1) << 1) | b(i, 21, 21)) + 1, opc >> 1 != 3)
        } else {
            (match b(i, 15, 12) { 0 | 2 => 4, 4 | 6 => 3, 7 => 1, 8 | 10 => 2, _ => 1 }, false)
        };
        let mut o = if l { load(3 + nr as u8, nr as u8) } else { store(nr.div_ceil(2) as u8) };
        for k in 0..nr {
            let r = v(t + k);
            o = if l { if merge { o.s(r).d(r) } else { o.d(r) } } else { o.s(r) };
        }
        o = o.s(sp(n));
        if b(i, 23, 23) == 1 {
            o.wb = sp(n);
            o = o.s(x(b(i, 20, 16)));
        }
        return o;
    }
    Op::alu(1)
}

fn simd_fp(i: u32) -> Op {
    let (d, n, m) = (b(i, 4, 0), b(i, 9, 5), b(i, 20, 16));
    let q = b(i, 30, 30) == 1;
    // scalar floating point and conversions
    if b(i, 28, 24) == 0b11110 && !q {
        let dbl = b(i, 23, 22) == 1;
        if b(i, 21, 21) == 0 {
            // fixed-point conversions: SCVTF/UCVTF read a general register
            return if b(i, 18, 17) == 1 { fp(4, 1).s(x(n)).d(v(d)) } else { fp(4, 1).s(v(n)).d(x(d)) };
        }
        match b(i, 11, 10) {
            1 => return fp(3, 1).s(FL).s(v(n)).s(v(m)).d(FL),
            2 => return if b(i, 15, 12) == 1 { fdiv(dbl, 1).s(v(n)).s(v(m)).d(v(d)) } else { fp(4, 1).s(v(n)).s(v(m)).d(v(d)) },
            3 => return fp(3, 1).s(FL).s(v(n)).s(v(m)).d(v(d)),
            _ => {}
        }
        if b(i, 13, 10) == 0b1000 {
            let o = fp(3, 1).s(v(n)).d(FL);
            return if b(i, 3, 3) == 0 { o.s(v(m)) } else { o };
        }
        if b(i, 12, 10) == 0b100 { return fp(2, 1).d(v(d)); }
        if b(i, 14, 10) == 0b10000 {
            return match b(i, 20, 15) { 0 => fp(2, 1).s(v(n)).d(v(d)), 3 => fsqrt(dbl, 1).s(v(n)).d(v(d)), _ => fp(4, 1).s(v(n)).d(v(d)) };
        }
        if b(i, 15, 10) == 0 {
            return match b(i, 18, 16) {
                0b110 => fp(4, 1).s(v(n)).d(x(d)),          // FMOV to a general register
                0b111 => fp(2, 1).s(x(n)).d(v(d)),          // FMOV from one
                0b010 | 0b011 => fp(4, 1).s(x(n)).d(v(d)),  // SCVTF, UCVTF
                _ => fp(4, 1).s(v(n)).d(x(d)),              // FCVT*
            };
        }
        return fp(4, 1).s(v(n)).d(v(d));
    }
    // FMADD, FMSUB, FNMADD, FNMSUB: the accumulator is forwarded after 4 cycles
    if b(i, 28, 24) == 0b11111 && !q {
        return fp(8, 1).acc_lat(4).s(v(n)).s(v(m)).acc(v(b(i, 14, 10))).d(v(d));
    }
    // Advanced SIMD: vector (bit 28 clear, Q = bit 30) or scalar (bits 31:30 = 01, bit 28 set)
    let scalar = b(i, 28, 28) == 1;
    let lanes = if q && !scalar { 2 } else { 1 };
    // a result of 128 bits from 64-bit sources (long, wide): both lanes
    let wide = if scalar { 1 } else { 2 };
    let vec = |lat: u8| fp(lat, lanes);
    let u = b(i, 29, 29);
    if b(i, 27, 24) == 0b1110 {
        if b(i, 21, 21) == 1 {
            if b(i, 10, 10) == 1 {
                // three registers of the same type
                let op = b(i, 15, 11);
                return match op {
                    0b11001 => vec(8).acc_lat(4).s(v(n)).s(v(m)).acc(v(d)).d(v(d)),  // FMLA, FMLS
                    0b11111 if u == 1 && b(i, 23, 23) == 0 => fdiv(b(i, 22, 22) == 1, lanes).s(v(n)).s(v(m)).d(v(d)),
                    0b10010 | 0b01111 => vec(4).acc_lat(4).s(v(n)).s(v(m)).acc(v(d)).d(v(d)), // MLA/MLS, SABA/UABA
                    0b00011 if u == 1 && b(i, 23, 22) != 0 => vec(3).s(v(n)).s(v(m)).s(v(d)).d(v(d)), // BSL, BIT, BIF
                    0b10011 | 0b10110 => vec(4).s(v(n)).s(v(m)).d(v(d)),             // MUL, PMUL, SQDMULH
                    op if op >= 0b11000 => vec(4).s(v(n)).s(v(m)).d(v(d)),            // floating point
                    _ => vec(3).s(v(n)).s(v(m)).d(v(d)),
                };
            }
            if b(i, 11, 10) == 0 {
                // three registers of different types: long, wide, narrowing
                let op = b(i, 15, 12);
                let o = fp(if op >= 8 { 4 } else { 3 }, wide).s(v(n)).s(v(m)).d(v(d));
                return match op {
                    0b0101 | 0b1000..=0b1011 => o.acc(v(d)).acc_lat(4),  // SABAL, SMLAL, SQDMLAL, SMLSL, SQDMLSL
                    0b0100 | 0b0110 if q => o.s(v(d)),                     // ADDHN2, SUBHN2 keep the low half
                    _ => o,
                };
            }
            if b(i, 20, 17) == 0b1000 && b(i, 11, 10) == 2 {
                // two-register miscellaneous
                let op = b(i, 16, 12);
                return match op {
                    0b00110 => vec(3).acc_lat(3).s(v(n)).acc(v(d)).d(v(d)),        // SADALP, UADALP
                    0b10010 | 0b10100 => { let o = fp(3, wide).s(v(n)).d(v(d)); if q { o.s(v(d)) } else { o } } // XTN, SQXTN
                    0b11111 if u == 1 && b(i, 23, 23) == 1 => fsqrt(b(i, 22, 22) == 1, lanes).s(v(n)).d(v(d)),
                    op if op >= 0b11000 || (op >= 0b01100 && b(i, 23, 23) == 1) => vec(4).s(v(n)).d(v(d)),
                    _ => vec(3).s(v(n)).d(v(d)),
                };
            }
            if b(i, 20, 17) == 0b1100 && b(i, 11, 10) == 2 { return vec(4).s(v(n)).d(v(d)); } // across lanes
            return vec(3).s(v(n)).s(v(m)).d(v(d));
        }
        // copy: DUP, INS, SMOV, UMOV
        if b(i, 23, 21) == 0 && b(i, 15, 15) == 0 && b(i, 10, 10) == 1 {
            return match (u, b(i, 14, 11)) {
                (0, 0b0001) => vec(3).s(x(n)).d(v(d)),
                (0, 0b0011) => fp(3, 1).s(x(n)).s(v(d)).d(v(d)),
                (0, 0b0101) | (0, 0b0111) => fp(4, 1).s(v(n)).d(x(d)),
                (1, _) => fp(3, 1).s(v(n)).s(v(d)).d(v(d)),
                _ => vec(3).s(v(n)).d(v(d)),
            };
        }
        // TBL, TBX: one register per table register
        if !scalar && u == 0 && b(i, 15, 15) == 0 && b(i, 11, 10) == 0 && b(i, 23, 22) == 0 {
            let len = b(i, 14, 13);
            let mut o = vec(3 + len as u8).s(v(m));
            for k in 0..=len { o = o.s(v(n + k)); }
            return if b(i, 12, 12) == 1 { o.s(v(d)).d(v(d)) } else { o.d(v(d)) };
        }
        // ZIP, UZP, TRN, EXT
        return vec(3).s(v(n)).s(v(m)).d(v(d));
    }
    if b(i, 27, 24) == 0b1111 {
        if b(i, 10, 10) == 1 {
            if b(i, 23, 19) == 0 {
                // modified immediate: ORR and BIC keep the other bits
                let cmode = b(i, 15, 12);
                return if cmode & 1 == 1 && cmode < 12 { vec(3).s(v(d)).d(v(d)) } else { vec(2).d(v(d)) };
            }
            // shift by immediate
            let op = b(i, 15, 11);
            return match op {
                0b00010 | 0b00110 => vec(3).acc_lat(3).s(v(n)).acc(v(d)).d(v(d)),  // SSRA, SRSRA
                0b01000 | 0b01010 if u == 1 => vec(3).s(v(n)).s(v(d)).d(v(d)),       // SRI, SLI
                0b10000..=0b10011 => { let o = fp(3, wide).s(v(n)).d(v(d)); if q { o.s(v(d)) } else { o } } // narrowing
                0b10100 => fp(3, wide).s(v(n)).d(v(d)),                               // SSHLL, USHLL
                0b11100 | 0b11111 => vec(4).s(v(n)).d(v(d)),                          // fixed-point conversions
                _ => vec(3).s(v(n)).d(v(d)),
            };
        }
        // by element: Vm is 4 bits for 16-bit elements
        let mm = if b(i, 23, 22) == 1 { b(i, 19, 16) } else { b(i, 20, 16) };
        let op = b(i, 15, 12);
        return match op {
            0b0001 | 0b0101 => vec(8).acc_lat(4).s(v(n)).s(v(mm)).acc(v(d)).d(v(d)),        // FMLA, FMLS
            0b0000 | 0b0100 if u == 1 => vec(4).acc_lat(4).s(v(n)).s(v(mm)).acc(v(d)).d(v(d)), // MLA, MLS
            0b0010 | 0b0011 | 0b0110 | 0b0111 => fp(4, wide).acc_lat(4).s(v(n)).s(v(mm)).acc(v(d)).d(v(d)), // SMLAL...
            0b1010 | 0b1011 => fp(4, wide).s(v(n)).s(v(mm)).d(v(d)),                         // SMULL, SQDMULL
            _ => vec(4).s(v(n)).s(v(mm)).d(v(d)),
        };
    }
    fp(4, lanes).s(v(n)).s(v(m)).d(v(d))
}

// ---------------------------------------------------------------------------- the core

/// A memory access an instruction made (noted by `Cpu::load`/`store` and their slow paths).
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Access {
    pub va: u64,
    pub pa: u64,
    pub size: u64,
    pub write: bool,
    /// guest RAM (cached), not a device
    pub ram: bool,
}

#[derive(Clone, Copy, Default)]
struct Stream {
    last: u64,
    stride: i64,
    conf: u8,
    used: u64,
}

/// One core's model (`Cpu::timing`): its pipeline, predictor, TLBs and prefetcher; its caches are
/// in the shared `Cluster`.
pub struct Core {
    cl: Shared,
    st: State,
}

struct State {
    id: usize,
    p: Params,
    /// cycle of the last issue, and how many instructions issued in it with which units
    cyc: u64,
    slot: u8,
    used: Units,
    /// per register: the cycle its value is ready, for an accumulate, and whether a load gave it
    ready: [u64; NREG],
    acc_ready: [u64; NREG],
    from_mem: [bool; NREG],
    mac_free: u64,
    div_free: u64,
    fpds_free: u64,
    ldst_free: u64,
    fetch_ready: u64,
    fetch_line: u64,
    fetch_page: u64,
    fills: Vec<u64>,
    /// when each prefetch slot is free again
    pf: Vec<u64>,
    streams: [Stream; 4],
    bp: Predictor,
    tlb: Tlbs,
    /// virtual ns already put into `instret`
    ns_out: u64,
    acc: [Access; 8],
    nacc: usize,
    /// the physical address the current instruction was fetched from
    fetch_pa: u64,
    /// decoded instructions by address (checked against the instruction word)
    ops: Vec<(u64, u32, Op)>,
    /// the last data page translated, its exception level and address space: a repeat skips the
    /// micro-TLB search
    last_page: (u64, u8, u32),
    /// the last data line found in this core's L1: (line, slot, the cache's `gen` then)
    last_line: (u64, usize, u64),
    stats: Stats,
}

/// Decoded instructions kept per core (direct-mapped on the address)
const OPS: usize = 8192;

impl Core {
    pub fn new(id: usize, cl: Shared) -> Box<Core> {
        let p = cl.params();
        let st = State {
            id, cyc: 0, slot: 0, used: ZERO, ready: [0; NREG], acc_ready: [0; NREG], from_mem: [false; NREG],
            mac_free: 0, div_free: 0, fpds_free: 0, ldst_free: 0, fetch_ready: 0, fetch_line: u64::MAX, fetch_page: u64::MAX,
            fills: vec![0; p.fill_buffers.max(1)], pf: vec![0; p.prefetch_slots.max(1)], streams: [Stream::default(); 4], bp: Predictor::new(), tlb: Tlbs::new(&p),
            ns_out: 0, acc: [Access::default(); 8], nacc: 0, fetch_pa: 0, stats: Stats::default(),
            ops: vec![(u64::MAX, 0, Op::alu(1)); OPS], last_page: (u64::MAX, 0, 0), last_line: (u64::MAX, 0, 0), p,
        };
        Box::new(Core { cl, st })
    }

    pub fn stats(&self) -> Stats { Stats { cycles: self.st.cyc, ..self.st.stats } }
    pub fn params(&self) -> &Params { &self.st.p }
    pub fn cluster(&self) -> &Shared { &self.cl }

    /// Start counting again (the caches, predictors and TLBs stay warm).
    pub fn reset_stats(&mut self) {
        self.st.stats = Stats::default();
        // cycles count from here: shift the core's own clock domain
        let c = self.st.cyc;
        self.st.cyc = 0;
        self.st.ns_out = 0;
        let back = |v: &mut u64| *v = v.saturating_sub(c);
        for r in self.st.ready.iter_mut().chain(self.st.acc_ready.iter_mut()).chain(self.st.fills.iter_mut()).chain(self.st.pf.iter_mut()) { back(r); }
        for r in [&mut self.st.mac_free, &mut self.st.div_free, &mut self.st.fpds_free, &mut self.st.ldst_free, &mut self.st.fetch_ready] { back(r); }
        // SAFETY: `Shared`
        let cl = unsafe { self.cl.get() };
        let id = self.st.id;
        for r in cl.l1d[id].ready.iter_mut().chain(cl.l1i[id].ready.iter_mut()) { back(r); }
    }

    #[inline]
    pub(crate) fn note(&mut self, a: Access) {
        let s = &mut self.st;
        if s.nacc > 0 {
            let l = &mut s.acc[s.nacc - 1];
            // the next bytes of the same access (an unaligned or page-crossing one, byte by byte)
            if l.write == a.write && l.ram == a.ram && a.pa == l.pa + l.size { l.size += a.size; return; }
        }
        if s.nacc < s.acc.len() { s.acc[s.nacc] = a; s.nacc += 1; }
    }

    #[inline]
    pub(crate) fn note_fetch(&mut self, pa: u64) { self.st.fetch_pa = pa; }

    /// A TLBI: everything (`u64::MAX`) or one page's entries, in every address space; the walk
    /// cache goes either way.
    pub(crate) fn tlb_invalidate(&mut self, va: u64) {
        let t = &mut self.st.tlb;
        if va == u64::MAX { self.st.last_page = (u64::MAX, 0, 0); return t.flush(); }
        for e in t.micro.iter_mut().flatten().chain(t.main.iter_mut()).chain(t.blocks.iter_mut()) {
            if e.key == (va >> e.shift) + 1 { *e = TLB_EMPTY; }
        }
        t.walk.fill((u64::MAX, 0));
        self.st.last_page = (u64::MAX, 0, 0);
    }
}

impl State {
    /// The ns of virtual time in which the cycle count moved since the last call.
    fn emit(&mut self) -> u64 {
        let ns = if self.p.mhz == 1000 { self.cyc } else { self.cyc * 1000 / self.p.mhz as u64 };
        let d = ns.saturating_sub(self.ns_out);
        self.ns_out = self.ns_out.max(ns);
        d
    }

    /// Absolute virtual ns of this core's cycle `c`, given that `now_ns` is that of `self.cyc`.
    fn abs_ns(&self, c: u64, now_ns: u64) -> u64 { now_ns + c.saturating_sub(self.cyc) * 1000 / self.p.mhz as u64 }

    fn exception(&mut self) {
        self.stats.exceptions += 1;
        let t = self.cyc.max(self.fetch_ready) + self.p.exception;
        self.cyc = t;
        self.slot = 2;
        self.fetch_ready = t;
        self.fetch_line = u64::MAX;
    }

    /// An L1 miss for `line` asked of the L2 at cycle `start`: the cycles until its data is there.
    fn lower(&mut self, cl: &mut Cluster, line: u64, start: u64, now_ns: u64) -> u64 {
        self.stats.l2_access += 1;
        // a line another core holds modified comes from that core (about an L2 hit), which keeps
        // a clean copy: its next store then takes the line from this core again (`line`). Looked
        // at before the L2, which usually holds the line too (every fill goes through it)
        let id = self.id;
        for (j, c) in cl.l1d.iter_mut().enumerate() {
            if j == id { continue; }
            if let Some(s) = c.find(line) {
                if c.flags[s] & DIRTY != 0 {
                    c.flags[s] &= !DIRTY;
                    if let Some(s) = cl.l2.find(line) {
                        cl.l2.touch(s);
                        cl.l2.flags[s] |= DIRTY;
                    } else {
                        let (_, ev) = cl.l2.insert(line, 0, DIRTY);
                        if ev.is_some() { self.writeback(cl, start, now_ns); }
                    }
                    return self.p.l2_hit;
                }
            }
        }
        if let Some(s) = cl.l2.find(line) {
            cl.l2.touch(s);
            return self.p.l2_hit;
        }
        self.stats.l2_miss += 1;
        self.stats.dram_bytes += LINE;
        let t = self.abs_ns(start, now_ns);
        let wait = cl.dram.request(t, LINE);
        let (_, ev) = cl.l2.insert(line, 0, 0);
        if ev.is_some() { self.writeback(cl, start, now_ns); }
        self.p.l2_hit + self.p.ns_to_cycles(self.p.dram_ns + wait)
    }

    /// A modified line leaves the L2: it takes DRAM bandwidth, nobody waits for it.
    fn writeback(&mut self, cl: &mut Cluster, start: u64, now_ns: u64) {
        self.stats.dram_bytes += LINE;
        let t = self.abs_ns(start, now_ns);
        cl.dram.request(t, LINE);
    }

    /// Put `line` in this core's L1 data cache; a modified line it evicts goes to the L2.
    fn l1d_insert(&mut self, cl: &mut Cluster, line: u64, ready: u64, flags: u8, start: u64, now_ns: u64) {
        let (_, ev) = cl.l1d[self.id].insert(line, ready, flags);
        if let Some(e) = ev {
            match cl.l2.find(e) {
                Some(s) => { cl.l2.flags[s] |= DIRTY; cl.l2.touch(s); }
                None => { let (_, ev2) = cl.l2.insert(e, 0, DIRTY); if ev2.is_some() { self.writeback(cl, start, now_ns); } }
            }
        }
    }

    /// A free line-fill buffer at `t`, or the earliest one with when it frees.
    fn fill_buffer(&self, t: u64) -> (usize, u64) {
        let (k, &f) = self.fills.iter().enumerate().min_by_key(|(_, f)| **f).unwrap();
        (k, f.max(t))
    }

    /// Fetch `line` ahead (a prefetch) if a fill buffer is free at `t`.
    fn prefetch(&mut self, cl: &mut Cluster, line: u64, t: u64, now_ns: u64) {
        if cl.l1d[self.id].find(line).is_some() { return; }
        let Some(k) = self.pf.iter().position(|&f| f <= t) else { return };
        let ready = t + self.lower(cl, line, t, now_ns);
        self.pf[k] = ready;
        self.stats.prefetches += 1;
        self.l1d_insert(cl, line, ready, PREFETCHED, t, now_ns);
    }

    /// The stride prefetcher sees a demand miss on `line`.
    fn train(&mut self, cl: &mut Cluster, line: u64, t: u64, now_ns: u64) {
        let clock = self.stats.l1d_miss;
        if let Some(k) = self.streams.iter().position(|s| s.conf > 0 && s.stride != 0 && line.wrapping_sub(s.last) as i64 == s.stride) {
            let s = &mut self.streams[k];
            s.conf = (s.conf + 1).min(3);
            s.last = line;
            s.used = clock;
            let (stride, conf) = (s.stride, s.conf);
            if conf >= 2 {
                for k in 1..=self.p.prefetch_depth as i64 {
                    // a descending stream stops at address 0
                    if let Some(next) = line.checked_add_signed(stride * k) { self.prefetch(cl, next, t, now_ns); }
                }
            }
            return;
        }
        if let Some(s) = self.streams.iter_mut().find(|s| { let d = line.wrapping_sub(s.last) as i64; s.used != 0 && d != 0 && d.abs() <= 4 }) {
            s.stride = line.wrapping_sub(s.last) as i64;
            s.conf = 1;
            s.last = line;
            s.used = clock;
            return;
        }
        let s = self.streams.iter_mut().min_by_key(|s| s.used).unwrap();
        *s = Stream { last: line, stride: 0, conf: 0, used: clock.max(1) };
    }

    /// A demand hit on a prefetched line: keep the stream `prefetch_depth` lines ahead.
    fn advance(&mut self, cl: &mut Cluster, line: u64, t: u64, now_ns: u64) {
        let depth = self.p.prefetch_depth as i64;
        if let Some(s) = self.streams.iter_mut().find(|s| s.conf >= 2 && s.stride != 0 && {
            let d = line.wrapping_sub(s.last) as i64;
            d.signum() == s.stride.signum() && d.abs() <= depth * s.stride.abs()
        }) {
            s.last = line;
            s.used = self.stats.l1d_miss.max(1);
            if let Some(next) = line.checked_add_signed(s.stride * depth) { self.prefetch(cl, next, t, now_ns); }
        }
    }

    /// One line of a data access at cycle `t`: when its data is there.
    fn line(&mut self, cl: &mut Cluster, line: u64, t: u64, write: bool, now_ns: u64) -> u64 {
        self.stats.l1d_access += 1;
        let id = self.id;
        let c = &cl.l1d[id];
        let found = if self.last_line.0 == line && self.last_line.2 == c.gen { Some(self.last_line.1) } else { c.find(line) };
        // a store takes the line from the other cores, unless it is modified here already (then
        // no other core has it)
        if write && found.is_none_or(|s| c.flags[s] & DIRTY == 0) {
            for (j, o) in cl.l1d.iter_mut().enumerate() { if j != id { o.remove(line); } }
        }
        if let Some(s) = found {
            let c = &mut cl.l1d[id];
            c.touch(s);
            self.last_line = (line, s, c.gen);
            let (ready, flags) = (c.ready[s], c.flags[s]);
            c.flags[s] = (flags & !PREFETCHED) | if write { DIRTY } else { 0 };
            if flags & PREFETCHED != 0 { self.advance(cl, line, t, now_ns); }
            return ready;
        }
        self.stats.l1d_miss += 1;
        let (k, at) = self.fill_buffer(t);
        // no fill buffer free: the load/store unit waits for one
        if at > t { self.ldst_free = self.ldst_free.max(at); }
        let ready = at + self.lower(cl, line, at, now_ns);
        self.fills[k] = ready;
        self.l1d_insert(cl, line, ready, if write { DIRTY } else { 0 }, at, now_ns);
        self.train(cl, line, at, now_ns);
        ready
    }

    /// The translation of `va` for an access at cycle `t`: the cycles it adds.
    #[allow(clippy::too_many_arguments)]
    fn translate(&mut self, cl: &mut Cluster, cpu: &mut Cpu, bus: &mut dyn Bus, va: u64, el: u8, fetch: bool, t: u64, now_ns: u64) -> u64 {
        let regime = el.max(1);
        if cpu.sctlr[regime as usize] & 1 == 0 { return 0; }
        let asid = if regime == 1 { cpu.asid() as u32 } else { GLOBAL };
        let k = fetch as usize;
        if !fetch && self.last_page == (va >> 12, regime, asid) { return 0; }
        if self.tlb.micro_hit(k, va, asid) {
            if !fetch { self.last_page = (va >> 12, regime, asid); }
            return 0;
        }
        self.stats.utlb_miss += 1;
        if self.tlb.main_hit(va, asid).is_some() {
            self.tlb.fill(k, va, asid, 12, false);
            return self.p.utlb_miss;
        }
        // a walk of the guest's tables (read-only; the access itself already translated)
        self.stats.tlb_walks += 1;
        cpu.walk_n = 0;
        let w = cpu.walk(bus, va, regime);
        let (global, shift) = match w { Ok((_, _, _, ng, shift)) => (!ng || regime != 1, shift as u8), Err(_) => (false, 12) };
        let mut cost = self.p.utlb_miss;
        let n = cpu.walk_n as usize;
        for j in 0..n {
            let d = cpu.walk_trace[j];
            if j + 1 < n && self.tlb.walk_cached(d) { cost += 1; continue; }
            cost += self.lower(cl, d / LINE, t + cost, now_ns);
        }
        self.tlb.fill(k, va, if global { GLOBAL } else { asid }, shift, true);
        if !fetch { self.last_page = (va >> 12, regime, asid); }
        cost
    }

    /// The instruction at `pc` (physical `fetch_pa`) reaches the pipeline.
    #[allow(clippy::too_many_arguments)]
    fn fetch(&mut self, cl: &mut Cluster, cpu: &mut Cpu, bus: &mut dyn Bus, pc: u64, el: u8, now_ns: u64) {
        let line = self.fetch_pa / LINE;
        if line == self.fetch_line { return; }
        self.fetch_line = line;
        let mut start = self.cyc;
        if pc >> 12 != self.fetch_page {
            self.fetch_page = pc >> 12;
            start += self.translate(cl, cpu, bus, pc, el, true, start, now_ns);
        }
        self.stats.l1i_access += 1;
        let id = self.id;
        let ready = match cl.l1i[id].find(line) {
            Some(s) => { cl.l1i[id].touch(s); cl.l1i[id].ready[s] }
            None => {
                self.stats.l1i_miss += 1;
                let r = start + self.lower(cl, line, start, now_ns);
                cl.l1i[id].insert(line, r, 0);
                r
            }
        };
        // the next line follows (sequential prefetch)
        if cl.l1i[id].find(line + 1).is_none() {
            let r = start + self.lower(cl, line + 1, start, now_ns);
            cl.l1i[id].insert(line + 1, r, 0);
        }
        self.fetch_ready = self.fetch_ready.max(ready).max(start);
    }

    /// Charge the instruction `insn` at `pc` that just ran (to `npc`); `el` was its exception level.
    #[allow(clippy::too_many_arguments)]
    fn retire(&mut self, cl: &mut Cluster, cpu: &mut Cpu, bus: &mut dyn Bus, pc: u64, insn: u32, npc: u64, el: u8, now_ns: u64) {
        let slot = &mut self.ops[(pc >> 2) as usize & (OPS - 1)];
        if slot.0 != pc || slot.1 != insn { *slot = (pc, insn, classify(insn)); }
        let op = slot.2;
        self.stats.retired += 1;
        self.fetch(cl, cpu, bus, pc, el, now_ns);
        // the earliest cycle: with the one before if there is room, else the next
        let mut t = if self.slot == 0 || (self.slot < 2 && self.used.fits(op.u)) { self.cyc } else { self.cyc + 1 };
        let t0 = t;
        t = t.max(self.fetch_ready);
        self.stats.stall_fetch += t - t0;
        let t1 = t;
        let mut mem = false;
        for &r in &op.src[..op.nsrc as usize] {
            if self.ready[r as usize] > t { t = self.ready[r as usize]; mem = self.from_mem[r as usize]; }
        }
        if op.acc != NONE && self.acc_ready[op.acc as usize] > t { t = self.acc_ready[op.acc as usize]; mem = self.from_mem[op.acc as usize]; }
        if mem { self.stats.stall_mem += t - t1; } else { self.stats.stall_dep += t - t1; }
        let t2 = t;
        if op.u.mac > 0 { t = t.max(self.mac_free); }
        if op.u.div > 0 { t = t.max(self.div_free); }
        if op.u.fpds > 0 { t = t.max(self.fpds_free); }
        if op.u.ldst > 0 { t = t.max(self.ldst_free); }
        self.stats.stall_unit += t - t2;
        // barriers wait for the memory system
        if matches!(op.kind, Kind::Dmb | Kind::Dsb) {
            let t3 = t;
            let drained = self.fills.iter().copied().max().unwrap_or(0).max(self.ldst_free);
            t = t.max(drained) + if op.kind == Kind::Dmb { self.p.dmb } else { self.p.dsb };
            self.stats.stall_mem += t - t3;
        }
        // memory
        let mut result = t + op.lat as u64;
        let n = self.nacc;
        self.nacc = 0;
        match op.kind {
            Kind::Load | Kind::Store => {
                for k in 0..n {
                    let a = self.acc[k];
                    let start = t + self.translate(cl, cpu, bus, a.va, el, false, t, now_ns);
                    if !a.ram {
                        if a.write {
                            self.ldst_free = self.ldst_free.max(start + self.p.device_write);
                        } else {
                            let r = start + self.p.ns_to_cycles(self.p.device_read_ns);
                            self.ldst_free = self.ldst_free.max(r);
                            result = result.max(r);
                        }
                        continue;
                    }
                    let (first, last) = (a.pa / LINE, (a.pa + a.size.max(1) - 1) / LINE);
                    for line in first..=last {
                        let r = self.line(cl, line, start, a.write, now_ns);
                        if !a.write { result = result.max(r + 1).max(start + op.lat as u64); }
                    }
                }
            }
            Kind::Zva => {
                // the line is written whole: no read of it
                if let Some(a) = (n > 0).then(|| self.acc[0]).filter(|a| a.ram) {
                    let line = a.pa / LINE;
                    self.stats.l1d_access += 1;
                    let id = self.id;
                    for (j, c) in cl.l1d.iter_mut().enumerate() { if j != id { c.remove(line); } }
                    match cl.l1d[id].find(line) {
                        Some(s) => { cl.l1d[id].flags[s] |= DIRTY; cl.l1d[id].touch(s); }
                        None => self.l1d_insert(cl, line, t + 1, DIRTY, t, now_ns),
                    }
                }
            }
            Kind::Prefetch => {
                if let Some(va) = prefetch_address(cpu, insn, pc) {
                    let regime = el.max(1);
                    let mmu = cpu.sctlr[regime as usize] & 1 != 0;
                    let pa = if mmu { cpu.translate(bus, va, crate::mmu::Access::Read).ok() } else { Some(va) };
                    if let Some(pa) = pa.filter(|pa| pa.wrapping_sub(cpu.ram_base) < cpu.ram_len) {
                        self.prefetch(cl, pa / LINE, t, now_ns);
                    }
                }
            }
            _ => {}
        }
        // units
        let busy = op.busy.max(1) as u64;
        if op.u.mac > 0 { self.mac_free = t + busy; }
        if op.u.div > 0 { self.div_free = t + busy; }
        if op.u.fpds > 0 { self.fpds_free = t + busy; }
        if op.u.ldst > 0 { self.ldst_free = self.ldst_free.max(t + busy); }
        // results
        let load = op.kind == Kind::Load;
        let acc_at = if op.acc_lat > 0 { t + op.acc_lat as u64 } else { result };
        for &r in &op.dst[..op.ndst as usize] {
            self.ready[r as usize] = result;
            self.acc_ready[r as usize] = acc_at;
            self.from_mem[r as usize] = load;
        }
        if op.wb != NONE {
            self.ready[op.wb as usize] = t + 1;
            self.acc_ready[op.wb as usize] = t + 1;
            self.from_mem[op.wb as usize] = false;
        }
        // branches
        let taken = npc != pc.wrapping_add(4);
        let right = match op.br {
            Br::No => true,
            Br::Direct => true,
            Br::Call => { self.bp.call(pc.wrapping_add(4)); true }
            Br::Cond => {
                // the offset's sign: imm14 of TBZ/TBNZ, imm19 of B.cond, CBZ/CBNZ
                let backward = if b(insn, 30, 25) == 0b011011 { b(insn, 18, 18) == 1 } else { b(insn, 23, 23) == 1 };
                self.bp.cond(pc, taken, backward)
            }
            Br::Indirect => self.bp.indirect(pc, npc),
            Br::IndCall => { self.bp.call(pc.wrapping_add(4)); self.bp.indirect(pc, npc) }
            Br::Ret => self.bp.ret(npc),
            Br::Eret => { self.fetch_ready = self.fetch_ready.max(t + self.p.exception); true }
        };
        if op.br != Br::No && op.br != Br::Eret {
            self.stats.branches += 1;
            if !right {
                self.stats.mispredicts += 1;
                self.fetch_ready = self.fetch_ready.max(t + 1 + self.p.mispredict);
            }
        }
        if op.kind == Kind::Isb { self.fetch_ready = self.fetch_ready.max(t + self.p.isb); }
        // issue
        if t == self.cyc && self.slot > 0 {
            self.slot += 1;
            self.used = self.used.add(op.u);
            self.stats.dual_issued += 1;
        } else {
            self.cyc = t;
            self.slot = 1;
            self.used = op.u;
        }
    }
}

/// The address a PRFM at `pc` names (immediate, register-offset and literal forms).
fn prefetch_address(cpu: &Cpu, i: u32, pc: u64) -> Option<u64> {
    let n = b(i, 9, 5);
    let base = || cpu.xsp(n);
    if b(i, 29, 27) == 0b011 {
        let imm = ((b(i, 23, 5) as i64) << 45 >> 43) as u64;
        return Some(pc.wrapping_add(imm));
    }
    if b(i, 24, 24) == 1 { return Some(base().wrapping_add((b(i, 21, 10) as u64) << 3)); }
    if b(i, 21, 21) == 0 { return Some(base().wrapping_add(((b(i, 20, 12) as i64) << 55 >> 55) as u64)); }
    if b(i, 11, 10) == 2 {
        let m = cpu.xr(b(i, 20, 16));
        let s = if b(i, 12, 12) == 1 { 3 } else { 0 };
        let off = match b(i, 15, 13) { 2 => m as u32 as u64, 6 => m as u32 as i32 as i64 as u64, _ => m };
        return Some(base().wrapping_add(off << s));
    }
    None
}

impl Cpu {
    /// Give this core a timing model (core `id` of `cluster`): from now on the interpreter runs
    /// it (the JIT is bypassed) and charges every instruction its modelled time.
    pub fn enable_timing(&mut self, id: usize, cluster: Shared) {
        // the cluster is shared without a lock: its cores must take turns on one thread
        assert!(!self.mt, "the timing model needs the cores on one thread");
        self.timing = Some(Core::new(id, cluster));
    }

    /// One instruction under the model: run it, then charge it.
    pub(crate) fn exec_timed(&mut self, bus: &mut dyn Bus) -> Result<(), emu_core::Trap> {
        let (pc, el, i0) = (self.pc, self.el, self.instret);
        let r = self.exec_plain(bus);
        let retired = self.instret != i0;
        self.instret = i0;
        let now_ns = self.now_ns();
        let mut core = self.timing.take().expect("a timing model");
        let ns = {
            let Core { cl, st } = &mut *core;
            if retired {
                // SAFETY: `Shared`
                let g = unsafe { cl.get() };
                st.retire(g, self, bus, pc, self.cur_insn, self.pc, el, now_ns);
            } else {
                st.nacc = 0;
                if matches!(r, Err(emu_core::Trap::Exception(..))) { st.exception(); }
            }
            st.emit()
        };
        self.timing = Some(core);
        self.instret += ns;
        r
    }

    /// An interrupt was taken: its cost.
    pub(crate) fn timing_exception(&mut self) {
        if let Some(t) = self.timing.as_deref_mut() {
            t.st.exception();
            let ns = t.st.emit();
            self.instret += ns;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classify_reads_and_writes_the_right_registers() {
        // add x0, x1, x2
        let o = classify(0x8b02_0020);
        assert_eq!((o.kind, &o.src[..o.nsrc as usize], &o.dst[..o.ndst as usize], o.lat), (Kind::Alu, &[1u8, 2][..], &[0u8][..], 1));
        // add x0, x1, x2, lsl #3: a shifted operand
        assert_eq!(classify(0x8b02_0c20).lat, 2);
        // ldr x3, [x4, #8]
        let o = classify(0xf940_0483);
        assert_eq!((o.kind, &o.src[..o.nsrc as usize], &o.dst[..o.ndst as usize], o.lat), (Kind::Load, &[4u8][..], &[3u8][..], 3));
        // ldp x0, x1, [sp], #16: a pair, SP written back
        let o = classify(0xa8c1_07e0);
        assert_eq!((o.kind, &o.dst[..o.ndst as usize], o.wb, o.busy), (Kind::Load, &[0u8, 1][..], 31, 2));
        // str w5, [x6]
        let o = classify(0xb900_00c5);
        assert_eq!((o.kind, &o.src[..o.nsrc as usize]), (Kind::Store, &[5u8, 6][..]));
        // b.ne / cbz x0 / bl / ret
        assert_eq!(classify(0x5400_0041).br, Br::Cond);
        assert_eq!(classify(0xb400_0040).br, Br::Cond);
        assert_eq!(classify(0x9400_0010).br, Br::Call);
        assert_eq!(classify(0xd65f_03c0).br, Br::Ret);
        // subs x0, x0, #1 sets the flags; cmp reads x0
        let o = classify(0xf100_0400);
        assert_eq!(&o.dst[..o.ndst as usize], &[0u8, FL][..]);
        // mul x0, x1, x2 (madd with xzr): the multiplier
        let o = classify(0x9b02_7c20);
        assert_eq!((o.u, o.lat), (MAC, 4));
        // fmla v0.4s, v1.4s, v2.4s: both lanes, 8 cycles, the accumulator after 4
        let o = classify(0x4e22_cc20);
        assert_eq!((o.u.fp, o.lat, o.acc_lat, o.acc), (2, 8, 4, 32));
        // fadd s0, s1, s2: one lane
        let o = classify(0x1e22_2820);
        assert_eq!((o.u.fp, o.lat), (1, 4));
        // ld1 {v0.16b, v1.16b}, [x0], #32
        let o = classify(0x4cdf_a000);
        assert_eq!((o.kind, &o.dst[..o.ndst as usize], o.wb, o.lat), (Kind::Load, &[32u8, 33][..], 0, 5));
        // smlal v0.4s, v1.4h, v2.4h: a long multiply-accumulate
        let o = classify(0x0e62_8020);
        assert_eq!((o.u.fp, o.acc), (2, 32));
        // sdiv w0, w1, w2
        let o = classify(0x1ac2_0c20);
        assert_eq!((o.u, o.lat, o.busy), (DIV, DIV_W, DIV_W));
        // dmb ish, dc zva x0, prfm pldl1keep, [x0]
        assert_eq!(classify(0xd503_3bbf).kind, Kind::Dmb);
        assert_eq!(classify(0xd50b_7420).kind, Kind::Zva);
        assert_eq!(classify(0xf980_0000).kind, Kind::Prefetch);
    }

    #[test]
    fn a_cache_keeps_the_most_recent_lines_of_a_set() {
        let mut c = Cache::new(Geom { sets: 2, ways: 2 });
        // lines 0, 2, 4 share set 0
        c.insert(0, 0, 0);
        c.insert(2, 0, DIRTY);
        let s = c.find(0).unwrap();
        c.touch(s);
        // 4 evicts 2 (least recent), which was dirty
        assert_eq!(c.insert(4, 0, 0).1, Some(2));
        assert!(c.find(0).is_some() && c.find(4).is_some() && c.find(2).is_none());
    }

    #[test]
    fn dram_bandwidth_queues_what_does_not_fit() {
        let mut d = Dram::new(1000); // 1 GB/s: 256 bytes per 256 ns bucket
        assert_eq!(d.request(0, 64), 0);
        for _ in 0..3 { assert_eq!(d.request(10, 64), 0); }
        // the bucket is full: the next line waits for the next one
        assert_eq!(d.request(10, 64), BUCKET_NS - 10);
    }

    #[test]
    fn a_store_takes_the_line_back_from_a_core_that_read_it() {
        let cl = Cluster::new(Params::cortex_a53(1000), 2);
        let (mut a, mut b) = (Core::new(0, cl.clone()), Core::new(1, cl.clone()));
        // SAFETY: one thread, and this is the only borrow
        let c = unsafe { cl.get() };
        let x = 0x40;
        a.st.line(c, x, 0, true, 0); // A writes the line: modified in A's L1 (and in the L2)
        b.st.line(c, x, 1000, false, 0); // B reads it: from A, which keeps a clean copy
        a.st.line(c, x, 2000, true, 0); // A writes again: B's copy goes
        let misses = b.st.stats.l1d_miss;
        b.st.line(c, x, 3000, false, 0);
        assert_eq!(b.st.stats.l1d_miss, misses + 1, "B reads the line again, not its stale copy");
    }

    #[test]
    fn a_descending_stream_stops_at_address_zero() {
        let cl = Cluster::new(Params::cortex_a53(1000), 1);
        let mut a = Core::new(0, cl.clone());
        // SAFETY: one thread, and this is the only borrow
        let c = unsafe { cl.get() };
        for (k, line) in (0..8u64).rev().enumerate() { a.st.line(c, line, 1000 * k as u64, false, 0); }
        assert!(a.st.stats.prefetches > 0, "the stream was seen");
    }

    #[test]
    fn gshare_learns_a_loop_branch() {
        let mut p = Predictor::new();
        let mut wrong = 0;
        for _ in 0..50 {
            // taken 7 times, then not
            for k in 0..8 { if !p.cond(0x1000, k < 7, true) { wrong += 1; } }
        }
        // the history learns the exit after a few rounds
        assert!(wrong < 30, "{wrong} mispredictions");
    }
}
