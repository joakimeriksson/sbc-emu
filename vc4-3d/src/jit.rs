//! The QPU JIT: runs of QPU instructions become blocks of the shared `simd-jit` IR, then native
//! code (AArch64 NEON) or WebAssembly. The lowering follows [`Qpu::alu`] and [`Qpu::step`]
//! exactly, instruction by instruction (reads, both operations, packing, the writes in the
//! add-then-multiply order, r5 from a varying, the flags, then the signal), so a block leaves
//! the registers, accumulators and flags as the interpreter would.
//!
//! A block takes ALU instructions and load immediates whose reads and writes stay within the
//! QPU: the register files, r0..r4 (the SFU's results into r4), and what the hardware hands
//! over in order, fetched just before the block runs, in the order the interpreter would
//! fetch it: uniforms, varyings (and their C coefficients into r5), the pixel coordinates and
//! multisample flags, VPM reads, TMU results and colour, coverage and alpha-mask loads into r4.
//! Writes outside the QPU (TMU, TLB, VPM and its setups, uniforms address, host interrupt, mutex)
//! are outputs of the block that the interpreter's `write` does after it, in order; after such a
//! write a block takes no fetch the write may change (a TMU write: uniforms and TMU results; a
//! VPM write: VPM reads; a TLB write: tile buffer and coverage loads). A block
//! ends before a branch, a semaphore, the program end, a read of the mutex, a write to r5 (its
//! replication moves data between lanes) and a rotation by r5. Those run in the interpreter, and
//! so does every instruction in a branch's delay slots or after a program end.
//!
//! Blocks are compiled once per distinct run of instruction words (a global cache) and looked
//! up by address in each worker's [`Code`]; at the start of a job each slot is checked against
//! memory again (its words compared) the first time it is used. `SBC_VC4_JIT=0` turns the JIT
//! off.

use crate::mem::Mem;
use crate::qpu::{add_flags_float, add_float_in, add_float_out, decode, op, raddr, sig, small_imm, waddr, Env, Inst, Kind, Qpu, V, ZERO};
use simd_jit::{Bin, Builder, Id, Un};
use std::collections::HashMap;
use std::sync::{Arc, Mutex, RwLock};

/// Register numbers in the block's state: regfile A, regfile B, the accumulators r0..r5.
const RA: u16 = 0;
const RB: u16 = 32;
const ACC: u16 = 64;
pub const NREGS: usize = 70;
/// Flags: Z, N, C.
const FZ: u8 = 0;
const FN: u8 = 1;
const FC: u8 = 2;

/// Instructions in a block at most, and at least (a single instruction is no faster as code).
const MAX_INSNS: usize = 256;
const MIN_INSNS: usize = 2;

/// What a block needs fetched before it runs, in order: words (uniforms, the QPU's number) go
/// to the arguments, vectors to the inputs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fetch {
    Unif,
    QpuNum,
    /// a varying: its value, then its C coefficient (two inputs)
    Vary,
    PixelX,
    PixelY,
    MsFlags,
    RevFlag,
    Tmu(u8),
    ColorLoad,
    CoverageLoad,
    AlphaMaskLoad,
    /// a generic VPM read (as its read setup says)
    Vpm,
}

/// A compiled run of instructions.
#[derive(Debug)]
pub struct Block {
    pub code: simd_jit::Code,
    /// instructions
    pub len: u32,
    pub fetch: Vec<Fetch>,
    /// the instruction words it was compiled from
    pub words: Vec<u64>,
    pub effects: Vec<Effect>,
    /// it has the program end and its delay slots: the program ends with it
    pub ends: bool,
}

/// Whether the JIT is on: where `simd-jit` has a backend, unless `SBC_VC4_JIT=0` (or turned off
/// with `set_enabled`).
pub fn enabled() -> bool {
    static ENV: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    simd_jit::available() && ON.load(std::sync::atomic::Ordering::Relaxed) && *ENV.get_or_init(|| std::env::var("SBC_VC4_JIT").map_or(true, |v| v != "0"))
}

/// `SBC_VC4_JIT_DUMP=1`: each block compiled, its instructions and the size of its IR and code.
fn dump() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("SBC_VC4_JIT_DUMP").is_ok_and(|v| v != "0"))
}

static ON: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);

/// Turns the JIT on or off (for tests and the browser page's switch).
pub fn set_enabled(on: bool) {
    ON.store(on, std::sync::atomic::Ordering::Relaxed);
}

/// In the browser: the function that says how often the page has freed the JIT's table slots
/// (the CPU JIT's, `arm_a64::wasm_jit_resets`), which blocks' modules share.
#[cfg(target_arch = "wasm32")]
pub fn set_reset_count(f: fn() -> u32) {
    simd_jit::set_reset_count(f);
}

/// Held by whatever turns the JIT off and on to compare it with the interpreter.
pub static SWITCH: Mutex<()> = Mutex::new(());

static BLOCKS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static RUNS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static INSNS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Instructions run in blocks so far (counted as [`runs`]).
pub fn insns() -> u64 {
    INSNS.load(std::sync::atomic::Ordering::Relaxed)
}

/// Blocks compiled so far.
pub fn blocks() -> u64 {
    BLOCKS.load(std::sync::atomic::Ordering::Relaxed)
}

/// Blocks run so far (each worker adds its count when its cache is next cleared, at the start
/// of a job, or dropped).
pub fn runs() -> u64 {
    RUNS.load(std::sync::atomic::Ordering::Relaxed)
}

// ---------------------------------------------------------------------------- lowering

struct Lower {
    b: Builder,
    fetch: Vec<Fetch>,
    nargs: u16,
    ninputs: u16,
    qpu_num: Option<u16>,
    /// writes outside the QPU, done after the block in this order (their values and masks are
    /// outputs)
    effects: Vec<Effect>,
    /// what those writes may change (`C_*`): the block takes no more fetches of that
    blocked: u8,
    /// `fadd`, `fsub` and `itof` round to nearest (`SBC_VC4_IEEE_ADD=1`,
    /// [`crate::qpu::ieee_add`])
    ieee_add: bool,
    /// What is known of each IR value (by `Id`, `NOT_NAN` and `FINITE` bits; unknown values 0):
    /// the NaN rules of `fadd`, `fsub` and `fmul` are left out for operands that cannot be NaN
    known: Vec<u8>,
    /// the same for the registers' current values (RA, RB, the accumulators), through the
    /// block's writes; a register not written in the block is unknown
    regs: [u8; NREGS],
}

/// Known of a value: no lane is a NaN; no lane is a NaN or an infinity.
const NOT_NAN: u8 = 1;
const FINITE: u8 = 2;
/// Known of a lane mask (a condition): every lane; no lane.
const ALL_LANES: u8 = 4;
const NO_LANES: u8 = 8;

/// What a constant word is known to be.
fn known_of(x: u32) -> u8 {
    match x & 0x7f80_0000 {
        0x7f80_0000 if x & 0x7f_ffff != 0 => 0,
        0x7f80_0000 => NOT_NAN,
        _ => NOT_NAN | FINITE,
    }
}

/// What a write outside the QPU may change and a fetch reads: the uniform stream (and memory),
/// the TMU's results, the VPM, the tile buffer and the lanes' coverage.
const C_UNIF: u8 = 1;
const C_TMU: u8 = 2;
const C_VPM: u8 = 4;
const C_TILE: u8 = 8;

impl Fetch {
    fn class(self) -> u8 {
        match self {
            Fetch::Unif => C_UNIF,
            Fetch::Tmu(_) => C_TMU,
            Fetch::Vpm => C_VPM,
            Fetch::MsFlags | Fetch::ColorLoad | Fetch::CoverageLoad | Fetch::AlphaMaskLoad => C_TILE,
            // (the varyings' order, the pixel coordinates, the face, the QPU's number: no write
            // changes them)
            Fetch::QpuNum | Fetch::Vary | Fetch::PixelX | Fetch::PixelY | Fetch::RevFlag => 0,
        }
    }
}

/// What a write to `w` outside the QPU may change.
fn changes(w: u8) -> u8 {
    match w {
        waddr::TMU0_S..=waddr::TMU1_B => C_UNIF | C_TMU,
        waddr::UNIFORMS_ADDRESS => C_UNIF,
        waddr::VPM | waddr::VPM_SETUP => C_VPM,
        // DMA: memory (the uniforms are there) and the VPM
        waddr::VPM_ADDR => C_UNIF | C_VPM,
        waddr::TLB_STENCIL..=waddr::TLB_ALPHA_MASK | waddr::MS_FLAGS => C_TILE,
        _ => 0,
    }
}

/// A write outside the QPU that a block leaves to the interpreter's `write`, after it: the
/// destination, its side, and the outputs with the value and the lanes (all ones where written).
#[derive(Clone, Copy, Debug)]
pub struct Effect {
    pub w: u8,
    pub file_a: bool,
    pub out: u16,
}

impl Lower {
    fn new(ieee_add: bool) -> Self {
        Lower { b: Builder::new(), fetch: Vec::new(), nargs: 0, ninputs: 0, qpu_num: None, effects: Vec::new(), blocked: 0, ieee_add, known: Vec::new(), regs: [0; NREGS] }
    }
    /// What is known of value `v` (`NOT_NAN`, `FINITE`).
    fn kn(&self, v: Id) -> u8 {
        self.known.get(v as usize).copied().unwrap_or(0)
    }
    fn set_kn(&mut self, v: Id, k: u8) {
        if self.known.len() <= v as usize {
            self.known.resize(v as usize + 1, 0);
        }
        self.known[v as usize] = k;
    }
    /// A constant, and what it is known to be.
    fn konst(&mut self, x: u32) -> Id {
        let v = self.b.imm(x);
        self.set_kn(v, known_of(x));
        v
    }
    /// A read of register `r` (its current value), with what is known of it.
    fn rd(&mut self, r: u16) -> Id {
        let v = self.b.reg(r);
        self.set_kn(v, self.regs[r as usize]);
        v
    }
    /// A write of register `r` in the lanes of `mask` (a lane mask): what is
    /// known of it after, of the value and (lanes kept) of the old value.
    fn st(&mut self, r: u16, v: Id, mask: Id) {
        let m = self.kn(mask);
        if m & NO_LANES == 0 {
            let v = self.kn(v) & (NOT_NAN | FINITE);
            self.regs[r as usize] = if m & ALL_LANES != 0 { v } else { v & self.regs[r as usize] };
        }
        self.b.store(r, v, mask);
    }
    fn st_all(&mut self, r: u16, v: Id) {
        self.regs[r as usize] = self.kn(v);
        self.b.store_all(r, v);
    }
    /// A fetch: none after a write outside the QPU that may change what it fetches (it is
    /// fetched before the block runs, the write done after).
    fn arg(&mut self, f: Fetch) -> Option<Id> {
        if self.blocked & f.class() != 0 {
            return None;
        }
        self.fetch.push(f);
        self.nargs += 1;
        Some(self.b.arg(self.nargs - 1))
    }
    fn input(&mut self, f: Fetch) -> Option<Id> {
        if self.blocked & f.class() != 0 {
            return None;
        }
        self.fetch.push(f);
        self.ninputs += 1;
        Some(self.b.input(self.ninputs - 1))
    }
    fn ftz(&mut self, x: Id) -> Id {
        self.b.un(Un::Ftz, x)
    }
    /// A mask: the absolute bits `aa` are a NaN's.
    fn is_nan(&mut self, aa: Id) -> Id {
        let inf = self.b.imm(0x7f80_0000);
        self.b.bin(Bin::ULt, inf, aa)
    }
    /// [`crate::qpu::fadd`] (and `fsub`: the second operand's sign flipped first). The IEEE
    /// sum (rounded to nearest) and its rounding error, exactly (TwoSum); where it rounded away
    /// from zero, one step back; a -0 to +0, denormals flushed; then the NaN operands.
    fn fadd(&mut self, a: Id, b0: Id, sub: bool) -> Id {
        let b = if sub { self.b.bin_imm(Bin::Xor, b0, 0x8000_0000) } else { b0 };
        let (x, y) = (self.ftz(a), self.ftz(b));
        let s = self.b.bin(Bin::FAdd, x, y);
        let zero = self.b.imm(0);
        let r = if self.ieee_add {
            // ([`crate::qpu::fadd_ieee`]: IEEE's sum as it is)
            s
        } else {
            let bb = self.b.bin(Bin::FSub, s, x);
            let ab = self.b.bin(Bin::FSub, s, bb);
            let da = self.b.bin(Bin::FSub, x, ab);
            let db = self.b.bin(Bin::FSub, y, bb);
            let e = self.b.bin(Bin::FAdd, da, db);
            // the error with s's sign taken out: below zero where s is farther from zero than
            // the sum (a NaN error, of an infinite s, is not)
            let sign = self.b.bin_imm(Bin::And, s, 0x8000_0000);
            let e = self.b.bin(Bin::Xor, e, sign);
            let away = self.b.bin(Bin::FLt, e, zero);
            self.b.bin(Bin::Add, s, away)
        };
        let r = self.b.bin(Bin::FAdd, r, zero);
        // (the NaN test on the operand as it was read, `b0` not `b`: so one value's test is
        // made once in the block however its readers flip its sign)
        let fix_nan = |l: &mut Lower, v0: Id, v: Id, r: Id| {
            // (not a NaN: equal to itself, one float compare)
            let ok = l.b.bin(Bin::FEq, v0, v0);
            let inf = l.b.bin_imm(Bin::And, v, 0xff80_0000);
            l.b.sel(ok, r, inf)
        };
        let (ka, kb) = (self.kn(a), self.kn(b0));
        let r = if ka & NOT_NAN != 0 { r } else { fix_nan(self, a, a, r) };
        // (`x + x`: the first test decided it)
        let r = if kb & NOT_NAN != 0 || (b0 == a && !sub) { r } else { fix_nan(self, b0, b, r) };
        // the flush last (an infinity passes it): so the IR sees the result flushed, and the
        // operations that read it flush it no more
        let r = self.ftz(r);
        // not a NaN: of two values neither of them a NaN, one of them finite (only Inf + -Inf
        // makes one; a NaN operand gives an infinity, which may also come of an overflow)
        if ka & kb & NOT_NAN != 0 && (ka | kb) & FINITE != 0 {
            self.set_kn(r, NOT_NAN);
        }
        r
    }
    /// [`crate::qpu::sat32`] of an add (a subtract: `sub`) of `a` and `b` with result `r`: on a
    /// signed overflow 0x80000000 where C is set, else 0x7fffffff.
    fn sat32(&mut self, sub: bool, a: Id, b: Id, r: Id) -> Id {
        let (over, c) = if sub {
            let ab = self.b.bin(Bin::Xor, a, b);
            let ar = self.b.bin(Bin::Xor, a, r);
            (self.b.bin(Bin::And, ab, ar), self.b.bin(Bin::ULt, a, b))
        } else {
            let ar = self.b.bin(Bin::Xor, a, r);
            let br = self.b.bin(Bin::Xor, b, r);
            (self.b.bin(Bin::And, ar, br), self.b.bin(Bin::ULt, r, a))
        };
        let over = self.b.sar(over, 31);
        let lim = self.b.bin_imm(Bin::Xor, c, 0x7fff_ffff);
        self.b.sel(over, lim, r)
    }
    /// [`crate::qpu::fmin`] / [`crate::qpu::fmax`] on the raw operands, with selects.
    fn fminmax(&mut self, max: bool, a: Id, b: Id) -> Id {
        let (aa, ab) = (self.b.bin_imm(Bin::And, a, 0x7fff_ffff), self.b.bin_imm(Bin::And, b, 0x7fff_ffff));
        let (na, nb) = (self.is_nan(aa), self.is_nan(ab));
        let (sa, sb) = (self.b.sar(a, 31), self.b.sar(b, 31));
        let (ta, tb) = (self.b.bin_imm(Bin::ULt, aa, 0x0080_0000), self.b.bin_imm(Bin::ULt, ab, 0x0080_0000));
        let tt = self.b.bin(Bin::And, ta, tb);
        let or = self.b.bin(Bin::Or, aa, ab);
        let zz = self.b.bin_imm(Bin::IEq, or, 0);
        let (ka, kb) = (self.fkey(a), self.fkey(b));
        if max {
            // (a < b) ? b : a; two tiny ones by absolute value, two zeros: b
            let lt = self.b.bin(Bin::ILt, ka, kb);
            let general = self.b.sel(lt, b, a);
            let gt = self.b.bin(Bin::ULt, ab, aa);
            let t = self.b.sel(gt, a, b);
            let t = self.b.sel(zz, b, t);
            let r = self.b.sel(tt, t, general);
            let r_nb = self.b.sel(sb, a, b);
            let r = self.b.sel(nb, r_nb, r);
            let r_na = self.b.sel(sa, b, a);
            self.b.sel(na, r_na, r)
        } else {
            // (b < a) ? b : a; two tiny ones by absolute value, two zeros: a
            let lt = self.b.bin(Bin::ILt, kb, ka);
            let general = self.b.sel(lt, b, a);
            let lt2 = self.b.bin(Bin::ULt, aa, ab);
            let t = self.b.sel(lt2, a, b);
            let t = self.b.sel(zz, a, t);
            let r = self.b.sel(tt, t, general);
            let r_nb = self.b.sel(sb, b, a);
            let r = self.b.sel(nb, r_nb, r);
            let r_na = self.b.sel(sa, a, b);
            self.b.sel(na, r_na, r)
        }
    }
    /// [`crate::qpu::fkey`]: x ^ ((x >> 31, arithmetic) & 0x7fffffff)
    fn fkey(&mut self, x: Id) -> Id {
        let s = self.b.sar(x, 31);
        let m = self.b.bin_imm(Bin::And, s, 0x7fff_ffff);
        self.b.bin(Bin::Xor, x, m)
    }
    fn fimm(&mut self, x: f32) -> Id {
        self.b.imm(x.to_bits())
    }
    /// A float in [0, 1] as an 8-bit unorm value ([`crate::qpu::unorm8`]).
    fn unorm8(&mut self, u: Id) -> Id {
        let x = self.ftz(u);
        let k255 = self.fimm(255.0);
        let t = self.b.bin(Bin::FMul, x, k255);
        let half = self.fimm(0.5);
        let t = self.b.bin(Bin::FAdd, t, half);
        let c = self.b.un(Un::FToU, t);
        let one = self.fimm(1.0);
        let ge1 = self.b.bin(Bin::FLe, one, x);
        let i255 = self.b.imm(255);
        let r = self.b.sel(ge1, i255, c);
        let zero = self.b.imm(0);
        let gt0 = self.b.bin(Bin::FLt, zero, x);
        self.b.sel(gt0, r, zero)
    }
    /// `v` into byte `m` (4..7) of `old`.
    fn merge_byte(&mut self, old: Id, b: Id, m: u8) -> Id {
        let s = 8 * (m as u32 - 4);
        let keep = self.b.bin_imm(Bin::And, old, !(0xff << s));
        let b = self.b.shl(b, s);
        self.b.bin(Bin::Or, keep, b)
    }
    fn cond(&mut self, c: u8) -> Id {
        match c {
            0 => {
                let m = self.b.simm(0);
                self.set_kn(m, NO_LANES);
                m
            }
            1 => {
                let m = self.b.simm(0xffff);
                self.set_kn(m, ALL_LANES);
                m
            }
            _ => {
                let f = self.b.flag([FZ, FN, FC][(c as usize - 2) / 2]);
                if c % 2 == 1 {
                    self.b.snot(f)
                } else {
                    f
                }
            }
        }
    }

    /// A read of port A or B: the value, and the C coefficient of a varying.
    fn read(&mut self, r: u8, b: bool) -> Option<(Id, Option<Id>)> {
        Some(match r {
            0..=31 => (self.rd(if b { RB } else { RA } + r as u16), None),
            raddr::UNIF => (self.arg(Fetch::Unif)?, None),
            raddr::VARY => {
                let v = self.input(Fetch::Vary)?;
                self.ninputs += 1;
                let c = self.b.input(self.ninputs - 1);
                (v, Some(c))
            }
            raddr::ELEM_QPU if b => {
                let k = match self.qpu_num {
                    Some(k) => k,
                    None => {
                        self.fetch.push(Fetch::QpuNum);
                        self.nargs += 1;
                        self.qpu_num = Some(self.nargs - 1);
                        self.nargs - 1
                    }
                };
                (self.b.arg(k), None)
            }
            raddr::ELEM_QPU => (self.b.lane(), None),
            raddr::XY_PIXEL => (self.input(if b { Fetch::PixelY } else { Fetch::PixelX })?, None),
            raddr::MS_REV => (self.input(if b { Fetch::RevFlag } else { Fetch::MsFlags })?, None),
            raddr::VPM => (self.input(Fetch::Vpm)?, None),
            // (the interpreter's `read` gives zero for the rest)
            raddr::MUTEX => return None,
            _ => (self.b.imm(0), None),
        })
    }

    /// [`crate::qpu::unpack`].
    fn unpack(&mut self, mode: u8, v: Id, float_in: bool) -> Id {
        match mode {
            0 => v,
            1 | 2 => {
                if float_in {
                    let h = if mode == 1 { self.b.bin_imm(Bin::And, v, 0xffff) } else { self.b.shr(v, 16) };
                    self.b.half_to_f32_ftz(h)
                } else if mode == 1 {
                    let t = self.b.shl(v, 16);
                    self.b.sar(t, 16)
                } else {
                    self.b.sar(v, 16)
                }
            }
            _ => {
                let byte = if mode == 3 {
                    self.b.shr(v, 24)
                } else {
                    let t = self.b.shr(v, 8 * (mode as u32 - 4));
                    self.b.bin_imm(Bin::And, t, 0xff)
                };
                if float_in {
                    let f = self.b.un(Un::UToF, byte);
                    let k = self.fimm(255.0);
                    self.b.bin(Bin::FDiv, f, k)
                } else if mode == 3 {
                    self.b.bin_imm(Bin::Mul, byte, 0x0101_0101)
                } else {
                    byte
                }
            }
        }
    }

    /// [`crate::qpu::add_op`] (`add_vec`).
    fn add_op(&mut self, o: u8, a: Id, b: Id) -> Id {
        match o {
            op::FADD | op::FSUB => self.fadd(a, b, o == op::FSUB),
            op::FMIN | op::FMAX => self.fminmax(o == op::FMAX, a, b),
            op::FMINABS | op::FMAXABS => {
                // [`crate::qpu::fminabs`], [`crate::qpu::fmaxabs`]: unsigned on the absolute bits
                let (aa, ab) = (self.b.bin_imm(Bin::And, a, 0x7fff_ffff), self.b.bin_imm(Bin::And, b, 0x7fff_ffff));
                let (na, nb) = (self.is_nan(aa), self.is_nan(ab));
                let max = o == op::FMAXABS;
                let r = self.b.bin(if max { Bin::UMax } else { Bin::UMin }, aa, ab);
                let r = self.b.sel(nb, if max { ab } else { aa }, r);
                self.b.sel(na, if max { aa } else { ab }, r)
            }
            op::FTOI => {
                // [`crate::qpu::ftoi`]: |x| from 2^31 (NaN, Inf) 0; -2^31 and ±FLT_MAX 0x80000000
                let i = self.b.un(Un::FToI, a);
                let m = self.b.bin_imm(Bin::And, a, 0x7fff_ffff);
                let lim = self.b.imm(0x4eff_ffff);
                let big = self.b.bin(Bin::ULt, lim, m);
                let zero = self.b.imm(0);
                let r = self.b.sel(big, zero, i);
                let fmax = self.b.bin_imm(Bin::IEq, m, 0x7f7f_ffff);
                let m31 = self.b.bin_imm(Bin::IEq, a, 0xcf00_0000);
                let special = self.b.bin(Bin::Or, fmax, m31);
                let min = self.b.imm(0x8000_0000);
                self.b.sel(special, min, r)
            }
            op::ITOF if self.ieee_add => self.b.un(Un::IToF, a),
            op::ITOF => {
                // [`crate::qpu::itof`]: |a| to float, one step back toward zero where that
                // rounded up (converted back it is larger), then a's sign
                let s = self.b.sar(a, 31);
                let t = self.b.bin(Bin::Xor, a, s);
                let m = self.b.bin(Bin::Sub, t, s);
                let f = self.b.un(Un::UToF, m);
                let back = self.b.un(Un::FToU, f);
                let up = self.b.bin(Bin::ULt, m, back);
                let f = self.b.bin(Bin::Add, f, up);
                let sign = self.b.bin_imm(Bin::And, a, 0x8000_0000);
                self.b.bin(Bin::Or, f, sign)
            }
            op::ADD => self.b.bin(Bin::Add, a, b),
            op::SUB => self.b.bin(Bin::Sub, a, b),
            op::SHR => self.b.bin(Bin::ShrU, a, b),
            op::ASR => self.b.bin(Bin::ShrS, a, b),
            op::ROR => self.b.bin(Bin::Ror, a, b),
            op::SHL => self.b.bin(Bin::Shl, a, b),
            op::MIN => self.b.bin(Bin::IMin, a, b),
            op::MAX => self.b.bin(Bin::IMax, a, b),
            op::AND => self.b.bin(Bin::And, a, b),
            op::OR => self.b.bin(Bin::Or, a, b),
            op::XOR => self.b.bin(Bin::Xor, a, b),
            op::NOT => self.b.un(Un::Not, a),
            op::CLZ => self.b.un(Un::Clz, a),
            op::A_V8ADDS => self.b.bin(Bin::V8AddSat, a, b),
            op::A_V8SUBS => self.b.bin(Bin::V8SubSat, a, b),
            _ => self.b.imm(0),
        }
    }

    /// [`crate::qpu::add_carry`]: not zero in the lanes where the operation sets C (`r` its
    /// result).
    fn add_carry(&mut self, o: u8, a: Id, b: Id, r: Id) -> Id {
        match o {
            op::ADD => self.b.bin(Bin::ULt, r, a),
            op::SUB => self.b.bin(Bin::ULt, a, b),
            op::SHR | op::ASR | op::SHL => {
                // the bit n - 1 (shl: 32 - n) of a, if n = b & 31 is not 0; the shifts take
                // their amount's low five bits
                let n = self.b.bin_imm(Bin::And, b, 31);
                let k = if o == op::SHL {
                    let k32 = self.b.imm(32);
                    self.b.bin(Bin::Sub, k32, n)
                } else {
                    let one = self.b.imm(1);
                    self.b.bin(Bin::Sub, n, one)
                };
                let s = self.b.bin(Bin::ShrU, a, k);
                let bit = self.b.bin_imm(Bin::And, s, 1);
                let n0 = self.b.bin_imm(Bin::IEq, n, 0);
                let zero = self.b.imm(0);
                self.b.sel(n0, zero, bit)
            }
            op::MIN | op::MAX => self.b.bin(Bin::ILt, b, a),
            op::FMIN | op::FMAX => {
                // [`crate::qpu::fminmax_carry`]
                let (aa, ab) = (self.b.bin_imm(Bin::And, a, 0x7fff_ffff), self.b.bin_imm(Bin::And, b, 0x7fff_ffff));
                let (na, nb) = (self.is_nan(aa), self.is_nan(ab));
                let (sa, sb) = (self.b.sar(a, 31), self.b.sar(b, 31));
                let (ta, tb) = (self.b.bin_imm(Bin::ULt, aa, 0x0080_0000), self.b.bin_imm(Bin::ULt, ab, 0x0080_0000));
                let tt = self.b.bin(Bin::And, ta, tb);
                let (ka, kb) = (self.fkey(a), self.fkey(b));
                let general = self.b.bin(Bin::ILt, kb, ka);
                let tiny = self.b.bin(Bin::ULt, ab, aa);
                let c = self.b.sel(tt, tiny, general);
                let c = self.b.sel(nb, sb, c);
                let both = self.b.bin(Bin::ILt, b, a);
                let pa = self.b.bin_imm(Bin::Xor, sa, 0xffff_ffff);
                let c_na = self.b.sel(nb, both, pa);
                self.b.sel(na, c_na, c)
            }
            op::FMINABS | op::FMAXABS => {
                let (aa, ab) = (self.b.bin_imm(Bin::And, a, 0x7fff_ffff), self.b.bin_imm(Bin::And, b, 0x7fff_ffff));
                self.b.bin(Bin::ULt, ab, aa)
            }
            _ => self.b.imm(0),
        }
    }

    /// [`crate::qpu::mul_op`] (`mul_vec`).
    fn mul_op(&mut self, o: u8, a: Id, b: Id) -> Id {
        match o {
            // a zero operand gives +0 ([`crate::qpu::fmul`])
            op::FMUL => {
                let (x, y) = (self.ftz(a), self.ftz(b));
                let r = self.b.bin(Bin::FMul, x, y);
                // a NaN operand: an infinity of the product's sign (a NaN product otherwise
                // comes only of Inf x 0, which the zero below decides); not needed where
                // neither operand can be a NaN
                let r = if self.kn(a) & self.kn(b) & NOT_NAN != 0 {
                    r
                } else {
                    let ok = self.b.bin(Bin::FEq, r, r);
                    // (a square's is +Inf)
                    let inf = if a == b {
                        self.b.imm(0x7f80_0000)
                    } else {
                        let sx = self.b.bin(Bin::Xor, a, b);
                        let sx = self.b.bin_imm(Bin::And, sx, 0x8000_0000);
                        self.b.bin_imm(Bin::Or, sx, 0x7f80_0000)
                    };
                    self.b.sel(ok, r, inf)
                };
                // (flushed after the select: the IR then sees the result flushed)
                let r = self.ftz(r);
                let ax = self.b.bin_imm(Bin::And, x, 0x7fff_ffff);
                let ay = self.b.bin_imm(Bin::And, y, 0x7fff_ffff);
                let m = self.b.bin(Bin::UMin, ax, ay);
                let zero = self.b.imm(0);
                let is0 = self.b.bin(Bin::IEq, m, zero);
                let r = self.b.sel(is0, zero, r);
                // never a NaN ([`crate::qpu::fmul`]); an infinity of an overflow or an infinite
                // operand
                self.set_kn(r, NOT_NAN);
                r
            }
            op::MUL24 => {
                let x = self.b.bin_imm(Bin::And, a, 0xff_ffff);
                let y = self.b.bin_imm(Bin::And, b, 0xff_ffff);
                self.b.bin(Bin::Mul, x, y)
            }
            op::V8MULD => self.b.bin(Bin::V8MulD, a, b),
            op::V8MIN => self.b.bin(Bin::V8Min, a, b),
            op::V8MAX => self.b.bin(Bin::V8Max, a, b),
            op::M_V8ADDS => self.b.bin(Bin::V8AddSat, a, b),
            op::M_V8SUBS => self.b.bin(Bin::V8SubSat, a, b),
            _ => self.b.imm(0),
        }
    }

    /// [`crate::qpu::pack_a`]: `sat` is the 32-bit saturating result of an add or subtract.
    fn pack_a(&mut self, mode: u8, old: Id, v: Id, float_out: bool, sat: Option<Id>) -> Id {
        let saturate = mode >= 8;
        match mode {
            0 => v,
            8 => sat.unwrap_or(v),
            1 | 2 | 9 | 10 => {
                let h = if float_out {
                    let x = self.ftz(v);
                    self.b.f32_to_half_ftz(x)
                } else if saturate {
                    let c = self.b.clamp(v, -32768, 32767);
                    self.b.bin_imm(Bin::And, c, 0xffff)
                } else {
                    self.b.bin_imm(Bin::And, v, 0xffff)
                };
                if mode == 1 || mode == 9 {
                    let keep = self.b.bin_imm(Bin::And, old, 0xffff_0000);
                    self.b.bin(Bin::Or, keep, h)
                } else {
                    let keep = self.b.bin_imm(Bin::And, old, 0xffff);
                    let h = self.b.shl(h, 16);
                    self.b.bin(Bin::Or, keep, h)
                }
            }
            _ => {
                let byte = if float_out {
                    self.unorm8(v)
                } else if saturate {
                    self.b.clamp(v, 0, 255)
                } else {
                    self.b.bin_imm(Bin::And, v, 0xff)
                };
                match mode & 7 {
                    3 => self.b.bin_imm(Bin::Mul, byte, 0x0101_0101),
                    m => self.merge_byte(old, byte, m),
                }
            }
        }
    }

    /// [`crate::qpu::pack_mul`].
    fn pack_mul(&mut self, mode: u8, old: Id, v: Id) -> Id {
        match mode {
            3 => {
                let b = self.unorm8(v);
                self.b.bin_imm(Bin::Mul, b, 0x0101_0101)
            }
            4..=7 => {
                let b = self.unorm8(v);
                self.merge_byte(old, b, mode)
            }
            _ => v,
        }
    }

    /// The current value of a destination ([`Qpu::peek`]).
    fn peek(&mut self, w: u8, file_a: bool) -> Id {
        match w {
            0..=31 => self.b.reg(if file_a { RA } else { RB } + w as u16),
            waddr::R0..=waddr::R3 => self.b.reg(ACC + (w - waddr::R0) as u16),
            waddr::R5 => self.b.reg(ACC + 5),
            _ => self.b.imm(0),
        }
    }

    /// A write to a destination in the lanes of `mask` ([`Qpu::write`]), or None if blocks
    /// cannot have it.
    fn write(&mut self, w: u8, file_a: bool, v: Id, mask: Id) -> Option<()> {
        match w {
            0..=31 => self.st(if file_a { RA } else { RB } + w as u16, v, mask),
            waddr::R0..=waddr::R3 => self.st(ACC + (w - waddr::R0) as u16, v, mask),
            waddr::TMU_NOSWAP | waddr::NOP | waddr::QUAD_XY => {}
            waddr::MS_FLAGS if !file_a => {}
            waddr::SFU_RECIP..=waddr::SFU_LOG => {
                let x = self.ftz(v);
                let y = match w {
                    waddr::SFU_RECIP => {
                        let one = self.fimm(1.0);
                        self.b.bin(Bin::FDiv, one, x)
                    }
                    waddr::SFU_RECIPSQRT => {
                        let s = self.b.un(Un::FSqrt, x);
                        let one = self.fimm(1.0);
                        self.b.bin(Bin::FDiv, one, s)
                    }
                    waddr::SFU_EXP => self.b.un(Un::Exp2, x),
                    _ => self.b.un(Un::Log2, x),
                };
                let y = self.ftz(y);
                self.st(ACC + 4, y, mask);
            }
            // r5's replication moves data between lanes: not in blocks
            waddr::R5 => return None,
            // the rest (TMU, TLB, VPM, uniforms address, host interrupt, mutex, multisample
            // flags) after the block, in order
            _ => {
                let out = self.effects.len() as u16 * 2;
                self.b.out(out, v);
                let m = self.b.expand(mask);
                self.b.out(out + 1, m);
                self.effects.push(Effect { w, file_a, out });
                self.blocked |= changes(w);
            }
        }
        Some(())
    }

    /// [`Qpu::write_result`].
    #[allow(clippy::too_many_arguments)]
    fn write_result(&mut self, i: &Inst, w: u8, file_a: bool, v: Id, mask: Id, float_out: bool, is_add: bool, sat: Option<Id>) -> Option<()> {
        if w == waddr::NOP {
            return Some(());
        }
        let v = if i.pm {
            if !is_add && i.pack != 0 {
                let old = self.peek(w, file_a);
                self.pack_mul(i.pack, old, v)
            } else {
                v
            }
        } else if i.pack != 0 && file_a && w < 32 {
            let old = self.b.reg(RA + w as u16);
            self.pack_a(i.pack, old, v, float_out, sat)
        } else {
            v
        };
        self.write(w, file_a, v, mask)
    }

    /// [`Qpu::set_flags`].
    fn set_flags(&mut self, r: Id, float: bool, carry: Option<Id>, mask: Id) {
        let (z, n, c) = if float {
            let x = self.ftz(r);
            let zero = self.b.imm(0);
            let z = self.b.bin(Bin::FEq, x, zero);
            let n = self.b.bin(Bin::FLt, x, zero);
            let c = self.b.bin(Bin::FLt, zero, x);
            (self.b.bits(z), self.b.bits(n), self.b.bits(c))
        } else {
            let zero = self.b.imm(0);
            let z = self.b.bin(Bin::IEq, r, zero);
            let n = self.b.bin(Bin::ILt, r, zero);
            let c = match carry {
                Some(c) => self.b.bits(c),
                None => self.b.simm(0),
            };
            (self.b.bits(z), self.b.bits(n), c)
        };
        self.b.store_flag(FZ, z, mask);
        self.b.store_flag(FN, n, mask);
        self.b.store_flag(FC, c, mask);
    }

    fn alu(&mut self, i: &Inst) -> Option<()> {
        let small = i.sig == sig::SMALL_IMM;
        if i.raddr_a == raddr::MUTEX || (!small && i.raddr_b == raddr::MUTEX) || (small && i.raddr_b == 48) {
            return None;
        }
        let (va, r5a) = if i.raddr_a != raddr::NOP { self.read(i.raddr_a, false)? } else { (self.b.imm(0), None) };
        let (vb, r5b) = if small {
            (self.konst(small_imm(i.raddr_b)), None)
        } else if i.raddr_b != raddr::NOP {
            self.read(i.raddr_b, true)?
        } else {
            (self.b.imm(0), None)
        };
        let r5 = r5b.or(r5a);
        let (af, mf) = (add_float_in(i.op_add), i.op_mul == op::FMUL);
        let operand = |l: &mut Lower, mux: u8, float_in: bool| -> Id {
            let raw = match mux {
                0..=5 => l.rd(ACC + mux as u16),
                6 => va,
                _ => vb,
            };
            if i.unpack != 0 && ((!i.pm && mux == 6) || (i.pm && mux == 4)) {
                l.unpack(i.unpack, raw, float_in)
            } else {
                raw
            }
        };
        let sat32 = !i.pm && i.pack == 8;
        let add = if i.op_add != op::A_NOP {
            let (a, b) = (operand(self, i.add_a, af), operand(self, i.add_b, af));
            let r = self.add_op(i.op_add, a, b);
            // what is known of the result, beyond fadd/fsub's own: itof's is a finite float; a
            // move (`or x, x`, `and x, x`, `fmin`/`fmax x, x`: x as it is) keeps x's
            match i.op_add {
                op::ITOF => self.set_kn(r, NOT_NAN | FINITE),
                op::OR | op::AND | op::FMIN | op::FMAX if a == b && r != a => self.set_kn(r, self.kn(a)),
                _ => {}
            }
            let carry = if !i.sf || add_flags_float(i.op_add) { None } else { Some(self.add_carry(i.op_add, a, b, r)) };
            let sat = if sat32 && (i.op_add == op::ADD || i.op_add == op::SUB) { Some(self.sat32(i.op_add == op::SUB, a, b, r)) } else { None };
            Some((r, carry, sat))
        } else {
            None
        };
        let mul = if i.op_mul != op::M_NOP {
            let (mut a, mut b) = (operand(self, i.mul_a, mf), operand(self, i.mul_b, mf));
            if small && i.raddr_b > 48 {
                let n = (i.raddr_b - 48) as usize;
                a = self.b.rotate(a, n);
                b = self.b.rotate(b, n);
            }
            let r = self.mul_op(i.op_mul, a, b);
            // (`v8min x, x` and `v8max x, x` move x)
            if matches!(i.op_mul, op::V8MIN | op::V8MAX) && a == b && r != a {
                self.set_kn(r, self.kn(a));
            }
            Some(r)
        } else {
            None
        };
        let ma = self.cond(i.cond_add);
        let mm = self.cond(i.cond_mul);
        if let Some((r, _, sat)) = add {
            self.write_result(i, i.waddr_add, !i.ws, r, ma, add_float_out(i.op_add), true, sat)?;
        }
        if let Some(r) = mul {
            self.write_result(i, i.waddr_mul, i.ws, r, mm, i.op_mul == op::FMUL, false, None)?;
        }
        if let Some(c) = r5 {
            self.st_all(ACC + 5, c);
        }
        if i.sf {
            if let Some((r, carry, _)) = add {
                self.set_flags(r, add_flags_float(i.op_add), carry, ma);
            } else if let Some(r) = mul {
                self.set_flags(r, i.op_mul == op::FMUL, None, mm);
            }
        }
        Some(())
    }

    fn ldi(&mut self, i: &Inst, mode: u8) -> Option<()> {
        let lanes: [u32; 16] = match mode {
            1 => std::array::from_fn(|l| {
                let x = (i.imm >> (16 + l) & 1) << 1 | (i.imm >> l & 1);
                ((x as i32) << 30 >> 30) as u32
            }),
            3 => std::array::from_fn(|l| (i.imm >> (16 + l) & 1) << 1 | (i.imm >> l & 1)),
            _ => [i.imm; 16],
        };
        let v = self.b.vconst(lanes);
        // (as floats: the per-element signed -1 and -2 are NaNs, 0xffffffff and 0xfffffffe)
        self.set_kn(v, lanes.iter().fold(NOT_NAN | FINITE, |k, &x| k & known_of(x)));
        let ma = self.cond(i.cond_add);
        let mm = self.cond(i.cond_mul);
        self.write_result(i, i.waddr_add, !i.ws, v, ma, false, true, None)?;
        self.write_result(i, i.waddr_mul, i.ws, v, mm, false, false, None)?;
        if i.sf {
            self.set_flags(v, false, None, ma);
        }
        Some(())
    }

    /// One instruction, or None (and nothing of it) if blocks cannot have it.
    fn mark(&self) -> LMark {
        (self.b.mark(), self.fetch.len(), self.nargs, self.ninputs, self.qpu_num, self.effects.len(), self.blocked, self.regs)
    }
    fn reset(&mut self, m: LMark) {
        let (mark, nf, na, ni, q, ne, bl, regs) = m;
        self.b.reset(mark);
        // (ids from here on are made again: what was known of them goes)
        self.known.truncate(self.b.len());
        self.regs = regs;
        self.fetch.truncate(nf);
        self.effects.truncate(ne);
        (self.nargs, self.ninputs, self.qpu_num, self.blocked) = (na, ni, q, bl);
    }

    fn inst(&mut self, i: &Inst) -> Option<()> {
        let m = self.mark();
        let r = self.inst_inner(i);
        if r.is_none() {
            self.reset(m);
        }
        r
    }

    fn inst_inner(&mut self, i: &Inst) -> Option<()> {
        match i.kind {
            Kind::Branch | Kind::Sem(..) => return None,
            Kind::Ldi(mode) => return self.ldi(i, mode),
            Kind::Alu => {}
        }
        if !matches!(
            i.sig,
            sig::BREAK
                | sig::NONE
                | sig::THRSW
                | sig::WAIT_SCORE
                | sig::UNLOCK_SCORE
                | sig::LAST_THRSW
                | sig::SMALL_IMM
                | sig::LOAD_TMU0
                | sig::LOAD_TMU1
                | sig::COLOR_LOAD
                | sig::COVERAGE_LOAD
                | sig::ALPHA_MASK_LOAD
                | sig::PROG_END
                | sig::COLOR_LOAD_END
        ) {
            return None;
        }
        self.alu(i)?;
        let r4 = match i.sig {
            sig::COLOR_LOAD | sig::COLOR_LOAD_END => Some(Fetch::ColorLoad),
            sig::LOAD_TMU0 => Some(Fetch::Tmu(0)),
            sig::LOAD_TMU1 => Some(Fetch::Tmu(1)),
            sig::COVERAGE_LOAD => Some(Fetch::CoverageLoad),
            sig::ALPHA_MASK_LOAD => Some(Fetch::AlphaMaskLoad),
            _ => None,
        };
        if let Some(f) = r4 {
            let v = self.input(f)?;
            self.st_all(ACC + 4, v);
        }
        Some(())
    }
}

/// The IR of the longest run of instructions from the start of `words` that blocks can have
/// (at most `MAX_INSNS`), and how many those are.
pub fn lower(words: &[u64]) -> (usize, simd_jit::Block, Vec<Fetch>) {
    let (l, n, _) = run_of(crate::qpu::ieee_add(), |k| words.get(k as usize).copied());
    (n, l.b.finish(), l.fetch)
}

type LMark = (simd_jit::Mark, usize, u16, u16, Option<u16>, usize, u8, [u8; NREGS]);

/// The lowering of the longest run of instructions blocks can have (`word(k)`: the k-th from
/// the start), at most `MAX_INSNS`: how many, and whether the program ends with them. A program
/// end is in a block only with its two delay slots, which then end the block; else the block
/// ends before it.
fn run_of(ieee_add: bool, mut word: impl FnMut(u32) -> Option<u64>) -> (Lower, usize, bool) {
    let mut l = Lower::new(ieee_add);
    let mut n = 0;
    // the program end in the run, and where the lowering was before it
    let mut end: Option<(usize, LMark)> = None;
    while n < MAX_INSNS && l.b.len() < simd_jit::ir::MAX_NODES - 600 {
        let Some(w) = word(n as u32) else { break };
        let i = decode(w);
        let ends = matches!(i.kind, Kind::Alu) && (i.sig == sig::PROG_END || i.sig == sig::COLOR_LOAD_END);
        let m = l.mark();
        if (ends && end.is_some()) || l.inst(&i).is_none() {
            break;
        }
        if ends {
            end = Some((n, m));
        }
        n += 1;
        if end.is_some_and(|(k, _)| n == k + 3) {
            return (l, n, true);
        }
    }
    if let Some((k, m)) = end {
        // (the delay slots could not follow it into the block)
        l.reset(m);
        n = k;
    }
    (l, n, false)
}

/// Compiled blocks (shared by all workers and jobs): by their instruction words, and by address
/// and first word with the words the lowering read there (so a slot-table miss at an address
/// seen before only compares words: no lowering, no hashing of the words, a shared lock).
#[derive(Default)]
struct Tables {
    by_words: HashMap<(bool, Key), Option<Arc<Block>>>,
    by_pc: HashMap<(bool, u32, u64), (Vec<u64>, Option<Arc<Block>>)>,
}
/// (the tables' keys have the mode, `SBC_VC4_IEEE_ADD`, too: blocks of the two modes are apart)
type Key = Vec<u64>;
static CACHE: RwLock<Option<Tables>> = RwLock::new(None);

#[cfg(test)]
thread_local! {
    /// Runs lowered on this thread (to test that a miss at a known address does not lower).
    pub(crate) static LOWERED: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}
/// Blocks kept; past that the cache starts again (their code is freed once no worker holds
/// them).
const CACHE_MAX: usize = 1 << 14;

/// Empties the shared block cache (the random checks, between programs: in the browser build
/// their harness takes the table slots of earlier programs' blocks back).
pub(crate) fn clear_cache() {
    *CACHE.write().unwrap_or_else(|e| e.into_inner()) = None;
}

/// The block at `pc` for the mode `ieee_add` ([`crate::qpu::ieee_add`]), compiled or from the
/// cache; None if fewer than `MIN_INSNS` instructions there can be one.
fn block_at(pc: u32, mem: &mut Mem, ieee_add: bool) -> Option<Arc<Block>> {
    let word = |mem: &mut Mem, k: u32| {
        let a = pc.wrapping_add(8 * k);
        mem.r32(a) as u64 | (mem.r32(a.wrapping_add(4)) as u64) << 32
    };
    let w0 = word(mem, 0);
    // lowered here before and the words it read are still there: the same block
    if let Some(t) = CACHE.read().unwrap_or_else(|e| e.into_inner()).as_ref() {
        if let Some((read, b)) = t.by_pc.get(&(ieee_add, pc, w0)) {
            if read.iter().enumerate().all(|(k, &w)| word(mem, k as u32) == w) {
                return b.clone();
            }
        }
    }
    // the run's length first (lowering is cheap next to compiling); no lock held from here to
    // the end of compiling
    #[cfg(test)]
    LOWERED.with(|c| c.set(c.get() + 1));
    let mut read = Vec::with_capacity(32);
    let (l, n, ends) = run_of(ieee_add, |k| {
        let w = word(mem, k);
        read.push(w);
        Some(w)
    });
    let words: Key = read[..n].to_vec();
    let found = if words.len() < MIN_INSNS {
        Some(None)
    } else {
        CACHE.read().unwrap_or_else(|e| e.into_inner()).as_ref().and_then(|t| t.by_words.get(&(ieee_add, words.clone())).cloned())
    };
    let b = match found {
        Some(b) => b,
        None => {
            let block = l.b.finish();
            let code = simd_jit::Code::new(block);
            if dump() {
                let mut kinds = std::collections::BTreeMap::<String, usize>::new();
                for n in &code.block.ir {
                    let k = format!("{n:?}");
                    let k = match n {
                        simd_jit::Node::Un(op, _) => format!("Un {op:?}"),
                        simd_jit::Node::Bin(op, ..) => format!("Bin {op:?}"),
                        _ => k[..k.find('(').unwrap_or(k.len())].to_string(),
                    };
                    *kinds.entry(k).or_default() += 1;
                }
                let next = word(mem, words.len() as u32);
                eprintln!("vc4 jit: block at {pc:#x}, {} instructions, {} nodes, {} bytes of code\n{}\n  {kinds:?}\n  then: {}", words.len(), code.block.ir.len(), code.code_bytes(),
                          words.iter().map(|&w| format!("  {}", crate::disasm::disasm(w))).collect::<Vec<_>>().join("\n"), if ends { "the program's end".into() } else { crate::disasm::disasm(next) });
            }
            BLOCKS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            code.compiled().then(|| Arc::new(Block { code, len: words.len() as u32, fetch: l.fetch, words: words.clone(), effects: l.effects, ends }))
        }
    };
    let mut t = CACHE.write().unwrap_or_else(|e| e.into_inner());
    let t = t.get_or_insert_with(Tables::default);
    if t.by_words.len() >= CACHE_MAX || t.by_pc.len() >= 2 * CACHE_MAX {
        t.by_words.clear();
        t.by_pc.clear();
    }
    // (another worker may have compiled the same words meanwhile: one block for them)
    let b = if words.len() < MIN_INSNS { b } else { t.by_words.entry((ieee_add, words)).or_insert(b).clone() };
    t.by_pc.insert((ieee_add, pc, w0), (read, b.clone()));
    b
}

// ---------------------------------------------------------------------------- running

/// Whether memory at `pc` still holds the block's instructions.
fn same_words(b: &Block, pc: u32, mem: &mut Mem) -> bool {
    b.words.iter().enumerate().all(|(k, &w)| {
        let a = pc.wrapping_add(8 * k as u32);
        (mem.r32(a) as u64 | (mem.r32(a.wrapping_add(4)) as u64) << 32) == w
    })
}

/// A worker's blocks by address (direct-mapped, as its decoded instructions), and the buffers
/// a block's fetches go into.
#[derive(Default)]
pub struct Cache {
    tags: Vec<u32>,
    slots: Vec<Option<Arc<Block>>>,
    /// slots to check against memory before they are used (memory may have changed between
    /// jobs: a block is kept if its instruction words are still there)
    stale: Vec<bool>,
    args: Vec<u32>,
    inputs: Vec<V>,
    outputs: Vec<V>,
    /// blocks run and their instructions (added to the global counts when the cache is cleared)
    runs: u64,
    insns: u64,
    /// the mode its slots' blocks were compiled for ([`crate::qpu::ieee_add`]): a QPU of the
    /// other mode empties them
    ieee_add: bool,
}

const SLOTS: usize = 4096;

impl Drop for Cache {
    fn drop(&mut self) {
        self.count();
    }
}

impl Cache {
    /// Blocks this cache ran since it was last cleared.
    pub fn runs(&self) -> u64 {
        self.runs
    }

    /// A new job: every slot is checked against memory again before it is used.
    pub fn clear(&mut self) {
        self.stale.iter_mut().for_each(|s| *s = true);
        self.count();
    }

    /// This cache's counts into the global ones.
    fn count(&mut self) {
        RUNS.fetch_add(std::mem::take(&mut self.runs), std::sync::atomic::Ordering::Relaxed);
        INSNS.fetch_add(std::mem::take(&mut self.insns), std::sync::atomic::Ordering::Relaxed);
    }

    /// Runs the block at the QPU's instruction if there is one of at most `left` instructions:
    /// how many it ran (0: none, the interpreter goes on), and whether the program ended.
    #[inline]
    pub fn run(&mut self, q: &mut Qpu, mem: &mut Mem, env: &mut dyn Env, left: u64) -> (u32, bool) {
        if self.tags.is_empty() {
            self.tags = vec![u32::MAX; SLOTS];
            self.slots = vec![None; SLOTS];
            self.stale = vec![false; SLOTS];
        }
        if q.ieee_add != self.ieee_add {
            self.ieee_add = q.ieee_add;
            self.tags.iter_mut().for_each(|t| *t = u32::MAX);
        }
        let k = (q.pc >> 3) as usize & (SLOTS - 1);
        if self.tags[k] != q.pc || (self.stale[k] && !self.slots[k].as_ref().is_some_and(|b| same_words(b, q.pc, mem))) {
            self.tags[k] = q.pc;
            self.slots[k] = block_at(q.pc, mem, q.ieee_add);
        }
        self.stale[k] = false;
        let Some(b) = &self.slots[k] else { return (0, false) };
        if b.len as u64 > left {
            return (0, false);
        }
        self.args.clear();
        self.inputs.clear();
        for f in &b.fetch {
            match *f {
                Fetch::Unif => self.args.push(q.uniform(mem)),
                Fetch::QpuNum => self.args.push(q.num),
                Fetch::Vary => {
                    let (v, c) = env.vary();
                    self.inputs.push(v);
                    self.inputs.push(c);
                }
                Fetch::PixelX => self.inputs.push(env.pixel_xy().0),
                Fetch::PixelY => self.inputs.push(env.pixel_xy().1),
                Fetch::MsFlags => self.inputs.push(env.ms_flags()),
                Fetch::RevFlag => self.inputs.push(env.rev_flag()),
                Fetch::Tmu(t) => {
                    let v = q.tmu[t as usize].fifo.pop_front().unwrap_or_else(|| {
                        crate::log_first("vc4: TMU load with no request outstanding");
                        ZERO
                    });
                    self.inputs.push(v);
                }
                Fetch::ColorLoad => self.inputs.push(env.color_load()),
                Fetch::CoverageLoad => self.inputs.push(env.coverage_load()),
                Fetch::AlphaMaskLoad => self.inputs.push(env.alpha_mask_load()),
                Fetch::Vpm => {
                    let v = q.vpm_read(env);
                    self.inputs.push(v);
                }
            }
        }
        let mut flags = [q.z as u32, q.n as u32, q.c as u32];
        self.outputs.resize(2 * b.effects.len(), ZERO);
        b.code.run(q.regs_mut(), &mut flags, &self.args, &self.inputs, &mut self.outputs);
        (q.z, q.n, q.c) = (flags[0] as u16, flags[1] as u16, flags[2] as u16);
        for e in &b.effects {
            let m = &self.outputs[e.out as usize + 1];
            let mask = (0..16).fold(0u16, |a, i| a | ((m[i] != 0) as u16) << i);
            q.write(e.w, e.file_a, &self.outputs[e.out as usize], mask, mem, env);
        }
        q.pc = q.pc.wrapping_add(8 * b.len);
        q.insns += b.len as u64;
        self.runs += 1;
        self.insns += b.len as u64;
        (b.len, b.ends)
    }
}
