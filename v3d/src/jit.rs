//! The QPU shader JIT: runs of V3D 4.2 instructions become blocks of the shared `simd_jit` IR
//! (16-lane vectors and lane masks), compiled to AArch64 NEON natively and to WebAssembly SIMD
//! in the browser.
//!
//! A block is a run of ALU instructions, lowered exactly as `Thread::alu`
//! runs them (operands read first, uniform signals, add then mul writes, flag pushes and
//! updates, result signals, and the one-instruction delay of SFU results to r4 and of
//! `ldvary`'s C coefficient to r5). The thread's state maps onto the block's:
//! - registers: rf0..63, r0..r5, the MULTOP carry (`qpu::Regs`); flags A and B;
//! - args (words for every lane, fetched before the block runs): the thread index, the link
//!   register, the barrier id, then each uniform the block reads, in stream order (`ldunif`,
//!   `ldunifrf`, `wrtmuc`, TLBU/TMUAU writes): the stream pointer moves past them afterwards;
//! - inputs (vectors, fetched before): the lanes' fragment coordinates, then in order each
//!   `ldvary` (its value and C coefficient: `Env::ldvary` reads only the lanes' positions and
//!   its own count) and each `ldtmu` (results already queued by requests before the block);
//! - outputs: the values of writes nothing later in the block reads (TMU, TLB, VPM stores, other
//!   magic registers), replayed in order after the block through `Thread::write_reg`, the
//!   interpreter's own code, with the uniform pointer where it would have been.
//!
//! A block may have one thread switch (`thrsw`) and then ends at its second delay slot (where
//! the program may end: the interpreter's bookkeeping of thread switches is done after the
//! block). A branch ends a block with its three delay slots, if they fit: flag A at the branch
//! is kept in flag 2, and the branch (and a reload of the uniform stream) is decided after the
//! block. A block ends before an instruction it cannot take (the 16-bit-pair ops, `ldvpm`,
//! `setmsf`, rotation by r5, `ldtlb`, `ldunifa`, writes to UNIFA or the barrier), and before an
//! `ldtmu` whose request was made in the block itself. It starts only where the interpreter has
//! nothing pending (no branch delay slots, no delayed write, not in a final thread switch's
//! delay slots).

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock, RwLock};

use simd_jit::{Bin, Builder, Id, SOp, Un};

use crate::qpu::{add_op_num_src, mul_op_num_src, AddOp, AluInst, BranchInst, Cond, Inst, MulOp, Pack, Pf, Uf, Unpack, LANES, R_ACC, R_RTOP, SMALL_IMM, V};

pub const ARG_TIDX: u16 = 0;
pub const ARG_LR: u16 = 1;
pub const ARG_BARRIER: u16 = 2;
pub const ARG_UNIF: u16 = 3;
pub const IN_FX: u16 = 0;
pub const IN_FY: u16 = 1;
pub const IN_XCD: u16 = 2;
pub const IN_YCD: u16 = 3;
pub const IN_DYN: u16 = 4;

/// Longest block (instructions).
const MAX_INSNS: usize = 512;
/// Shortest block worth running as code.
const MIN_INSNS: usize = 2;

/// What an input slot (from `IN_DYN` on) holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InKind {
    /// an `ldvary`: its value, then (next slot) its C coefficient
    Vary,
    /// an `ldtmu`: the next queued TMU result
    Tmu,
}

/// A write the block leaves to the interpreter's code, in order.
#[derive(Clone, Copy, Debug)]
pub enum Act {
    /// `write_reg(waddr, magic, outputs[v], mask)` with the uniform pointer `unif` uniforms in
    /// (mask: the lanes of `outputs[mask]` that are not zero, or all)
    Magic { waddr: u8, pack: Pack, v: u16, mask: Option<u16>, unif: u16 },
    /// `wrtmuc`: the next uniform onto the TMU config
    CfgPush { unif: u16 },
    /// a VPM store (STVPMV/STVPMD): row `vpm_out_base + addr` of each lane in the mask
    Vpm { addr: u16, val: u16, mask: Option<u16> },
    /// a delayed accumulator write made by the block's last instruction (lands at the end of the
    /// next one)
    Delayed { acc: u8, v: u16 },
}

/// A branch ending a block.
#[derive(Clone, Copy, Debug)]
pub struct Branch {
    /// its instruction in the block
    pub at: u32,
    pub br: BranchInst,
    /// the output holding lane 0 of its register (a target or uniform address from a register)
    pub target: Option<u16>,
    /// the uniform (counted from the block's first) it reloads the stream from or by
    pub unif: Option<u16>,
}

/// A compiled block.
pub struct Blk {
    pub code: simd_jit::Code,
    /// instructions it covers
    pub len: u32,
    pub nunif: u16,
    /// reads the fragment coordinates (inputs 0..4)
    pub coords: bool,
    pub ins: Vec<InKind>,
    /// input slots the front end fills (`IN_DYN` and those of `ins`)
    pub nin: u16,
    /// `ldtmu`s (queued results it needs)
    pub ntmu: usize,
    pub acts: Vec<Act>,
    /// the instruction with the thread switch signal, if any (the block ends at most two after it)
    pub thrsw: Option<u32>,
    /// the branch the block ends with (after its delay slots)
    pub branch: Option<Branch>,
    /// what the instruction after the block is (`SBC_V3D_JIT_STATS=1`)
    pub stop: String,
}

/// `SBC_V3D_JIT_STATS=1`: count block runs by what ended each block (`stop_stats`).
pub fn stats_on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var("SBC_V3D_JIT_STATS").is_ok_and(|v| v != "0"))
}
static STOPS: Mutex<Option<HashMap<String, (u64, u64)>>> = Mutex::new(None);
pub(crate) fn count_stop(b: &Blk) {
    let mut s = STOPS.lock().unwrap_or_else(|e| e.into_inner());
    let e = s.get_or_insert_with(HashMap::new).entry(b.stop.clone()).or_default();
    e.0 += 1;
    e.1 += b.len as u64;
}
/// Block runs by what ended the block: (what, runs, instructions), most runs first.
pub fn stop_stats() -> Vec<(String, u64, u64)> {
    let s = STOPS.lock().unwrap_or_else(|e| e.into_inner());
    let mut v: Vec<_> = s.iter().flat_map(|m| m.iter()).map(|(k, &(a, b))| (k.clone(), a, b)).collect();
    v.sort_by_key(|x| std::cmp::Reverse(x.1));
    v
}

/// A short description of what a block stopped at.
fn describe(i: Option<&Inst>) -> String {
    match i {
        None => String::new(),
        Some(Inst::Branch(b)) => format!("branch {b:?}"),
        Some(Inst::Invalid(_)) => "invalid".into(),
        Some(Inst::Alu(i)) => {
            let g = i.sig;
            let mut v = Vec::new();
            for (on, n) in [(g.thrsw, "thrsw"), (g.ldtmu, "ldtmu"), (g.ldvary, "ldvary"), (g.ldunifa || g.ldunifarf, "ldunifa"), (g.ldtlb || g.ldtlbu, "ldtlb"),
                            (g.rotate, "rotate"), (g.ldvpm, "ldvpm"), (g.ucb, "ucb")] { if on { v.push(n.to_string()); } }
            if matches!(i.add.op, AddOp::LdvpmvIn | AddOp::LdvpmdIn | AddOp::LdvpmvOut | AddOp::LdvpmdOut) {
                v.push(format!("(mux {} raddr_a {} raddr_b {} imm {})", i.add.a, i.raddr_a, i.raddr_b, i.sig.small_imm_b));
            }
            v.push(format!("{:?}{}", i.add.op, if i.add.magic { format!("->m{}", i.add.waddr) } else { String::new() }));
            v.push(format!("{:?}{}", i.mul.op, if i.mul.magic { format!("->m{}", i.mul.waddr) } else { String::new() }));
            v.join(" ")
        }
    }
}

impl std::fmt::Debug for Blk {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(f, "Blk({} insns, {:?})", self.len, self.code)
    }
}

/// `SBC_V3D_JIT=0` turns the JIT off; it is on where blocks become code (`simd_jit`). Tests turn
/// it off and on with `set_enabled`.
pub fn enabled() -> bool {
    static ENV: OnceLock<bool> = OnceLock::new();
    simd_jit::available() && ON.load(std::sync::atomic::Ordering::Relaxed)
        && *ENV.get_or_init(|| std::env::var("SBC_V3D_JIT").map_or(true, |v| v != "0"))
}
static ON: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);
pub fn set_enabled(on: bool) { ON.store(on, std::sync::atomic::Ordering::Relaxed); }

fn sin_pi(x: u32) -> u32 { (f32::from_bits(x) * std::f32::consts::PI).sin().to_bits() }
fn sin_fn() -> u8 {
    static K: OnceLock<u8> = OnceLock::new();
    *K.get_or_init(|| simd_jit::register(sin_pi))
}

/// In the browser, blocks are modules in the page's function table, shared with the CPU's JIT:
/// the machine tells the crate how to see that the table was reset.
#[cfg(target_arch = "wasm32")]
pub use simd_jit::set_reset_count;

/// Blocks by the instruction words they were made from: the same shader in the next job (or on
/// another render worker) gets the same code without compiling it again.
/// Blocks (or "none") by every instruction word looking for them examined, found again by the
/// first word: each render worker looks blocks up again for each job (memory is mapped anew), and
/// comparing words through the instruction cache costs much less than lowering a block again.
#[derive(Default)]
struct Cache {
    by_words: HashMap<Vec<u64>, Option<Arc<Blk>>>,
    by_first: HashMap<u64, Vec<Vec<u64>>>,
}
/// Looking up takes the read lock, so render workers look up at the same time; adding a block
/// takes the write lock (compiling happens outside both).
static CACHE: RwLock<Option<Cache>> = RwLock::new(None);
const CACHE_MAX: usize = 8192;

/// Empties the shared block cache (the random program check, between programs: in the browser
/// build its harness takes the table slots of earlier programs' blocks back).
pub(crate) fn clear_cache() {
    *CACHE.write().unwrap_or_else(|e| e.into_inner()) = None;
}

/// The block starting with the instructions `fetch(k)` gives (decoded, with their words), if
/// there is one worth running. Instructions are fetched only as far as the block reaches.
pub fn block_for(fetch: &mut dyn FnMut(usize) -> (Inst, u64)) -> Option<Arc<Blk>> {
    let first = fetch(0);
    {
        let c = CACHE.read().unwrap_or_else(|e| e.into_inner());
        if let Some(c) = c.as_ref() {
            for key in c.by_first.get(&first.1).into_iter().flatten() {
                if (1..key.len()).all(|k| fetch(k).1 == key[k]) { return c.by_words[key].clone(); }
            }
        }
    }
    let blk = make_block(&mut |k| if k == 0 { first } else { fetch(k) });
    let (key, blk) = blk;
    let mut c = CACHE.write().unwrap_or_else(|e| e.into_inner());
    let c = c.get_or_insert_with(Cache::default);
    if c.by_words.len() >= CACHE_MAX { *c = Cache::default(); }
    // (another worker may have made the same block meanwhile: everyone keeps that one)
    if let Some(b) = c.by_words.get(&key) { return b.clone(); }
    c.by_first.entry(key[0]).or_default().push(key.clone());
    c.by_words.insert(key, blk.clone());
    blk
}

/// `block_for` without the cache: the block, and the words of every instruction looked at.
fn make_block(fetch: &mut dyn FnMut(usize) -> (Inst, u64)) -> (Vec<u64>, Option<Arc<Blk>>) {
    let (key, n, low, stop) = lower(fetch);
    if n < MIN_INSNS { return (key, None); }
    if stats_on() {
        let raw = low.b.len();
        let b = low.clone_block();
        let ops = |b: &simd_jit::Block, f: &dyn Fn(&simd_jit::Node) -> bool| b.ir.iter().filter(|x| f(x)).count();
        eprintln!("v3d jit: {n} insns: {raw} nodes built, {} after finish ({} Ftz, {} Sel, {} Bits/Expand, {} Reg/Store)", b.ir.len(),
                  ops(&b, &|x| matches!(x, simd_jit::Node::Un(Un::Ftz, _))), ops(&b, &|x| matches!(x, simd_jit::Node::Sel(..))),
                  ops(&b, &|x| matches!(x, simd_jit::Node::Bits(_) | simd_jit::Node::Expand(_))),
                  ops(&b, &|x| matches!(x, simd_jit::Node::Reg(_) | simd_jit::Node::Store(..) | simd_jit::Node::StoreAll(..))));
    }
    let blk = low.finish(n as u32).map(|mut b| { if let Some(x) = Arc::get_mut(&mut b) { x.stop = stop; } b });
    (key, blk)
}

/// Whether `block_for` would make a block of these instructions, without compiling it (for
/// `jit_check::check_from`, which skips blocks; a block that does not validate or compile counts
/// as made, which the check reports when it runs it).
pub(crate) fn block_would_be_made(fetch: &mut dyn FnMut(usize) -> (Inst, u64)) -> bool {
    lower(fetch).1 >= MIN_INSNS
}

/// Lowers the block starting at `fetch(0)`: the words of every instruction looked at, its length
/// in instructions, the lowering, and what stopped it (with `stats_on`).
fn lower(fetch: &mut dyn FnMut(usize) -> (Inst, u64)) -> (Vec<u64>, usize, Low, String) {
    let mut low = Low::new();
    let mut insts: Vec<(Inst, u64)> = Vec::new();
    let mut get = |insts: &mut Vec<(Inst, u64)>, k: usize| -> Inst { while insts.len() <= k { insts.push(fetch(insts.len())); } insts[k].0 };
    let mut n = 0;
    while n < MAX_INSNS {
        if low.b.len() > simd_jit::ir::MAX_NODES - 1024 { break; }
        // a thread switch can end the program after its two delay slots: the block ends there
        if low.s.thrsw.is_some_and(|p| n >= p as usize + 3) { break; }
        match get(&mut insts, n) {
            Inst::Branch(br) => {
                // a branch and its three delay slots end the block, if they all fit
                if low.s.thrsw.is_none() {
                    let (mark, st) = (low.b.mark(), low.s.clone());
                    let ok = low.branch(&br).is_some()
                        && (1..4).all(|k| matches!(get(&mut insts, n + k), Inst::Alu(i) if !i.sig.thrsw && low.inst(&i).is_some()))
                        && !low.s.uses_lr;
                    if ok { n += 4; } else { low.b.reset(mark); low.s = st; }
                }
                break;
            }
            Inst::Alu(i) => { if low.inst(&i).is_none() { break; } }
            Inst::Invalid(_) => break,
        }
        n += 1;
    }
    let stop = if stats_on() { describe(Some(&get(&mut insts, n))) } else { String::new() };
    let key: Vec<u64> = insts.iter().map(|x| x.1).collect();
    (key, n, low, stop)
}

/// Lowering state: what the block has read and written so far.
#[derive(Clone)]
pub(crate) struct St {
    fa: Id,
    fb: Id,
    nunif: u16,
    coords: bool,
    ins: Vec<InKind>,
    nin: u16,
    acts: Vec<Act>,
    nouts: u16,
    /// delayed accumulator writes landing at the end of this instruction / the next
    now: Vec<(u8, Id)>,
    next: Vec<(u8, Id)>,
    tmu_issued: bool,
    ntmu: usize,
    /// instructions so far, and where the thread switch is (at most one a block)
    n: u32,
    pub(crate) thrsw: Option<u32>,
    branch: Option<Branch>,
    /// an instruction reads the link register (a taken branch sets it for its delay slots)
    uses_lr: bool,
}

pub(crate) struct Low {
    pub(crate) b: Builder,
    pub(crate) s: St,
}

/// Lanes a condition selects (None: all).
type Mask = Option<Id>;

/// How an add-ALU op sets the zero/negative/carry conditions (as `Thread::alu`).
#[derive(Clone, Copy, PartialEq, Eq)]
enum Fk {
    /// float result: zero, negative, positive
    F3,
    /// FCMP: equal, less, less or equal (of the operands)
    Cmp,
    /// float result: zero, negative; no carry
    Fzn,
    AddC,
    SubC,
    /// carry: a > b, signed or unsigned
    SGt,
    UGt,
    /// integer result: zero, negative; no carry
    Int,
    /// the mul ALU's NOP: no condition at all
    None,
}

impl Low {
    pub(crate) fn new() -> Low {
        let mut b = Builder::new();
        let fa = b.flag(0);
        let fb = b.flag(1);
        Low { b, s: St { fa, fb, nunif: 0, coords: false, ins: Vec::new(), nin: IN_DYN, acts: Vec::new(), nouts: 0, now: Vec::new(), next: Vec::new(), tmu_issued: false, ntmu: 0, n: 0, thrsw: None, branch: None, uses_lr: false } }
    }

    /// The block as built so far (statistics).
    fn clone_block(&self) -> simd_jit::Block { self.b.clone().finish() }

    pub(crate) fn finish(mut self, len: u32) -> Option<Arc<Blk>> {
        let all = self.b.simm(0xffff);
        self.b.store_flag(0, self.s.fa, all);
        self.b.store_flag(1, self.s.fb, all);
        // delayed writes made by the last instruction: for the interpreter's next instruction
        for (acc, v) in std::mem::take(&mut self.s.now) {
            let k = self.out(v);
            self.s.acts.push(Act::Delayed { acc, v: k });
        }
        let block = self.b.finish();
        if let Err(e) = simd_jit::validate(&block) {
            crate::log_once(&format!("v3d: JIT block does not validate: {e}"));
            return None;
        }
        let code = simd_jit::Code::new(block);
        // (where there is no backend, blocks still run their IR: for the checks; the run loop
        // does not use them there, `enabled`)
        if !code.compiled() && simd_jit::available() { return None; }
        Some(Arc::new(Blk { code, len, nunif: self.s.nunif, coords: self.s.coords, ins: self.s.ins, nin: self.s.nin, ntmu: self.s.ntmu, acts: self.s.acts, thrsw: self.s.thrsw, branch: self.s.branch, stop: String::new() }))
    }

    fn out(&mut self, v: Id) -> u16 {
        let k = self.s.nouts;
        self.b.out(k, v);
        self.s.nouts += 1;
        k
    }

    fn input(&mut self, kind: InKind) -> Id {
        let k = self.s.nin;
        self.s.ins.push(kind);
        self.s.nin += if kind == InKind::Vary { 2 } else { 1 };
        self.b.input(k)
    }

    fn uniform(&mut self) -> Id {
        let k = ARG_UNIF + self.s.nunif;
        self.s.nunif += 1;
        self.b.arg(k)
    }

    fn coord(&mut self, k: u16) -> Id {
        self.s.coords = true;
        self.b.input(k)
    }

    /// One instruction, or None (then nothing of it is kept).
    pub(crate) fn inst(&mut self, i: &AluInst) -> Option<()> {
        let (mark, st) = (self.b.mark(), self.s.clone());
        let r = self.alu(i);
        if r.is_none() {
            self.b.reset(mark);
            self.s = st;
        }
        r
    }

    fn imm(&mut self, v: u32) -> Id { self.b.imm(v) }

    fn mux(&mut self, mux: u8, i: &AluInst) -> Id {
        match mux {
            0..=5 => self.b.reg(R_ACC + mux as u16),
            6 => self.b.reg(i.raddr_a as u16),
            _ => if i.sig.small_imm_b { self.b.imm(SMALL_IMM.get(i.raddr_b as usize).copied().unwrap_or(0)) } else { self.b.reg(i.raddr_b as u16) },
        }
    }

    fn cond(&mut self, c: Cond) -> Mask {
        match c {
            Cond::None => None,
            Cond::Ifa => Some(self.s.fa),
            Cond::Ifb => Some(self.s.fb),
            Cond::Ifna => Some(self.b.snot(self.s.fa)),
            Cond::Ifnb => Some(self.b.snot(self.s.fb)),
        }
    }

    fn ftz(&mut self, x: Id) -> Id { self.b.un(Un::Ftz, x) }
    /// `qnan(ftz(x))`, as `ftz(qnan(x))` (the two commute: a flush leaves NaNs alone, the NaN is
    /// not denormal): a flush last, which the next operand's flush folds into.
    fn flush_canon(&mut self, x: Id) -> Id { let c = self.qnan(x); self.ftz(c) }
    /// `qnan`: any NaN to the one quiet NaN
    fn qnan(&mut self, x: Id) -> Id { self.b.canon(x, 0x7fc0_0000) }

    /// `qpu::f16_to_f32` of the low 16 bits, made of integer operations and one float
    /// subtraction as it is (exact; a NaN's payload kept, unlike HalfToF's, which quiets it, and
    /// natively a helper call per four lanes).
    fn half(&mut self, h: Id) -> Id {
        let mag = self.b.bin_imm(Bin::And, h, 0x7fff);
        let o = self.b.shl(mag, 13);
        let exp = self.b.bin_imm(Bin::And, o, 0x0f80_0000);
        let o = self.b.bin_imm(Bin::Add, o, (127 - 15) << 23);
        // infinities and NaNs: the exponent all ones
        let is_max = self.b.bin_imm(Bin::IEq, exp, 0x0f80_0000);
        let big = self.b.bin_imm(Bin::Add, o, (128 - 16) << 23);
        // subnormal halves: renormalised by a float subtraction
        let is_sub = self.b.bin_imm(Bin::IEq, exp, 0);
        let t = self.b.bin_imm(Bin::Add, o, 1 << 23);
        let magic = self.imm(113 << 23);
        let small = self.b.bin(Bin::FSub, t, magic);
        let o = self.b.sel(is_max, big, o);
        let o = self.b.sel(is_sub, small, o);
        let s = self.b.bin_imm(Bin::And, h, 0x8000);
        let s = self.b.shl(s, 16);
        self.b.bin(Bin::Or, o, s)
    }

    /// `qpu::f32_to_f16` (the half in the low 16 bits), the same way: rounded to nearest even,
    /// too large to infinity, a NaN to 0x7e00, with the sign.
    fn to_half(&mut self, v: Id) -> Id {
        let x = self.b.bin_imm(Bin::And, v, 0x7fff_ffff);
        let s = self.b.shr(v, 16);
        let s = self.b.bin_imm(Bin::And, s, 0x8000);
        // normal halves: the mantissa rounded as an integer
        let odd = self.b.shr(x, 13);
        let odd = self.b.bin_imm(Bin::And, odd, 1);
        let n = self.b.bin_imm(Bin::Add, x, ((15u32).wrapping_sub(127) << 23).wrapping_add(0xfff));
        let n = self.b.bin(Bin::Add, n, odd);
        let n = self.b.shr(n, 13);
        // subnormal halves (and zero): a float addition rounds
        let half = self.imm(0x3f00_0000);
        let d = self.b.bin(Bin::FAdd, x, half);
        let d = self.b.bin_imm(Bin::Sub, d, 0x3f00_0000);
        let lo = self.imm(0x3880_0000);
        let is_sub = self.b.bin(Bin::ULt, x, lo);
        let r = self.b.sel(is_sub, d, n);
        // overflow, infinity, NaN
        let hi = self.imm(0x4780_0000 - 1);
        let is_big = self.b.ugt(x, hi);
        let inf = self.imm(0x7f80_0000);
        let is_nan = self.b.ugt(x, inf);
        let (q, i) = (self.imm(0x7e00), self.imm(0x7c00));
        let special = self.b.sel(is_nan, q, i);
        let r = self.b.sel(is_big, special, r);
        self.b.bin(Bin::Or, r, s)
    }

    /// An operand as a float (`qpu::unpack_f32`: flushed, absolute, or a half).
    fn unpack(&mut self, x: Id, u: Unpack) -> Option<Id> {
        Some(match u {
            Unpack::None => self.ftz(x),
            Unpack::Abs => { let a = self.b.bin_imm(Bin::And, x, 0x7fff_ffff); self.ftz(a) }
            Unpack::L => { let h = self.b.bin_imm(Bin::And, x, 0xffff); self.half(h) }
            Unpack::H => { let h = self.b.shr(x, 16); self.half(h) }
            _ => return None,
        })
    }

    /// Lane masks (zero, negative, carry) of a result.
    fn conds(&mut self, k: Fk, r: Id, a: Id, b: Id) -> (Id, Id, Id) {
        let zero = self.imm(0);
        let none = self.b.simm(0);
        let (z, n, c) = match k {
            Fk::None => return (none, none, none),
            Fk::F3 | Fk::Fzn => {
                let z = self.b.bin(Bin::FEq, r, zero);
                let n = self.b.bin(Bin::FLt, r, zero);
                let c = if k == Fk::F3 { Some(self.b.fgt(r, zero)) } else { None };
                (z, n, c)
            }
            Fk::Cmp => {
                let z = self.b.bin(Bin::FEq, a, b);
                let n = self.b.bin(Bin::FLt, a, b);
                let c = self.b.bin(Bin::FLe, a, b);
                (z, n, Some(c))
            }
            _ => {
                let z = self.b.bin(Bin::IEq, r, zero);
                let n = self.b.bin(Bin::ILt, r, zero);
                let c = match k {
                    Fk::AddC => Some(self.b.bin(Bin::ULt, r, a)),
                    Fk::SubC => Some(self.b.bin(Bin::ULt, a, b)),
                    Fk::SGt => Some(self.b.bin(Bin::ILt, b, a)),
                    Fk::UGt => Some(self.b.bin(Bin::ULt, b, a)),
                    _ => None,
                };
                (z, n, c)
            }
        };
        let z = self.b.bits(z);
        let n = self.b.bits(n);
        let c = match c { Some(c) => self.b.bits(c), None => none };
        (z, n, c)
    }

    /// `qpu::update_flags`.
    fn update(&mut self, pf: Pf, uf: Uf, (z, n, c): (Id, Id, Id)) {
        match pf {
            Pf::None => {}
            Pf::Z => { self.s.fb = self.s.fa; self.s.fa = z; }
            Pf::N => { self.s.fb = self.s.fa; self.s.fa = n; }
            Pf::C => { self.s.fb = self.s.fa; self.s.fa = c; }
        }
        let a = self.s.fa;
        let (x, inv_a, inv_x) = match uf {
            Uf::None => return,
            Uf::Andz => (z, false, false), Uf::Andnz => (z, false, true), Uf::Nornz => (z, true, false), Uf::Norz => (z, true, true),
            Uf::Andn => (n, false, false), Uf::Andnn => (n, false, true), Uf::Nornn => (n, true, false), Uf::Norn => (n, true, true),
            Uf::Andc => (c, false, false), Uf::Andnc => (c, false, true), Uf::Nornc => (c, true, false), Uf::Norc => (c, true, true),
        };
        let a = if inv_a { self.b.snot(a) } else { a };
        let x = if inv_x { self.b.snot(x) } else { x };
        self.s.fa = self.b.sop(SOp::And, a, x);
    }

    /// A register write (`Thread::write_reg`) of the lanes in `m`.
    fn write(&mut self, waddr: u8, magic: bool, v: Id, m: Mask, pack: Pack) -> Option<()> {
        if !magic || waddr <= 5 {
            let r = if magic { R_ACC + waddr as u16 } else { waddr as u16 };
            let val = match pack {
                Pack::None => v,
                Pack::L | Pack::H => {
                    let h = self.to_half(v);
                    let old = self.b.reg(r);
                    let (keep, h) = if pack == Pack::L { (0xffff_0000, h) } else { (0xffff, self.b.shl(h, 16)) };
                    let old = self.b.bin_imm(Bin::And, old, keep);
                    self.b.bin(Bin::Or, old, h)
                }
            };
            match m { None => self.b.store_all(r, val), Some(m) => self.b.store(r, val, m) }
            return Some(());
        }
        match waddr {
            6 => {}
            // UNIFA (ldunifa reads it), the barrier, r5 from one lane: not in blocks
            9 | 18 | 55 => return None,
            19..=24 => {
                // SFU through the magic registers: the result for every lane, to r4 at the end of
                // the next instruction
                let r = self.sfu([AddOp::Recip, AddOp::Rsqrt, AddOp::Exp, AddOp::Log, AddOp::Sin, AddOp::Rsqrt2][(waddr - 19) as usize], v);
                self.s.next.push((4, r));
            }
            _ => {
                let unif = self.s.nunif;
                if matches!(waddr, 8 | 13 | 15 | 17) { self.s.nunif += 1; }
                if matches!(waddr, 12 | 13 | 33 | 40..=46) { self.s.tmu_issued = true; }
                let vk = self.out(v);
                let mask = m.map(|m| { let e = self.b.expand(m); self.out(e) });
                self.s.acts.push(Act::Magic { waddr, pack, v: vk, mask, unif });
            }
        }
        Some(())
    }

    /// `ftz(sfu(op, x))`.
    fn sfu(&mut self, op: AddOp, x: Id) -> Id {
        let one = self.imm(1f32.to_bits());
        let r = match op {
            AddOp::Recip => self.b.bin(Bin::FDiv, one, x),
            AddOp::Rsqrt | AddOp::Rsqrt2 => { let s = self.b.un(Un::FSqrt, x); self.b.bin(Bin::FDiv, one, s) }
            AddOp::Exp => self.b.un(Un::Exp2, x),
            AddOp::Log => self.b.un(Un::Log2, x),
            _ => self.b.call(sin_fn(), x),
        };
        let r = self.qnan(r);
        self.ftz(r)
    }

    /// The add ALU's result (None: it writes nothing) and how it sets conditions, or Err if a
    /// block cannot have the op.
    #[allow(clippy::type_complexity)]
    fn add_op(&mut self, i: &AluInst, x: Id, y: Id, m: Mask) -> Result<(Option<Id>, Fk, Id, Id), ()> {
        use AddOp::*;
        let add = &i.add;
        let f2 = |s: &mut Low, op: Bin| -> Result<(Id, Id, Id), ()> {
            let p = s.unpack(x, add.ua).ok_or(())?;
            let q = s.unpack(y, add.ub).ok_or(())?;
            let r = s.b.bin(op, p, q);
            Ok((s.flush_canon(r), p, q))
        };
        let int = |s: &mut Low, op: Bin| s.b.bin(op, x, y);
        Ok(match add.op {
            Fadd | Faddnf => { let (r, p, q) = f2(self, Bin::FAdd)?; (Some(r), Fk::F3, p, q) }
            Fsub => { let (r, p, q) = f2(self, Bin::FSub)?; (Some(r), Fk::F3, p, q) }
            Fcmp => { let (r, p, q) = f2(self, Bin::FSub)?; (Some(r), Fk::Cmp, p, q) }
            Fmin => { let (r, p, q) = f2(self, Bin::FMin)?; (Some(r), Fk::F3, p, q) }
            Fmax => { let (r, p, q) = f2(self, Bin::FMax)?; (Some(r), Fk::F3, p, q) }
            Vfpack => {
                let p = self.unpack(x, add.ua).ok_or(())?;
                let q = self.unpack(y, add.ub).ok_or(())?;
                let lo = self.to_half(p);
                let hi = self.to_half(q);
                let hi = self.b.shl(hi, 16);
                (Some(self.b.bin(Bin::Or, lo, hi)), Fk::Int, x, y)
            }
            Add => (Some(int(self, Bin::Add)), Fk::AddC, x, y),
            Sub => (Some(int(self, Bin::Sub)), Fk::SubC, x, y),
            Min => (Some(int(self, Bin::IMin)), Fk::SGt, x, y),
            Max => (Some(int(self, Bin::IMax)), Fk::SGt, x, y),
            Umin => (Some(int(self, Bin::UMin)), Fk::UGt, x, y),
            Umax => (Some(int(self, Bin::UMax)), Fk::UGt, x, y),
            Shl => (Some(int(self, Bin::Shl)), Fk::Int, x, y),
            Shr => (Some(int(self, Bin::ShrU)), Fk::Int, x, y),
            Asr => (Some(int(self, Bin::ShrS)), Fk::Int, x, y),
            Ror => (Some(int(self, Bin::Ror)), Fk::Int, x, y),
            And => (Some(int(self, Bin::And)), Fk::Int, x, y),
            Or => (Some(int(self, Bin::Or)), Fk::Int, x, y),
            Xor => (Some(int(self, Bin::Xor)), Fk::Int, x, y),
            Not => (Some(self.b.un(Un::Not, x)), Fk::Int, x, y),
            Neg => (Some(self.b.un(Un::Neg, x)), Fk::Int, x, y),
            Clz => (Some(self.b.un(Un::Clz, x)), Fk::Int, x, y),
            Recip | Rsqrt | Exp | Log | Sin | Rsqrt2 => {
                let p = self.unpack(x, add.ua).ok_or(())?;
                (Some(self.sfu(add.op, p)), Fk::Fzn, x, y)
            }
            Itof => { let r = self.b.un(Un::IToF, x); (Some(self.ftz(r)), Fk::Fzn, x, y) }
            Utof => { let r = self.b.un(Un::UToF, x); (Some(self.ftz(r)), Fk::Fzn, x, y) }
            Fround | Ftrunc | Ffloor | Fceil => {
                let p = self.unpack(x, add.ua).ok_or(())?;
                let op = match add.op { Fround => Un::FRound, Ftrunc => Un::FTrunc, Ffloor => Un::FFloor, _ => Un::FCeil };
                let mut r = self.b.un(op, p);
                if add.op == Fround {
                    // `round_even` goes through `f32::round`, which quiets a NaN everywhere;
                    // FRound (`round_ties_even`) may not, in software (x86-64 without SSE4.1)
                    let ok = self.b.bin(Bin::FEq, p, p);
                    let q = self.b.bin_imm(Bin::Or, p, 0x0040_0000);
                    r = self.b.sel(ok, r, q);
                }
                (Some(r), Fk::Fzn, x, y)
            }
            Ftoin => { let p = self.unpack(x, add.ua).ok_or(())?; let r = self.b.un(Un::FRound, p); (Some(self.b.un(Un::FToI, r)), Fk::Int, x, y) }
            Ftoiz => { let p = self.unpack(x, add.ua).ok_or(())?; (Some(self.b.un(Un::FToI, p)), Fk::Int, x, y) }
            Ftouz => { let p = self.unpack(x, add.ua).ok_or(())?; (Some(self.b.un(Un::FToU, p)), Fk::Int, x, y) }
            Fdx | Fdy => {
                let p = self.unpack(x, add.ua).ok_or(())?;
                let fdx = add.op == Fdx;
                let hi: [u8; LANES] = std::array::from_fn(|l| { let q = l & !3; (if fdx { q | 1 | (l & 2) } else { q | 2 | (l & 1) }) as u8 });
                let lo: [u8; LANES] = std::array::from_fn(|l| { let q = l & !3; (if fdx { q | (l & 2) } else { q | (l & 1) }) as u8 });
                let a = self.b.shuffle(p, hi);
                let b = self.b.shuffle(p, lo);
                let d = self.b.bin(Bin::FSub, a, b);
                (Some(self.flush_canon(d)), Fk::Fzn, x, y)
            }
            Tidx => (Some(self.b.arg(ARG_TIDX)), Fk::Int, x, y),
            Eidx => (Some(self.b.lane()), Fk::Int, x, y),
            Lr => { self.s.uses_lr = true; (Some(self.b.arg(ARG_LR)), Fk::Int, x, y) }
            Barrierid => (Some(self.b.arg(ARG_BARRIER)), Fk::Int, x, y),
            Iid | Sampid => (Some(self.imm(0)), Fk::Int, x, y),
            Vfla | Vflna | Vflb | Vflnb => {
                let f = if matches!(add.op, Vfla | Vflna) { self.s.fa } else { self.s.fb };
                let e = self.b.expand(f);
                let (one, zero) = (self.imm(1), self.imm(0));
                let r = if matches!(add.op, Vfla | Vflb) { self.b.sel(e, one, zero) } else { self.b.sel(e, zero, one) };
                (Some(r), Fk::Int, x, y)
            }
            Fxcd => (Some(self.coord(IN_FX)), Fk::Int, x, y),
            Fycd => (Some(self.coord(IN_FY)), Fk::Int, x, y),
            Xcd => (Some(self.coord(IN_XCD)), Fk::Int, x, y),
            Ycd => (Some(self.coord(IN_YCD)), Fk::Int, x, y),
            Nop | Tmuwt | Vpmwt | Vpmsetup | Stvpmp => (None, Fk::Int, x, y),
            Stvpmv | Stvpmd => {
                let a = self.out(x);
                let v = self.out(y);
                let mask = m.map(|m| { let e = self.b.expand(m); self.out(e) });
                self.s.acts.push(Act::Vpm { addr: a, val: v, mask });
                (None, Fk::Int, x, y)
            }
            _ => return Err(()),
        })
    }

    /// A branch (it ends the block after its delay slots): flag A as it is now goes to flag 2
    /// for the condition; the target register's lane 0 (for `bdi` 3) to an output.
    fn branch(&mut self, br: &BranchInst) -> Option<()> {
        let all = self.b.simm(0xffff);
        self.b.store_flag(2, self.s.fa, all);
        let target = if br.bdi == 3 || (br.ub && br.bdu >= 3) { let r = self.b.reg(br.raddr_a as u16); Some(self.out(r)) } else { None };
        // a branch reloading the uniform stream from a uniform reads it whether taken or not
        let unif = if br.ub && br.bdu <= 1 { let k = self.s.nunif; self.s.nunif += 1; Some(k) } else { None };
        self.s.branch = Some(Branch { at: self.s.n, br: *br, target, unif });
        for (acc, v) in std::mem::take(&mut self.s.now) { self.b.store_all(R_ACC + acc as u16, v); }
        self.s.now = std::mem::take(&mut self.s.next);
        self.s.n += 1;
        Some(())
    }

    fn alu(&mut self, i: &AluInst) -> Option<()> {
        let g = i.sig;
        if g.thrsw {
            if self.s.thrsw.is_some() { return None; }
            self.s.thrsw = Some(self.s.n);
        }
        if g.ldunifa || g.ldunifarf || g.ldtlb || g.ldtlbu || g.ucb || g.ldvpm { return None; }
        if g.rotate && !g.small_imm_b { return None; }
        if g.ldtmu && self.s.tmu_issued { return None; }
        // result signals write registers: only plain ones and accumulators here
        if (g.ldtmu || g.ldvary || g.ldunifrf) && i.sig_magic && i.sig_addr > 5 { return None; }
        let (add, mul) = (&i.add, &i.mul);
        // operands, before anything is written
        let na = add_op_num_src(add.op);
        let zero = self.imm(0);
        let x = if na >= 1 { self.mux(add.a, i) } else { zero };
        let y = if na >= 2 { self.mux(add.b, i) } else { zero };
        let nm = mul_op_num_src(mul.op);
        let mut mx = if nm >= 1 { self.mux(mul.a, i) } else { zero };
        let mut my = if nm >= 2 { self.mux(mul.b, i) } else { zero };
        if g.rotate {
            let n = SMALL_IMM.get(i.raddr_b as usize).copied().unwrap_or(0) as usize & 15;
            mx = self.b.rotate(mx, n);
            my = self.b.rotate(my, n);
        }
        let acond = self.cond(add.cond);
        let mcond = self.cond(mul.cond);

        // add ALU (VPM stores are made here, as in the interpreter)
        let (ares, ak, ax, ay) = self.add_op(i, x, y, acond).ok()?;
        let aflags = if add.pf != Pf::None || add.uf != Uf::None {
            let r = ares.unwrap_or(zero);
            Some(self.conds(ak, r, ax, ay))
        } else { None };

        // mul ALU
        let mask24 = |s: &mut Low, v: Id| s.b.bin_imm(Bin::And, v, 0xff_ffff);
        let (mres, mk, mpx, mpy): (Option<Id>, Fk, Id, Id) = match mul.op {
            MulOp::Nop => (None, Fk::None, mx, my),
            MulOp::Add => (Some(self.b.bin(Bin::Add, mx, my)), Fk::AddC, mx, my),
            MulOp::Sub => (Some(self.b.bin(Bin::Sub, mx, my)), Fk::SubC, mx, my),
            MulOp::Mov => (Some(mx), Fk::Int, mx, my),
            MulOp::Fmov => (Some(self.unpack(mx, mul.ua)?), Fk::Fzn, mx, my),
            MulOp::Fmul => {
                let p = self.unpack(mx, mul.ua)?;
                let q = self.unpack(my, mul.ub)?;
                let r = self.b.bin(Bin::FMul, p, q);
                (Some(self.flush_canon(r)), Fk::F3, p, q)
            }
            MulOp::Umul24 => {
                let (p, q) = (mask24(self, mx), mask24(self, my));
                let r = self.b.bin(Bin::Mul, p, q);
                let top = self.b.reg(R_RTOP);
                let r = self.b.bin(Bin::Add, r, top);
                self.b.store_all(R_RTOP, zero);
                (Some(r), Fk::Int, mx, my)
            }
            MulOp::Smul24 => {
                let p = self.b.shl(mx, 8);
                let p = self.b.sar(p, 8);
                let q = self.b.shl(my, 8);
                let q = self.b.sar(q, 8);
                (Some(self.b.bin(Bin::Mul, p, q)), Fk::Int, mx, my)
            }
            MulOp::Multop => {
                let (xl, yl) = (mask24(self, mx), mask24(self, my));
                let xh = self.b.shr(mx, 24);
                let yh = self.b.shr(my, 24);
                let a = self.b.bin(Bin::Mul, xh, yl);
                let b = self.b.bin(Bin::Mul, xl, yh);
                let s = self.b.bin(Bin::Add, a, b);
                let s = self.b.shl(s, 24);
                self.b.store_all(R_RTOP, s);
                // writes nothing; a condition update sees a zero result
                (None, Fk::Int, mx, my)
            }
            MulOp::Vfmul => return None,
        };
        let mflags = if mul.pf != Pf::None || mul.uf != Uf::None {
            let r = mres.unwrap_or(zero);
            Some(self.conds(mk, r, mpx, mpy))
        } else { None };

        // uniform signals, then the ALU writes
        if g.ldunif { let u = self.uniform(); self.b.store_all(R_ACC + 5, u); }
        if g.ldunifrf { let u = self.uniform(); self.write(i.sig_addr, i.sig_magic, u, None, Pack::None)?; }
        if g.wrtmuc { let unif = self.s.nunif; self.s.nunif += 1; self.s.acts.push(Act::CfgPush { unif }); }
        if let Some(r) = ares { self.write(add.waddr, add.magic, r, acond, add.pack)?; }
        if let Some(r) = mres { self.write(mul.waddr, mul.magic, r, mcond, mul.pack)?; }

        if let Some(f) = aflags { self.update(add.pf, add.uf, f); }
        if let Some(f) = mflags { self.update(mul.pf, mul.uf, f); }

        // result signals
        if g.ldtmu {
            let v = self.input(InKind::Tmu);
            self.s.ntmu += 1;
            self.write(i.sig_addr, i.sig_magic, v, None, Pack::None)?;
        }
        if g.ldvary {
            let v = self.input(InKind::Vary);
            let c = self.b.input(self.s.nin - 1);
            self.write(i.sig_addr, i.sig_magic, v, None, Pack::None)?;
            self.s.next.push((5, c));
        }

        // delayed writes due at the end of this instruction
        for (acc, v) in std::mem::take(&mut self.s.now) { self.b.store_all(R_ACC + acc as u16, v); }
        self.s.now = std::mem::take(&mut self.s.next);
        self.s.n += 1;
        Some(())
    }
}

thread_local! {
    /// (blocks run, instructions they covered, block runs refused for want of TMU results)
    static RUNS: std::cell::Cell<(u64, u64, u64)> = const { std::cell::Cell::new((0, 0, 0)) };
}

pub(crate) fn count(len: u32, refused: bool) {
    RUNS.with(|r| { let (a, b, c) = r.get(); r.set(if refused { (a, b, c + 1) } else { (a + 1, b + len as u64, c) }) });
}

/// This host thread's block runs: (blocks, instructions in them, runs refused).
pub fn runs() -> (u64, u64, u64) { RUNS.with(|r| r.get()) }

/// The lanes of a mask output.
pub fn mask_bits(v: &V) -> u16 {
    let mut m = 0;
    for (l, &x) in v.iter().enumerate() { if x != 0 { m |= 1 << l; } }
    m
}

#[cfg(test)]
mod tests {
    /// Random blocks against the interpreter (`jit_check`).
    #[test]
    fn random_blocks_match_interpreter() {
        let n = if cfg!(debug_assertions) { 300 } else { 20000 };
        match crate::jit_check::check(0x2545_f491_4f6c_dd1d, n) {
            Ok(r) => eprintln!("{r}"),
            Err(e) => panic!("{e}"),
        }
    }

    /// A seed whose block 23379 reads more TMU results than the check used to queue (8; a block
    /// can read 15), which the check reported as "a block refused to run". A debug build runs
    /// only the blocks around it.
    #[test]
    fn random_blocks_reading_many_tmu_results() {
        let (skip, n) = if cfg!(debug_assertions) { (23300, 23400) } else { (0, 30000) };
        if let Err(e) = crate::jit_check::check_from(0x8ff3_4785_799e_5cbd, skip, n) { panic!("{e}") }
    }

    /// Random whole programs (branches, loops, thread switches, budget cuts) with the JIT and
    /// without (`jit_check::check_programs`).
    #[test]
    fn random_programs_match_interpreter() {
        let n = if cfg!(debug_assertions) { 300 } else { 3000 };
        match crate::jit_check::check_programs(0x9e37_79b9_7f4a_7c15, n) {
            Ok(r) => eprintln!("{r}"),
            Err(e) => panic!("{e}"),
        }
    }

    /// Render workers look blocks up at the same time (the cache's read lock): random blocks
    /// from four threads at once, two by two the same blocks.
    #[test]
    fn random_blocks_from_several_threads() {
        let n = if cfg!(debug_assertions) { 100 } else { 3000 };
        let threads: Vec<_> = (0..4u64).map(|k| std::thread::spawn(move || crate::jit_check::check(0x5851_f42d_4c95_7f2d ^ (k & 1) << 32, n))).collect();
        for t in threads {
            if let Err(e) = t.join().unwrap() { panic!("{e}") }
        }
    }
}
