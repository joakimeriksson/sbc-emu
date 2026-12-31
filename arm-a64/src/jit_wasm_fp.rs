//! Floating point and Advanced SIMD for the WebAssembly block JIT (`jit_wasm.rs`): the
//! instructions compilers use most, as wasm's own f32/f64 and v128 operations.
//!
//! What wasm does not give, and how the results stay the interpreter's:
//!
//! - **FPSR's exception flags.** wasm has none, so compiled code does not raise them. A program
//!   that looks (any FPSR access at EL0; the kernel only saves and restores it) turns native
//!   arithmetic off for the rest of the run (`Cpu::wasm_fp_mode`): from there on every FP
//!   instruction runs in the interpreter with exact flags. `feclearexcept` comes before the
//!   arithmetic it is about, so its flags are exact too.
//! - **FPCR.** Compiled for round to nearest without default NaNs; FZ (which audio programs set)
//!   is done here by flushing operands and results. Other modes run in the interpreter. The mode
//!   is part of a block's key. Arm detects tininess before rounding: a result that comes out as
//!   the least normal number may have been a flushed one, and the interpreter decides.
//! - **NaNs.** wasm leaves a NaN result's bits to the host. On an AArch64 host they are Arm's; when
//!   a check at start finds they are not (x86-64), an instruction whose result is a NaN is run
//!   again by the interpreter.
//! - **Fused multiply-add.** wasm's relaxed SIMD has it where the page says so (`set_fused`:
//!   it must have checked that the engine knows the instruction and that it does not round
//!   twice). Without it singles go through f64 with rounding to odd in between, which gives the
//!   same bits, and doubles run in the interpreter.
//!
//! Anything not here goes to the interpreter, one instruction at a time.
use crate::cpu::Cpu;
use crate::jit_wasm::{Dst, Flags, Form, F32, F64, I32, V128, W};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering::Relaxed};

static FUSED: AtomicBool = AtomicBool::new(false);
/// The page has a fused `f32x4.relaxed_madd` (and the rest of its family). Before the first block
/// is compiled.
pub fn set_fused(on: bool) { FUSED.store(on, Relaxed); }
static FLAGS_WANTED: AtomicBool = AtomicBool::new(false);
/// The guest's EL0 has touched FPSR.
pub(crate) fn flags_wanted() { FLAGS_WANTED.store(true, Relaxed); }

static KNOWN: AtomicU8 = AtomicU8::new(0);
/// Tests: compile as for a host whose NaNs are not Arm's (`true`), or as the host is.
pub fn assume_foreign_nans(on: bool) { KNOWN.store(if on { 2 } else { 0 }, Relaxed); }
/// Whether the host's NaN results are Arm's: the default NaN positive, a signalling operand
/// quietened and first, else the first operand.
fn host_nans() -> bool {
    if KNOWN.load(Relaxed) == 0 {
        let v = std::hint::black_box([0u32, 0x7fc0_1234, 0xffc0_5678, 0x7f80_0001].map(f32::from_bits));
        let r = std::hint::black_box([v[0] / v[0], v[1] + v[2], v[2] * v[1], v[1] + v[3], v[2] - v[0]]).map(f32::to_bits);
        KNOWN.store(if r == [0x7fc0_0000, 0x7fc0_1234, 0xffc0_5678, 0x7fc0_0001, 0xffc0_5678] { 1 } else { 2 }, Relaxed);
    }
    KNOWN.load(Relaxed) == 1
}

impl Cpu {
    /// How FP arithmetic is compiled now: 0 not (the interpreter), 1 natively, 2 natively with
    /// flush-to-zero. The kernel's code is one for all FPCRs, the programs' (it hardly calculates).
    pub(crate) fn wasm_fp_mode(&self) -> u64 {
        if self.el != 0 { return 0; }
        if self.fpcr & (3 << 22 | 1 << 25) != 0 || FLAGS_WANTED.load(Relaxed) { 0 } else if self.fpcr >> 24 & 1 != 0 { 2 } else { 1 }
    }
}

fn bits(x: u32, hi: u32, lo: u32) -> u32 { (x >> lo) & ((1u32 << (hi - lo + 1)) - 1) }
fn bit(x: u32, b: u32) -> bool { (x >> b) & 1 != 0 }

const LOW: u128 = u64::MAX as u128;
/// `v` in every 32- or 64-bit lane
fn splat(d: bool, v: u64) -> u128 { if d { v as u128 | (v as u128) << 64 } else { (0..4).map(|k| (v as u128) << (32 * k)).sum() } }

impl W {
    pub(crate) fn low_half(&mut self) { self.v128c(LOW); self.simd(78); }

    fn min_normal(&mut self, d: bool) { if d { self.f64c(1 << 52) } else { self.f32c(1 << 23) } }
    /// FZ: the scalar on the stack, a denormal as a zero of its sign.
    fn flush(&mut self, d: bool) {
        let t = self.tmp(if d { F64 } else { F32 }, 0);
        self.lset(t);
        if d { self.f64c(0) } else { self.f32c(0) }
        self.lget(t); self.op(if d { 0xa6 } else { 0x98 });
        self.lget(t);
        self.lget(t); self.op(if d { 0x99 } else { 0x8b }); self.min_normal(d); self.op(if d { 0x63 } else { 0x5d });
        self.op(0x1b);
    }
    /// The same for every lane of the vector on the stack.
    fn flush_v(&mut self, d: bool) {
        let t = self.tmp(V128, 0);
        self.lset(t);
        self.lget(t);
        self.lget(t); self.simd(if d { 236 } else { 224 }); self.v128c(splat(d, if d { 1 << 52 } else { 1 << 23 })); self.simd(if d { 73 } else { 67 });
        self.v128c(splat(d, if d { i64::MAX as u64 } else { 0x7fff_ffff })); self.simd(78);
        self.simd(79);
    }
    /// A scalar operand, as arithmetic reads it.
    fn fp_in(&mut self, r: u32, d: bool) {
        let f = if d { Form::D } else { Form::S };
        self.get_v(r, f);
        if self.fz && !self.is_flushed(r, f) { self.flush(d); }
    }
    fn fp_in_v(&mut self, r: u32, d: bool) { self.get_v(r, Form::V); if self.fz { self.flush_v(d); } }
    /// The scalar result on the stack into Vd; `check`: a NaN may not be Arm's.
    fn fp_out(&mut self, rd: u32, d: bool, pc: u64, check: bool) {
        let f = if d { Form::D } else { Form::S };
        if check || self.fz {
            // not Arm's NaN, or (FZ) the least normal number, which may have been rounded up to:
            // Arm looks before it rounds, and gives zero
            let (t, z) = (self.tmp(if d { F64 } else { F32 }, 1), self.tmp(I32, 0));
            self.lset(t);
            if self.fz {
                self.lget(t); self.op(if d { 0x99 } else { 0x8b }); self.min_normal(d); self.op(if d { 0x61 } else { 0x5b }); self.lset(z);
                self.lget(t); self.flush(d); self.lset(t);
                self.lget(z);
            }
            if check { self.lget(t); self.lget(t); self.op(if d { 0x62 } else { 0x5c }); if self.fz { self.op(0x72); } }
            self.nan_or(t, Dst::V(rd, f), pc);
        } else { self.set_v(rd, f); }
        if self.fz { self.set_flushed(rd, f); }
    }
    /// i32 on the stack: nonzero, the interpreter does it; zero, the value in `t` is the result.
    fn nan_or(&mut self, t: u32, dst: Dst, pc: u64) {
        let Dst::V(r, f) = dst else { unreachable!() };
        self.op(0x04); self.op(0x40);
        self.slow_path(pc, &[dst]);
        self.op(0x05);
        let l = self.v_local(r, f);
        self.lget(t); self.lset(l);
        self.op(0x0b);
        self.wrote_v(r, f);
    }
    /// The vector result on the stack into Vd: `lanes` bytes of it (16, 8, or a scalar's 4),
    /// after FZ (`Some(double)`: an arithmetic result).
    fn out_v(&mut self, rd: u32, keep: u32, fp: Option<bool>, pc: u64) {
        let z = self.tmp(I32, 0);
        if let (Some(d), true) = (fp, self.fz) {
            // (`fp_out`'s rule for the least normal number)
            let t = self.tmp(V128, 1);
            self.lset(t);
            self.lget(t); self.simd(if d { 236 } else { 224 }); self.v128c(splat(d, if d { 1 << 52 } else { 1 << 23 })); self.simd(if d { 71 } else { 65 });
            if keep < 16 { self.v128c((1u128 << (8 * keep)) - 1); self.simd(78); }
            self.simd(83); self.lset(z);
            self.lget(t); self.flush_v(d);
        }
        match keep { 16 => {} 8 => self.low_half(), n => { self.v128c((1u128 << (8 * n)) - 1); self.simd(78); } }
        match fp {
            Some(d) if self.fz || !host_nans() => {
                let t = self.tmp(V128, 1);
                self.lset(t);
                if self.fz { self.lget(z); }
                if !host_nans() { self.lget(t); self.lget(t); self.simd(if d { 72 } else { 66 }); self.simd(83); if self.fz { self.op(0x72); } }
                self.nan_or(t, Dst::V(rd, Form::V), pc);
            }
            _ => self.set_v(rd, Form::V),
        }
    }
    fn shuffle(&mut self, lanes: [u8; 16]) { self.simd(13); self.c.extend_from_slice(&lanes); }
    /// Even (or odd) elements of `es` bits of the two vectors on the stack; for 64-bit vectors
    /// (`q` false) those of their low halves, in the low half.
    fn unzip(&mut self, es: u32, q: bool, odd: bool) {
        let b = es / 8;
        let half = if q { 16 } else { 8 };
        self.shuffle(std::array::from_fn(|k| {
            let (k, n) = (k as u32, half / b); // n elements a vector
            let e = k / b % n * 2 + odd as u32;
            ((if e >= n { 16 + (e - n) * b } else { e * b }) + k % b) as u8
        }));
    }
}

/// wasm opcodes of lane operations by element size log2 (0 bytes .. 3 doublewords); 0: none
const ADD: [u32; 4] = [110, 142, 174, 206];
const SUB: [u32; 4] = [113, 145, 177, 209];
const MUL: [u32; 4] = [0, 149, 181, 213];
const EQ: [u32; 4] = [35, 45, 55, 214];
const GT_S: [u32; 4] = [39, 49, 59, 217];
const GT_U: [u32; 4] = [40, 50, 60, 0];
const GE_S: [u32; 4] = [43, 53, 63, 219];
const GE_U: [u32; 4] = [44, 54, 64, 0];
const MIN_S: [u32; 4] = [118, 150, 182, 0];
const MIN_U: [u32; 4] = [119, 151, 183, 0];
const MAX_S: [u32; 4] = [120, 152, 184, 0];
const MAX_U: [u32; 4] = [121, 153, 185, 0];
const SHL: [u32; 4] = [107, 139, 171, 203];
const SHR_S: [u32; 4] = [108, 140, 172, 204];
const SHR_U: [u32; 4] = [109, 141, 173, 205];
const ABS: [u32; 4] = [96, 128, 160, 192];
const NEG: [u32; 4] = [97, 129, 161, 193];
const SPLAT: [u32; 4] = [15, 16, 17, 18];
/// low halves widened, signed (+1: the high halves; +2: unsigned)
const WIDEN: [u32; 3] = [135, 167, 199];

/// FP/SIMD data processing in wasm; false = not handled here. `fp`: arithmetic too (`wasm_fp_mode`),
/// otherwise only what moves bits.
pub(crate) fn simd(w: &mut W, i: u32, pc: u64, fp: bool) -> bool {
    let (rd, rn, rm) = (i & 31, bits(i, 9, 5), bits(i, 20, 16));
    if bits(i, 30, 24) == 0b0011110 { return scalar(w, i, pc, fp); }
    if bits(i, 31, 24) == 0b0001_1111 { return fp && bits(i, 23, 22) < 2 && fma(w, i, pc); }
    if bit(i, 31) { return false; }
    let q = bit(i, 30);
    let u = bit(i, 29);
    let size = bits(i, 23, 22);
    let vec = bits(i, 28, 24) == 0b01110;
    let sc = q && bits(i, 28, 24) == 0b11110;
    if vec || sc {
        let keep = if sc { 1 << size } else if q { 16 } else { 8 };
        if bit(i, 21) && bit(i, 10) { return three_same(w, i, pc, fp, sc); }
        if bit(i, 21) && bits(i, 20, 17) == 0 && bits(i, 11, 10) == 0b10 { return two_misc(w, i, pc, fp, sc); }
        if bit(i, 21) && bits(i, 20, 17) == 0b1000 && bits(i, 11, 10) == 0b10 {
            let opc = bits(i, 16, 12);
            if sc {
                // pairs into a scalar: ADDP (doubleword), FADDP, F{MAX,MIN}[NM]P go by the vector forms
                return match (u, opc) {
                    (false, 0b11011) if size == 3 => { w.get_v(rn, Form::V); w.get_v(rn, Form::V); w.get_v(rn, Form::V); w.shuffle(std::array::from_fn(|k| (k as u8 + 8) % 16)); w.simd(206); w.out_v(rd, 8, None, pc); true }
                    (true, 0b01101) if fp && size < 2 => {
                        let d = size == 1;
                        w.fp_in_v(rn, d);
                        let t = w.tmp(V128, 2);
                        w.lset(t);
                        for k in 0..2 { w.lget(t); w.simd(if d { 33 } else { 31 }); w.op(k); }
                        w.op(if d { 0xa0 } else { 0x92 });
                        w.fp_out(rd, d, pc, !host_nans());
                        true
                    }
                    _ => false,
                };
            }
            // across the lanes: fold the vector onto itself
            let ops = match (u, opc) { (false, 0b11011) => ADD, (false, 0b01010) => MAX_S, (true, 0b01010) => MAX_U, (false, 0b11010) => MIN_S, (true, 0b11010) => MIN_U, _ => return false };
            if size == 3 || (size == 2 && !q) { return false; }
            let t = w.tmp(V128, 2);
            w.get_v(rn, Form::V); w.lset(t);
            let mut n = if q { 8u8 } else { 4 };
            while n >= 1 << size {
                w.lget(t); w.lget(t); w.lget(t); w.shuffle(std::array::from_fn(|k| (k as u8 + n) % 16)); w.simd(ops[size as usize]); w.lset(t);
                n /= 2;
            }
            w.lget(t);
            w.out_v(rd, 1 << size, None, pc);
            return true;
        }
        if vec && bit(i, 21) && bits(i, 11, 10) == 0 { return three_diff(w, i, pc); }
        if (vec && !u || sc && !u) && bits(i, 23, 21) == 0 && bit(i, 10) && !bit(i, 15) {
            // copies; sc has bit 29 clear too: DUP (element, scalar)
            let imm5 = rm;
            if imm5 & 15 == 0 { return false; }
            let s = imm5.trailing_zeros();
            let lane = (imm5 >> (s + 1)) as u8;
            let b = 1u8 << s;
            return match (sc, bits(i, 14, 11)) {
                (true, 0) => {
                    match s { 2 => { w.get_v(rn, Form::V); w.simd(31); w.op(lane); w.set_v(rd, Form::S); }
                              3 => { w.get_v(rn, Form::V); w.simd(33); w.op(lane); w.set_v(rd, Form::D); }
                              _ => return false }
                    true
                }
                (false, 0) => {
                    if s == 3 && !q { return false; }
                    w.get_v(rn, Form::V); w.get_v(rn, Form::V);
                    w.shuffle(std::array::from_fn(|k| lane * b + k as u8 % b));
                    w.out_v(rd, keep, None, pc);
                    true
                }
                (false, 1) => {
                    if s == 3 && !q { return false; }
                    w.get_x(rn, false); if s < 3 { w.op(0xa7); }
                    w.simd(SPLAT[s as usize]);
                    w.out_v(rd, keep, None, pc);
                    true
                }
                (false, 3) if q => {
                    w.get_v(rd, Form::V); w.get_x(rn, false); if s < 3 { w.op(0xa7); }
                    w.simd([23, 26, 28, 30][s as usize]); w.op(lane);
                    w.set_v(rd, Form::V);
                    true
                }
                // SMOV, UMOV
                (false, 5) if s < 3 && (s < 2 || q) => {
                    w.get_v(rn, Form::V);
                    w.simd([21, 24, 27][s as usize]); w.op(lane); w.op(0xac);
                    w.set_x(rd, false, q);
                    true
                }
                (false, 7) if (s == 3) == q => {
                    w.get_v(rn, Form::V);
                    w.simd([22, 25, 27, 29][s as usize]); w.op(lane); if s < 3 { w.op(0xad); }
                    w.set_x(rd, false, true);
                    true
                }
                _ => false,
            };
        }
        if vec && u && q && bits(i, 23, 21) == 0 && bit(i, 10) && !bit(i, 15) {
            // INS (element)
            if rm & 15 == 0 { return false; }
            let s = rm.trailing_zeros();
            let (to, from, b) = ((rm >> (s + 1)) as u8, (bits(i, 14, 11) >> s) as u8, 1u8 << s);
            w.get_v(rd, Form::V); w.get_v(rn, Form::V);
            w.shuffle(std::array::from_fn(|k| if k as u8 / b == to { 16 + from * b + k as u8 % b } else { k as u8 }));
            w.set_v(rd, Form::V);
            return true;
        }
        if vec && !u && !bit(i, 21) && !bit(i, 15) && bits(i, 11, 10) == 0b10 {
            // UZP, TRN, ZIP
            let (op, two) = (bits(i, 13, 12), bit(i, 14));
            if op == 0 || (size == 3 && !q) { return false; }
            let b = 1u32 << size;
            let n = if q { 16 } else { 8 } / b;
            w.get_v(rn, Form::V); w.get_v(rm, Form::V);
            w.shuffle(std::array::from_fn(|k| {
                let (e, r) = (k as u32 / b % n, k as u32 % b);
                let (from, el) = match op {
                    1 => { let x = 2 * e + two as u32; (x / n, x % n) }
                    2 => (e % 2, e / 2 * 2 + two as u32),
                    _ => (e % 2, e / 2 + if two { n / 2 } else { 0 }),
                };
                (16 * from + el * b + r) as u8
            }));
            w.out_v(rd, keep, None, pc);
            return true;
        }
        if vec && u && bits(i, 23, 21) == 0 && !bit(i, 15) && !bit(i, 10) {
            // EXT
            let at = bits(i, 14, 11) as u8;
            if !q && at > 7 { return false; }
            let n = if q { 16u8 } else { 8 };
            w.get_v(rn, Form::V); w.get_v(rm, Form::V);
            w.shuffle(std::array::from_fn(|k| { let x = at + k as u8 % n; if x < n { x } else { 16 + x - n } }));
            w.out_v(rd, keep, None, pc);
            return true;
        }
        if vec && !u && bits(i, 23, 21) == 0 && bits(i, 15, 10) == 0 {
            // TBL of one register
            w.get_v(rn, Form::V); w.get_v(rm, Form::V); w.simd(14);
            w.out_v(rd, keep, None, pc);
            return true;
        }
        return false;
    }
    let el = bits(i, 28, 24) == 0b01111;
    let sel = q && bits(i, 28, 24) == 0b11111;
    if el && bit(i, 10) && bits(i, 23, 19) == 0 { return mod_imm(w, i, pc); }
    if (el || sel) && bit(i, 10) && !bit(i, 23) { return shift_imm(w, i, pc, sel); }
    if (el || sel) && !bit(i, 10) { return by_element(w, i, pc, fp, sel); }
    false
}

/// The scalar FP group: moves, conversions, one and two operands, compares, FCSEL.
fn scalar(w: &mut W, i: u32, pc: u64, fp: bool) -> bool {
    let (rd, rn, rm) = (i & 31, bits(i, 9, 5), bits(i, 20, 16));
    let (sf, ty) = (bit(i, 31), bits(i, 23, 22));
    let d = ty == 1;
    let f = if d { Form::D } else { Form::S };
    // wasm's f64 opcode for an f32 one
    let o = |s: u8| -> u8 { if d { s + if s >= 0x8b { 14 } else { 6 } } else { s } };
    let check = !host_nans();
    if bit(i, 21) && bits(i, 15, 10) == 0 {
        let (rmode, op) = (bits(i, 20, 19), bits(i, 18, 16));
        return match (sf, ty, rmode, op) {
            (false, 0, 0, 6) => { w.get_v(rn, Form::S); w.op(0xbc); w.op(0xad); w.set_x(rd, false, true); true }
            (false, 0, 0, 7) => { w.get_x(rn, false); w.op(0xa7); w.op(0xbe); w.set_v(rd, Form::S); true }
            (true, 1, 0, 6) => { w.get_v(rn, Form::D); w.op(0xbd); w.set_x(rd, false, true); true }
            (true, 1, 0, 7) => { w.get_x(rn, false); w.op(0xbf); w.set_v(rd, Form::D); true }
            (true, 2, 1, 6) => { w.get_v(rn, Form::V); w.simd(29); w.op(1); w.set_x(rd, false, true); true }
            (true, 2, 1, 7) => { w.get_v(rd, Form::V); w.get_x(rn, false); w.simd(30); w.op(1); w.set_v(rd, Form::V); true }
            (_, 0 | 1, 0, 2 | 3) if fp => {
                // SCVTF, UCVTF: never a denormal or a NaN
                w.get_x(rn, false); if !sf { w.op(0xa7); }
                w.op(match (d, sf) { (false, false) => 0xb2, (false, true) => 0xb4, (true, false) => 0xb7, _ => 0xb9 } + (op & 1) as u8);
                w.set_v(rd, f);
                if w.fz { w.set_flushed(rd, f); }
                true
            }
            (_, 0 | 1, _, 0 | 1) if fp => {
                // FCVT{N,P,M,Z}{S,U}: wasm's saturating conversions are Arm's
                w.fp_in(rn, d);
                match rmode { 0 => w.op(o(0x90)), 1 => w.op(o(0x8d)), 2 => w.op(o(0x8e)), _ => {} }
                w.op(0xfc); w.op((sf as u8) << 2 | (d as u8) << 1 | (op & 1) as u8);
                if !sf { w.op(0xad); }
                w.set_x(rd, false, true);
                true
            }
            _ => false,
        };
    }
    if !bit(i, 21) {
        // fixed point: scaled in f64, exactly
        let (op, fbits) = (bits(i, 20, 16), 64 - bits(i, 15, 10));
        if !fp || ty > 1 || (!sf && fbits > 32) { return false; }
        let scale = |w: &mut W, e: i32| { w.f64c(((1023 + e) as u64) << 52); w.op(0xa2); };
        return match op {
            0b00010 | 0b00011 if !sf => {
                w.get_x(rn, false); w.op(0xa7); w.op(0xb7 + (op & 1) as u8); scale(w, -(fbits as i32));
                if !d { w.op(0xb6); }
                w.set_v(rd, f);
                if w.fz { w.set_flushed(rd, f); }
                true
            }
            0b11000 | 0b11001 => {
                w.fp_in(rn, d); if !d { w.op(0xbb); } scale(w, fbits as i32);
                w.op(0xfc); w.op((sf as u8) << 2 | 2 | (op & 1) as u8); if !sf { w.op(0xad); }
                w.set_x(rd, false, true);
                true
            }
            _ => false,
        };
    }
    if sf || ty > 1 { return false; }
    if bits(i, 14, 10) == 0b10000 {
        let opc = bits(i, 20, 15);
        match opc {
            0 => { w.get_v(rn, f); w.set_v(rd, f); return true; }
            1 | 2 => { w.get_v(rn, f); w.op(o(if opc == 1 { 0x8b } else { 0x8c })); w.set_v(rd, f); return true; }
            _ if !fp => return false,
            3 => { w.fp_in(rn, d); w.op(o(0x91)); w.fp_out(rd, d, pc, check); }
            4 if d => { w.fp_in(rn, true); w.op(0xb6); w.fp_out(rd, false, pc, check); }
            5 if !d => { w.fp_in(rn, false); w.op(0xbb); w.fp_out(rd, true, pc, check); }
            // FRINT N, P, M, Z, and X and I (the FPCR's mode: to nearest)
            8..=11 | 14 | 15 => { w.fp_in(rn, d); w.op(o(match opc { 9 => 0x8d, 10 => 0x8e, 11 => 0x8f, _ => 0x90 })); w.fp_out(rd, d, pc, check); }
            _ => return false,
        }
        return true;
    }
    if bits(i, 15, 10) == 0b001000 {
        // FCMP, FCMPE
        if !fp || bits(i, 2, 0) != 0 { return false; }
        fcmp(w, d, rn, (!bit(i, 3)).then_some(rm));
        return true;
    }
    if bits(i, 12, 10) == 0b100 {
        if rn != 0 { return false; }
        let v = crate::simd::vfp_imm(bits(i, 20, 13), d);
        if d { w.f64c(v); } else { w.f32c(v as u32); }
        w.set_v(rd, f);
        if w.fz { w.set_flushed(rd, f); }
        return true;
    }
    match bits(i, 11, 10) {
        0b01 if fp => {
            // FCCMP: the comparison's flags, or the immediate ones
            let (c, t) = (bits(i, 15, 12), w.tmp(I32, 1));
            w.cond(c); w.lset(t);
            fcmp(w, d, rn, Some(rm));
            w.push_nzcv();
            w.i32c((bits(i, 3, 0) << 28) as i32); w.lget(t); w.op(0x1b);
            w.set_nzcv();
            true
        }
        0b10 if fp => {
            let opc = bits(i, 15, 12);
            match opc {
                0..=5 | 8 => {
                    w.fp_in(rn, d); w.fp_in(rm, d);
                    w.op(o([0x94, 0x95, 0x92, 0x93, 0x97, 0x96, 0, 0, 0x94][opc as usize]));
                    if opc == 8 { w.op(o(0x8c)); }
                    w.fp_out(rd, d, pc, check);
                }
                6 | 7 => {
                    // FMAXNM, FMINNM: with a NaN operand, the interpreter
                    let (a, b, r) = (w.tmp(if d { F64 } else { F32 }, 2), w.tmp(if d { F64 } else { F32 }, 3), w.tmp(if d { F64 } else { F32 }, 1));
                    w.fp_in(rn, d); w.lset(a); w.fp_in(rm, d); w.lset(b);
                    w.lget(a); w.lget(b); w.op(o(if opc == 6 { 0x97 } else { 0x96 })); w.lset(r);
                    w.lget(r); w.lget(r); w.op(o(0x5c));
                    w.nan_or(r, Dst::V(rd, f), pc);
                    if w.fz { w.set_flushed(rd, f); }
                }
                _ => return false,
            }
            true
        }
        0b11 => {
            // FCSEL
            w.get_v(rn, f); w.get_v(rm, f);
            w.cond(bits(i, 15, 12)); w.op(0x1b);
            let fl = w.fz && w.is_flushed(rn, f) && w.is_flushed(rm, f);
            w.set_v(rd, f);
            if fl { w.set_flushed(rd, f); }
            true
        }
        _ => false,
    }
}

fn fcmp(w: &mut W, d: bool, rn: u32, rm: Option<u32>) {
    let ty = if d { F64 } else { F32 };
    let (a, b) = (w.tmp(ty, 8), w.tmp(ty, 9));
    w.fp_in(rn, d);
    match rm { Some(m) => w.fp_in(m, d), None => if d { w.f64c(0) } else { w.f32c(0) } }
    w.lset(b); w.lset(a);
    w.lazy(if d { Flags::F64 } else { Flags::F32 });
}

/// FMADD, FMSUB, FNMADD, FNMSUB: a + n*m with the product or both negated.
fn fma(w: &mut W, i: u32, pc: u64) -> bool {
    let (rd, rn, rm, ra) = (i & 31, bits(i, 9, 5), bits(i, 20, 16), bits(i, 14, 10));
    let d = bits(i, 23, 22) == 1;
    let (neg_prod, neg_acc) = (bit(i, 15) != bit(i, 21), bit(i, 21));
    let fused = FUSED.load(Relaxed);
    if d && !fused { return false; }
    let neg = if d { 0x9a } else { 0x8c };
    if fused {
        let (sp, ex) = if d { (20, 33) } else { (19, 31) };
        w.fp_in(rn, d); if neg_prod { w.op(neg); } w.simd(sp);
        w.fp_in(rm, d); w.simd(sp);
        w.fp_in(ra, d); if neg_acc { w.op(neg); } w.simd(sp);
        w.simd(if d { 263 } else { 261 });
        w.simd(ex); w.op(0);
        w.fp_out(rd, d, pc, !host_nans());
        return true;
    }
    // the product is exact in f64; the sum is rounded to odd there, so that rounding it to f32
    // rounds once: s = p + c, e = its error (two-sum); an inexact s with an even last bit moves one
    // step towards the exact sum
    let [p, c, s, t, e] = [2, 3, 4, 5, 6].map(|k| w.tmp(F64, k));
    let f64op = |w: &mut W, a: u32, b: u32, op: u8, to: u32| { w.lget(a); w.lget(b); w.op(op); w.lset(to); };
    w.fp_in(rn, false); if neg_prod { w.op(neg); } w.op(0xbb); w.fp_in(rm, false); w.op(0xbb); w.op(0xa2); w.lset(p);
    w.fp_in(ra, false); if neg_acc { w.op(neg); } w.op(0xbb); w.lset(c);
    f64op(w, c, p, 0xa0, s);
    f64op(w, s, p, 0xa1, t); // the part of s that came from c
    w.lget(p); w.lget(s); w.lget(t); w.op(0xa1); w.op(0xa1); w.lget(c); w.lget(t); w.op(0xa1); w.op(0xa0); w.lset(e);
    // bits(s) + (e != 0 && s even ? (e and s of one sign ? 1 : -1) : 0)
    w.lget(s); w.op(0xbd);
    w.i64c(1); w.i64c(-1); w.lget(e); w.f64c(0); w.op(0x64); w.lget(s); w.f64c(0); w.op(0x64); w.op(0x46); w.op(0x1b);
    w.i64c(0);
    w.lget(e); w.f64c(0); w.op(0x63); w.lget(e); w.f64c(0); w.op(0x64); w.op(0x72); // e < 0 || e > 0
    w.lget(s); w.op(0xbd); w.op(0xa7); w.i32c(1); w.op(0x71); w.op(0x45); w.op(0x71);
    w.op(0x1b);
    w.op(0x7c); w.op(0xbf); w.op(0xb6);
    // infinity times zero with a NaN addend has its own rule: NaNs to the interpreter
    w.fp_out(rd, false, pc, true);
    true
}

fn three_same(w: &mut W, i: u32, pc: u64, fp: bool, sc: bool) -> bool {
    let (rd, rn, rm) = (i & 31, bits(i, 9, 5), bits(i, 20, 16));
    let (q, u, size, opc) = (bit(i, 30), bit(i, 29), bits(i, 23, 22) as usize, bits(i, 15, 11));
    let keep = if sc { 1u32 << size } else if q { 16 } else { 8 };
    let bin = |w: &mut W, op: u32| { w.get_v(rn, Form::V); w.get_v(rm, Form::V); w.simd(op); };
    if opc >= 0b11000 {
        if !fp { return false; }
        let (a, d) = (size >= 2, size & 1 == 1);
        if d && !q { return false; }
        let keep = if sc { if d { 8 } else { 4 } } else { keep };
        let o = |s: u32| if d { s + if s >= 224 { 12 } else { 6 } } else { s };
        // the operands into v128 temporaries where an operation needs them twice
        let two = |w: &mut W| { let (x, y) = (w.tmp(V128, 2), w.tmp(V128, 3)); w.fp_in_v(rn, d); w.lset(x); w.fp_in_v(rm, d); w.lset(y); (x, y) };
        match (u, a, opc) {
            (_, false, 0b11010) | (false, true, 0b11010) | (true, false, 0b11011 | 0b11111) | (false, _, 0b11110) => {
                let pair = u && opc == 0b11010;
                if sc { return false; }
                let op = match (u, a, opc) { (_, false, 0b11010) => 228, (_, true, 0b11010) => 229, (_, _, 0b11011) => 230, (_, _, 0b11111) => 231, (_, false, _) => 233, _ => 232 };
                let (x, y) = two(w);
                if pair { w.lget(x); w.lget(y); w.unzip(if d { 64 } else { 32 }, q, false); w.lget(x); w.lget(y); w.unzip(if d { 64 } else { 32 }, q, true); }
                else { w.lget(x); w.lget(y); }
                w.simd(o(op));
                w.out_v(rd, keep, Some(d), pc);
            }
            (false, _, 0b11001) if !sc => {
                // FMLA, FMLS
                if !FUSED.load(Relaxed) { return false; }
                w.fp_in_v(rn, d); w.fp_in_v(rm, d); w.fp_in_v(rd, d);
                w.simd(if d { 263 } else { 261 } + a as u32);
                w.out_v(rd, keep, Some(d), pc);
            }
            (true, true, 0b11010) => {
                // FABD
                let (x, y) = two(w);
                w.lget(x); w.lget(y); w.simd(o(229)); w.simd(o(224));
                w.out_v(rd, keep, Some(d), pc);
            }
            // compares: masks, no NaNs to choose
            (false, false, 0b11100) | (true, _, 0b11100) => {
                let (x, y) = two(w);
                w.lget(x); w.lget(y); w.simd(o(if !u { 65 } else if a { 68 } else { 70 }));
                w.out_v(rd, keep, None, pc);
            }
            (true, _, 0b11101) => {
                let (x, y) = two(w);
                w.lget(x); w.simd(o(224)); w.lget(y); w.simd(o(224)); w.simd(o(if a { 68 } else { 70 }));
                w.out_v(rd, keep, None, pc);
            }
            _ => return false,
        }
        return true;
    }
    if opc == 0b00011 {
        if sc { return false; }
        match (u, size) {
            (false, 0) => bin(w, 78), (false, 1) => bin(w, 79), (false, 2) => bin(w, 80),
            (false, _) => { w.get_v(rn, Form::V); w.get_v(rm, Form::V); w.simd(77); w.simd(80); }
            (true, 0) if rn == rm => w.v128c(0),
            (true, 0) => bin(w, 81),
            (true, 1) => { w.get_v(rn, Form::V); w.get_v(rm, Form::V); w.get_v(rd, Form::V); w.simd(82); }
            (true, 2) => { w.get_v(rn, Form::V); w.get_v(rd, Form::V); w.get_v(rm, Form::V); w.simd(82); }
            _ => { w.get_v(rd, Form::V); w.get_v(rn, Form::V); w.get_v(rm, Form::V); w.simd(82); }
        }
        w.out_v(rd, keep, None, pc);
        return true;
    }
    if (size == 3 && !q) || (sc && size != 3) { return false; }
    let pick = |s: [u32; 4], n: [u32; 4]| if u { n[size] } else { s[size] };
    match opc {
        0b00110 | 0b00111 | 0b01100 | 0b01101 => {
            let op = match opc { 0b00110 => pick(GT_S, GT_U), 0b00111 => pick(GE_S, GE_U), 0b01100 => pick(MAX_S, MAX_U), _ => pick(MIN_S, MIN_U) };
            if op == 0 || (sc && opc >= 0b01100) { return false; }
            bin(w, op);
        }
        0b10000 => bin(w, pick(ADD, SUB)),
        0b10001 if u => bin(w, EQ[size]),
        0b10001 => { bin(w, 78); w.v128c(0); w.simd(EQ[size]); w.simd(77); }
        0b10010 if size == 1 || size == 2 => { w.get_v(rd, Form::V); bin(w, MUL[size]); w.simd(pick(ADD, SUB)); }
        0b10011 if !u && (size == 1 || size == 2) => bin(w, MUL[size]),
        0b10111 | 0b10100 | 0b10101 => {
            let op = match opc { 0b10111 => pick(ADD, [0; 4]), 0b10100 => pick(MAX_S, MAX_U), _ => pick(MIN_S, MIN_U) };
            if op == 0 || sc { return false; }
            for odd in [false, true] { w.get_v(rn, Form::V); w.get_v(rm, Form::V); w.unzip(8 << size, q, odd); }
            w.simd(op);
        }
        // SABD, UABD
        0b01110 if size < 3 => { bin(w, pick(MAX_S, MAX_U)); bin(w, pick(MIN_S, MIN_U)); w.simd(SUB[size]); }
        0b01000 if size == 2 || size == 3 => {
            // SSHL, USHL: by each lane's signed low byte, right where it is negative
            let (sf, n) = (size == 3, 16 >> size);
            let (x, y) = (w.tmp(V128, 2), w.tmp(V128, 3));
            w.get_v(rn, Form::V); w.lset(x); w.get_v(rm, Form::V); w.lset(y);
            w.v128c(0);
            for k in 0..if sc { 1 } else { n } {
                // everything in i64: shifts of 64 and more by hand
                let (t, sh) = (crate::jit_wasm::L_C, crate::jit_wasm::L_D);
                w.lget(x); w.simd(if sf { 29 } else { 27 }); w.op(k); if !sf { w.op(if u { 0xad } else { 0xac }); } w.lset(t);
                w.lget(y); w.simd(if sf { 29 } else { 27 }); w.op(k); if !sf { w.op(0xad); } w.op(0xc2); w.lset(sh);
                // left (0 from 64 on)
                w.lget(t); w.lget(sh); w.op(0x86); w.i64c(0); w.lget(sh); w.i64c(64); w.op(0x53); w.op(0x1b);
                // right by -sh (the sign, or 0, from 64 on)
                if u { w.lget(t); w.i64c(0); w.lget(sh); w.op(0x7d); w.op(0x88); w.i64c(0); w.lget(sh); w.i64c(-64); w.op(0x55); w.op(0x1b); }
                else { w.lget(t); w.i64c(0); w.lget(sh); w.op(0x7d); w.i64c(63); w.lget(sh); w.i64c(-64); w.op(0x55); w.op(0x1b); w.op(0x87); }
                w.lget(sh); w.i64c(0); w.op(0x59); w.op(0x1b);
                if !sf { w.op(0xa7); }
                w.simd(if sf { 30 } else { 28 }); w.op(k);
            }
        }
        _ => return false,
    }
    w.out_v(rd, keep, None, pc);
    true
}

fn two_misc(w: &mut W, i: u32, pc: u64, fp: bool, sc: bool) -> bool {
    let (rd, rn) = (i & 31, bits(i, 9, 5));
    let (q, u, size, opc) = (bit(i, 30), bit(i, 29), bits(i, 23, 22) as usize, bits(i, 16, 12));
    let keep = if sc { 1u32 << size } else if q { 16 } else { 8 };
    let (a, d) = (size >= 2, size & 1 == 1);
    let fkeep = if sc { if d { 8 } else { 4 } } else { keep };
    let o = |s: u32| if d { s + if s >= 224 { 12 } else { 6 } } else { s };
    match (u, opc) {
        // REV64, REV32, REV16
        (_, 0 | 1) if !sc => {
            let unit = match (u, opc) { (false, 0) => 8, (true, 0) => 4, (false, _) => 2, _ => return false };
            let b = 1usize << size;
            if b >= unit { return false; }
            w.get_v(rn, Form::V); w.get_v(rn, Form::V);
            w.shuffle(std::array::from_fn(|k| (k / unit * unit + (unit / b - 1 - k % unit / b) * b + k % b) as u8));
        }
        (false, 0b00101) if size == 0 && !sc => { w.get_v(rn, Form::V); w.simd(98); }
        (true, 0b00101) if size == 0 && !sc => { w.get_v(rn, Form::V); w.simd(77); }
        // [SU]ADDLP of bytes and halfwords
        (_, 0b00010) if size < 2 && !sc => { w.get_v(rn, Form::V); w.simd(124 + 2 * size as u32 + u as u32); }
        // compares with zero
        (_, 0b01000 | 0b01001) | (false, 0b01010) => {
            if (size == 3 && !q) || (sc && size != 3) { return false; }
            let less = opc == 0b01010 || (u && opc == 0b01001); // zero > x, zero >= x
            if less { w.v128c(0); w.get_v(rn, Form::V); } else { w.get_v(rn, Form::V); w.v128c(0); }
            w.simd(match (u, opc) { (false, 0b01000 | 0b01010) => GT_S, (true, _) => GE_S, _ => EQ }[size]);
        }
        (_, 0b01011) => {
            if (size == 3 && !q) || (sc && size != 3) { return false; }
            w.get_v(rn, Form::V); w.simd(if u { NEG } else { ABS }[size]);
        }
        (false, 0b10010) if size < 3 && !sc => { narrow(w, rn, 8 << size); return narrow_out(w, rd, q, pc); }
        (_, 0b01100 | 0b01101) | (false, 0b01110) if a => {
            if !fp || (d && !q) { return false; }
            let less = opc == 0b01110 || (u && opc == 0b01101);
            if less { w.v128c(0); w.fp_in_v(rn, d); } else { w.fp_in_v(rn, d); w.v128c(0); }
            w.simd(o(match (u, opc) { (false, 0b01101) => 65, (true, _) => 70, _ => 68 }));
            w.out_v(rd, fkeep, None, pc);
            return true;
        }
        (_, 0b01111) if a && !sc => {
            if d && !q { return false; }
            w.get_v(rn, Form::V); w.simd(o(if u { 225 } else { 224 }));
        }
        (_, 0b11000 | 0b11001) | (true, 0b11111) if fp && !sc => {
            if d && !q { return false; }
            // FRINT N M P Z X I, FSQRT
            let op = match (u, a, opc) {
                (false, false, 0b11000) | (true, _, 0b11001) => if d { 148 } else { 106 },
                (false, false, _) => if d { 117 } else { 104 },
                (false, true, 0b11000) => if d { 116 } else { 103 },
                (false, true, _) => if d { 122 } else { 105 },
                (true, true, 0b11111) => o(227),
                _ => return false,
            };
            w.fp_in_v(rn, d); w.simd(op);
            w.out_v(rd, fkeep, Some(d), pc);
            return true;
        }
        // FCVT{N,M,P,Z}{S,U} of singles
        (_, 0b11010 | 0b11011) if fp && !d => {
            w.fp_in_v(rn, false);
            match (a, opc) { (false, 0b11010) => w.simd(106), (false, _) => w.simd(104), (true, 0b11010) => w.simd(103), _ => {} }
            w.simd(248 + u as u32);
            w.out_v(rd, fkeep, None, pc);
            return true;
        }
        (_, 0b11101) if fp && !a && !d => {
            w.get_v(rn, Form::V); w.simd(250 + u as u32);
            w.out_v(rd, fkeep, None, pc);
            return true;
        }
        (false, 0b10111) if fp && size == 1 && !sc => {
            // FCVTL, FCVTL2
            w.fp_in_v(rn, false);
            if q { let t = w.tmp(V128, 2); w.lset(t); w.lget(t); w.lget(t); w.shuffle(std::array::from_fn(|k| (k as u8 + 8) % 16)); }
            w.simd(95);
            w.out_v(rd, 16, Some(true), pc);
            return true;
        }
        (false, 0b10110) if fp && size == 1 && !sc && !q => {
            w.fp_in_v(rn, true); w.simd(94);
            w.out_v(rd, 8, Some(false), pc);
            return true;
        }
        _ => return false,
    }
    w.out_v(rd, keep, None, pc);
    true
}

/// The low halves of Rn's elements of 2*`es` bits, in the low half of the vector.
fn narrow(w: &mut W, rn: u32, es: u32) { w.get_v(rn, Form::V); w.get_v(rn, Form::V); w.unzip(es, true, false); }
/// A narrowed result into the low half of Vd, or (`high`) its high half.
fn narrow_out(w: &mut W, rd: u32, high: bool, pc: u64) -> bool {
    if high {
        let t = w.tmp(V128, 2);
        w.lset(t); w.get_v(rd, Form::V); w.lget(t);
        w.shuffle(std::array::from_fn(|k| if k < 8 { k as u8 } else { 8 + k as u8 }));
        w.set_v(rd, Form::V);
    } else { w.out_v(rd, 8, None, pc); }
    true
}

/// [SU]{ADD,SUB}{L,W}, [SU]M{UL,LA,LS}L of the low or (Q) high halves.
fn three_diff(w: &mut W, i: u32, pc: u64) -> bool {
    let (rd, rn, rm) = (i & 31, bits(i, 9, 5), bits(i, 20, 16));
    let (hi, u, size, opc) = (bit(i, 30) as u32, bit(i, 29) as u32, bits(i, 23, 22) as usize, bits(i, 15, 12));
    if size == 3 { return false; }
    let wide = |w: &mut W, r: u32| { w.get_v(r, Form::V); w.simd(WIDEN[size] + hi + 2 * u); };
    match opc {
        0..=3 => {
            if opc & 1 == 0 { wide(w, rn); } else { w.get_v(rn, Form::V); }
            wide(w, rm);
            w.simd(if opc < 2 { ADD } else { SUB }[size + 1]);
        }
        0b1100 | 0b1000 | 0b1010 => {
            if opc != 0b1100 { w.get_v(rd, Form::V); }
            w.get_v(rn, Form::V); w.get_v(rm, Form::V); w.simd([156, 188, 220][size] + hi + 2 * u);
            if opc != 0b1100 { w.simd(if opc == 0b1000 { ADD } else { SUB }[size + 1]); }
        }
        _ => return false,
    }
    w.out_v(rd, 16, None, pc);
    true
}

fn mod_imm(w: &mut W, i: u32, pc: u64) -> bool {
    let (q, op, cmode, rd) = (bit(i, 30), bit(i, 29), bits(i, 15, 12), i & 31);
    if bit(i, 11) || (cmode == 15 && op && !q) { return false; }
    let imm8 = ((bits(i, 18, 16) << 5) | bits(i, 9, 5)) as u64;
    let r32 = |v: u64| v | v << 32;
    let imm = match cmode {
        0..=7 => r32(imm8 << (8 * (cmode >> 1))),
        8..=11 => { let v = imm8 << (8 * ((cmode >> 1) & 1)); r32(v | v << 16) }
        12 => r32(imm8 << 8 | 0xff),
        13 => r32(imm8 << 16 | 0xffff),
        14 if !op => imm8 * 0x0101_0101_0101_0101,
        14 => (0..8).filter(|b| imm8 >> b & 1 != 0).map(|b| 0xffu64 << (8 * b)).sum(),
        _ if !op => r32(crate::simd::vfp_imm(imm8 as u32, false)),
        _ => crate::simd::vfp_imm(imm8 as u32, true),
    };
    let imm = splat(true, imm);
    let logic = cmode < 12 && cmode & 1 == 1; // ORR, BIC
    if logic { w.get_v(rd, Form::V); w.v128c(imm); w.simd(if op { 79 } else { 80 }); w.out_v(rd, if q { 16 } else { 8 }, None, pc); return true; }
    let v = if op && cmode < 14 { !imm } else { imm };
    w.v128c(if q { v } else { v & LOW });
    w.set_v(rd, Form::V);
    true
}

fn shift_imm(w: &mut W, i: u32, pc: u64, sc: bool) -> bool {
    let (rd, rn) = (i & 31, bits(i, 9, 5));
    let (q, u, immh, opc) = (bit(i, 30), bit(i, 29), bits(i, 22, 19), bits(i, 15, 11));
    if immh == 0 { return false; }
    let size = (31 - immh.leading_zeros()) as usize;
    let es = 8u32 << size;
    let v = bits(i, 22, 16);
    if (size == 3 && !q) || (sc && size != 3) { return false; }
    let keep = if sc { 8 } else if q { 16 } else { 8 };
    match opc {
        // SSHR, USHR, SSRA, USRA
        0b00000 | 0b00010 => {
            let sh = 2 * es - v;
            if opc == 0b00010 { w.get_v(rd, Form::V); }
            if u && sh == es { w.v128c(0); } else { w.get_v(rn, Form::V); w.i32c(sh.min(es - 1) as i32); w.simd(if u { SHR_U } else { SHR_S }[size]); }
            if opc == 0b00010 { w.simd(ADD[size]); }
        }
        0b01010 => {
            let sh = v - es;
            w.get_v(rn, Form::V); w.i32c(sh as i32); w.simd(SHL[size]);
            if u {
                // SLI: the bits below stay
                w.get_v(rd, Form::V);
                let m = (0..128 / es).map(|k| ((1u128 << sh) - 1) << (es * k)).sum();
                w.v128c(m); w.simd(78); w.simd(80);
            }
        }
        // SHRN
        0b10000 if !u && size < 3 && !sc => {
            let t = w.tmp(V128, 2);
            w.get_v(rn, Form::V); w.i32c((2 * es - v) as i32); w.simd(SHR_U[size + 1]); w.lset(t);
            w.lget(t); w.lget(t); w.unzip(es, true, false);
            return narrow_out(w, rd, q, pc);
        }
        // SSHLL, USHLL
        0b10100 if size < 3 && !sc => {
            w.get_v(rn, Form::V); w.simd(WIDEN[size] + q as u32 + 2 * u as u32);
            w.i32c((v - es) as i32); w.simd(SHL[size + 1]);
            w.out_v(rd, 16, None, pc);
            return true;
        }
        _ => return false,
    }
    w.out_v(rd, keep, None, pc);
    true
}

/// FMUL, FMLA, FMLS, MUL, MLA, MLS with one element of Rm.
fn by_element(w: &mut W, i: u32, pc: u64, fp: bool, sc: bool) -> bool {
    let (rd, rn) = (i & 31, bits(i, 9, 5));
    let (q, u, size, opc) = (bit(i, 30), bit(i, 29), bits(i, 23, 22), bits(i, 15, 12));
    let (l, h) = (bits(i, 21, 21), bits(i, 11, 11));
    let float = matches!((u, opc), (false, 0b0001 | 0b0101 | 0b1001));
    let int = matches!((u, opc), (false, 0b1000) | (true, 0b0000 | 0b0100)) && !sc;
    let (s, lane, rm) = match size {
        1 if int => (1u32, h << 2 | l << 1 | bits(i, 20, 20), bits(i, 19, 16)),
        2 if float || int => (2, h << 1 | l, bits(i, 20, 16)),
        3 if float && l == 0 && (q || sc) => (3, h, bits(i, 20, 16)),
        _ => return false,
    };
    let b = 1u8 << s;
    let elem = std::array::from_fn(|k| lane as u8 * b + k as u8 % b);
    if int {
        if opc != 0b1000 { w.get_v(rd, Form::V); }
        w.get_v(rn, Form::V); w.get_v(rm, Form::V); w.get_v(rm, Form::V); w.shuffle(elem); w.simd(MUL[s as usize]);
        if opc != 0b1000 { w.simd(if opc == 0 { ADD } else { SUB }[s as usize]); }
        w.out_v(rd, if q { 16 } else { 8 }, None, pc);
        return true;
    }
    if !fp { return false; }
    let d = s == 3;
    let mul = opc == 0b1001;
    if !mul && !FUSED.load(Relaxed) { return false; }
    let t = w.tmp(V128, 2);
    w.fp_in_v(rm, d); w.lset(t);
    w.fp_in_v(rn, d); w.lget(t); w.lget(t); w.shuffle(elem);
    if mul { w.simd(if d { 242 } else { 230 }); }
    else { w.fp_in_v(rd, d); w.simd(if d { 263 } else { 261 } + (opc == 0b0101) as u32); }
    w.out_v(rd, if sc { 1 << s } else if q { 16 } else { 8 }, Some(d), pc);
    true
}


