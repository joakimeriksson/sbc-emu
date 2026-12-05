//! The add pipe's results and flags (`sf`), with the JIT and without: against VC4C's table of
//! results and flags measured on a Pi (`vc4c_hw.rs`), against VC4C's emulator
//! (`src/asm/OpCodes.cpp`, translated below) over edge values, and the float adder's and
//! conversions' rules over edge and random values against references made another way.

use super::vc4c_hw::{MUL_RESULTS, OPERANDS, SATURATED, TABLES};
use crate::asm::*;
use crate::mem::Mem;
use crate::qpu::{self, op, Code, Env, Qpu, Stop};

const CODE: u32 = 0x1000;

struct NoEnv;
impl Env for NoEnv {}

/// `o` with `sf` on every pair `(a[k], b[k])`, sixteen lanes a run: each pair's result and
/// flags (bit 0 Z, 1 N, 2 C).
fn run_op(o: u8, a: &[u32], b: &[u32], jit: bool) -> Vec<(u32, u8)> {
    run_insn(nop().add(o, 5, A, B).ra(1).rb(2).sf(), a, b, jit)
}

/// Instruction `i`, which reads ra1 and rb2 and writes ra5, on every pair `(a[k], b[k])` as
/// `run_op`.
fn run_insn(i: I, a: &[u32], b: &[u32], jit: bool) -> Vec<(u32, u8)> { run_insn_to(i, a, b, jit, false) }

/// `run_insn`, the result read from rb5 if `file_b` (a multiply-pipe instruction's destination).
fn run_insn_to(i: I, a: &[u32], b: &[u32], jit: bool, file_b: bool) -> Vec<(u32, u8)> {
    crate::jit::set_enabled(jit);
    let mut p = vec![i];
    p.extend_from_slice(&end());
    let code_bytes = bytes(&p);
    let mut ram = vec![0u8; 0x1_0000];
    ram[CODE as usize..CODE as usize + code_bytes.len()].copy_from_slice(&code_bytes);
    let mut out = Vec::new();
    let runs = crate::jit::runs();
    for (ca, cb) in a.chunks(16).zip(b.chunks(16)) {
        let mut q = Qpu::new();
        for l in 0..16 {
            q.ra[1][l] = ca[l % ca.len()];
            q.rb[2][l] = cb[l % cb.len()];
        }
        // mixed flags before: every lane's three must be written
        (q.z, q.n, q.c) = (0x5555, 0xaaaa, 0x3333);
        q.start(CODE, 0x8000);
        let mut code = Code::default();
        assert_eq!(q.run(&mut code, &mut Mem::new(&mut ram), &mut NoEnv, 100), Stop::End);
        for l in 0..ca.len() {
            out.push((if file_b { q.rb[5][l] } else { q.ra[5][l] }, (q.z >> l & 1 | (q.n >> l & 1) << 1 | (q.c >> l & 1) << 2) as u8));
        }
    }
    if jit && crate::jit::enabled() {
        assert!(crate::jit::runs() > runs, "{:#018x}: the JIT did not run", i.0);
    }
    crate::jit::set_enabled(true);
    out
}

fn flags(f: u8) -> String {
    format!("{}{}{}", if f & 2 != 0 { "n" } else { "" }, if f & 4 != 0 { "c" } else { "" }, if f & 1 != 0 { "z" } else { "" })
}

/// Every add-pipe operation on VC4C's measured operands, with the JIT and without: the
/// hardware's results and flags, every one of them (`fadd`, `fsub` and `itof` truncating, a NaN
/// operand of `fadd`/`fsub` giving an infinity, their zero sums +0, `ftoi` out of range 0: see
/// `qpu::fadd`).
#[test]
fn flags_match_the_hardware_table() {
    let _switch = crate::jit::SWITCH.lock().unwrap_or_else(|e| e.into_inner());
    for &(o, name, res, fl) in TABLES {
        let fl = fl.as_bytes();
        let (a, b): (Vec<u32>, Vec<u32>) = if res.len() == 15 { (OPERANDS.to_vec(), vec![0; 15]) } else { pairs(&OPERANDS) };
        for jit in [false, true] {
            let got = run_op(o, &a, &b, jit);
            for k in 0..res.len() {
                let (r, f) = got[k];
                let ctx = format!("jit {jit}: {:#x} {name} {:#x} = {r:#x}", a[k], b[k]);
                assert_eq!(r, res[k], "{ctx}: the hardware's {:#x}", res[k]);
                assert_eq!(flags(f), flags(fl[k] - b'0'), "{ctx}: flags");
            }
        }
    }
}

/// `add` and `sub` through the regfile-A 32-bit saturating pack (pack 8) on VC4C's measured
/// operands (its `resultSaturated` column), with the JIT and without: the hardware's results, an
/// overflow saturated by C (`qpu::sat32`: `0x80000000 - 1` gives `0x7fffffff`, `0 - 0x80000000`
/// gives `0x80000000`); then overflows at the ends beyond the table.
#[test]
fn sat32_matches_the_hardware_table() {
    let _switch = crate::jit::SWITCH.lock().unwrap_or_else(|e| e.into_inner());
    let (a, b) = pairs(&OPERANDS);
    for &(o, name, res) in SATURATED {
        for jit in [false, true] {
            let got = run_insn(nop().add(o, 5, A, B).ra(1).rb(2).pack(8), &a, &b, jit);
            for k in 0..res.len() {
                assert_eq!(got[k].0, res[k], "jit {jit}: {:#x} {name} {:#x}", a[k], b[k]);
            }
        }
    }
    let cases = [(op::SUB, 0x7fff_ffff, 0xffff_ffff, 0x8000_0000), (op::SUB, 0x8000_0000, 0x7fff_ffff, 0x7fff_ffff),
                 (op::SUB, 0x7fff_fffe, 0xffff_ffff, 0x7fff_ffff), (op::SUB, 0x8000_0001, 1, 0x8000_0000),
                 (op::SUB, 0xffff_ffff, 0x7fff_ffff, 0x8000_0000), (op::SUB, 0, 0x8000_0001, 0x7fff_ffff),
                 (op::SUB, 0xffff_fffe, 0x7fff_ffff, 0x7fff_ffff), (op::ADD, 0x7fff_ffff, 1, 0x7fff_ffff),
                 (op::ADD, 0x8000_0000, 0xffff_ffff, 0x8000_0000), (op::ADD, 0x4000_0000, 0x3fff_ffff, 0x7fff_ffff),
                 (op::ADD, 0xc000_0000, 0xc000_0000, 0x8000_0000), (op::ADD, 0xc000_0000, 0xbfff_ffff, 0x8000_0000)];
    let (a, b): (Vec<u32>, Vec<u32>) = cases.iter().map(|&(_, x, y, _)| (x, y)).unzip();
    for o in [op::ADD, op::SUB] {
        for jit in [false, true] {
            let got = run_insn(nop().add(o, 5, A, B).ra(1).rb(2).pack(8), &a, &b, jit);
            for (k, &(co, x, y, want)) in cases.iter().enumerate() {
                if co == o {
                    assert_eq!(got[k].0, want, "jit {jit}: op {o} {x:#x} {y:#x}");
                }
            }
        }
    }
}

/// The multiply pipe's results on VC4C's measured operands (`fmul`, `mul24`, `v8muld`, `v8min`,
/// `v8max`; the table's flags for these came from the add pipe), with the JIT and without: among
/// them `fmul` of a NaN and a non-zero operand, an infinity of the product's sign.
#[test]
fn mul_pipe_matches_the_hardware_table() {
    let _switch = crate::jit::SWITCH.lock().unwrap_or_else(|e| e.into_inner());
    let (a, b) = pairs(&OPERANDS);
    for &(o, name, res) in MUL_RESULTS {
        for jit in [false, true] {
            let got = run_insn_to(nop().mul(o, 5, A, B).ra(1).rb(2), &a, &b, jit, true);
            for k in 0..res.len() {
                assert_eq!(got[k].0, res[k], "jit {jit}: {:#x} {name} {:#x} = {:#x}", a[k], b[k], got[k].0);
            }
        }
    }
}

// ---- the add pipe's float rules beyond the table: references made another way (integer
// arithmetic on the significands, f64), over edge values and random ones

/// What `ref_fadd` gives for Inf + -Inf: some NaN.
const SOME_NAN: u32 = 0x7fc0_0000;

/// `fadd` by `qpu::fadd`'s rules, from the significands: a NaN operand an infinity of its sign
/// (the second's if both are), denormal operands zeros, the exact sum truncated to 24 bits, a
/// zero sum +0, a negative sum below FLT_MIN -0; an overflow (where IEEE's rounded sum is
/// infinite) infinite; Inf + -Inf a NaN (SOME_NAN).
fn ref_fadd(a: u32, b: u32) -> u32 {
    let nan = |x: u32| x & 0x7fff_ffff > 0x7f80_0000;
    let inf = |x: u32| x & 0x7fff_ffff == 0x7f80_0000;
    if nan(b) {
        return b & 0xff80_0000;
    }
    if nan(a) {
        return a & 0xff80_0000;
    }
    let z = |x: u32| if x & 0x7f80_0000 == 0 { 0 } else { x };
    let (a, b) = (z(a), z(b));
    if inf(a) || inf(b) {
        return if inf(a) && inf(b) && a != b { SOME_NAN } else if inf(a) { a } else { b };
    }
    let ieee = f32::from_bits(a) + f32::from_bits(b);
    if ieee.is_infinite() {
        return ieee.to_bits();
    }
    // a value: sign * m * 2^(e - 150), m of 24 bits
    let parts = |x: u32| -> (i128, i32) {
        if x == 0 {
            return (0, 0);
        }
        let m = (x & 0x7f_ffff | 0x80_0000) as i128;
        (if x >> 31 != 0 { -m } else { m }, (x >> 23 & 0xff) as i32)
    };
    let (pa, pb) = (parts(a), parts(b));
    let (hi, lo) = if (pa.1, pa.0.abs()) >= (pb.1, pb.0.abs()) { (pa, pb) } else { (pb, pa) };
    // far below: only its sign matters to the truncated sum (as one unit 100 places down)
    let (d, m_lo) = if lo.0 == 0 { (0, 0) } else if hi.1 - lo.1 > 100 { (100, lo.0.signum()) } else { (hi.1 - lo.1, lo.0) };
    let exact = (hi.0 << d) + m_lo;
    if exact == 0 {
        return 0;
    }
    let mag = exact.unsigned_abs();
    let shift = 128 - mag.leading_zeros() as i32 - 24;
    let m = if shift >= 0 { mag >> shift } else { mag << -shift } as u32;
    // the unit of `exact` is 2^(hi.1 - d - 150): the result's exponent field
    let e = hi.1 - d + shift;
    let sign = if exact < 0 { 0x8000_0000 } else { 0 };
    if e <= 0 {
        return sign;
    }
    assert!(e < 255, "{a:#x} + {b:#x}");
    sign | (e as u32) << 23 | m & 0x7f_ffff
}

/// `itof` truncated, through f64 (exact for every i32) with the bits below single's cut off.
fn ref_itof(a: u32) -> u32 {
    let d = (a as i32 as f64).to_bits() & !((1u64 << 29) - 1);
    (f64::from_bits(d) as f32).to_bits()
}

/// `ftoi`: toward zero; |x| from 2^31, NaN and Inf 0; -2^31 and ±FLT_MAX 0x80000000.
fn ref_ftoi(a: u32) -> u32 {
    let x = f32::from_bits(a);
    if a & 0x7fff_ffff == 0x7f7f_ffff || x == -2147483648.0 {
        0x8000_0000
    } else if !(x.abs() < 2147483648.0) || a & 0x7f80_0000 == 0 {
        0
    } else {
        x.trunc() as i32 as u32
    }
}

/// The float rule's flags of an `fadd`/`fsub`/`itof` result: Z zero, N below zero, C above.
fn float_flags(r: u32) -> u8 {
    let x = f32::from_bits(if r & 0x7f80_0000 == 0 { r & 0x8000_0000 } else { r });
    (x == 0.0) as u8 | ((x < 0.0) as u8) << 1 | ((x > 0.0) as u8) << 2
}

/// Edge values of single, both signs: zeros, denormals, FLT_MIN and above it, 2^-24 and 2^-25
/// (half an ulp of 1), 1 and its neighbours, 1.5, 2, 2^24 - 1 and 2^24, 2^31, FLT_MAX and below
/// it, Inf, NaNs with payloads.
fn float_edges() -> Vec<u32> {
    let pos = [0, 1, 0x40_0000, 0x7f_ffff, 0x80_0000, 0x80_0001, 0x100_0000, 0x3380_0000, 0x3300_0001, 0x3f7f_ffff, 0x3f80_0000,
               0x3f80_0001, 0x3fc0_0000, 0x4000_0000, 0x4b7f_ffff, 0x4b80_0000, 0x4f00_0000, 0x7f7f_fffe, 0x7f7f_ffff, 0x7f80_0000,
               0x7f80_0001, 0x7fc0_0000, 0x7fff_ffff];
    pos.iter().flat_map(|&x| [x, x | 0x8000_0000]).collect()
}

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u32 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 16) as u32
    }
    /// A float: random bits; `near` of the other sign with low bits changed (sums that cancel);
    /// up to 40 binades below `near` (sums that lose bits); an edge value.
    fn float(&mut self, near: u32, edges: &[u32]) -> u32 {
        match self.next() % 4 {
            0 => self.next(),
            1 => near ^ 0x8000_0000 ^ (self.next() & 0x3f) << (self.next() % 24),
            2 => (near & 0xff80_0000).wrapping_sub((self.next() % 40) << 23) | self.next() & 0x7f_ffff,
            _ => edges[self.next() as usize % edges.len()],
        }
    }
}

/// `fadd` and `fsub` beyond the table, with the JIT and without, against `ref_fadd`: every pair
/// of edge values (Inf, FLT_MAX, denormals, NaNs of both signs, zeros of both signs) and random
/// pairs (sums that cancel, that lose bits, that land on a power of two), results and flags.
#[test]
fn fadd_fsub_edges_truncate() {
    let edges = float_edges();
    let (mut a, mut b) = pairs(&edges);
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
    for _ in 0..20000 {
        let x = rng.float(0x3f80_0000, &edges);
        let y = rng.float(x, &edges);
        a.push(x);
        b.push(y);
    }
    let _switch = crate::jit::SWITCH.lock().unwrap_or_else(|e| e.into_inner());
    for o in [op::FADD, op::FSUB] {
        let want: Vec<u32> = a.iter().zip(&b).map(|(&x, &y)| ref_fadd(x, if o == op::FADD { y } else { y ^ 0x8000_0000 })).collect();
        for jit in [false, true] {
            for (k, (r, f)) in run_op(o, &a, &b, jit).into_iter().enumerate() {
                let ctx = format!("jit {jit}: op {o} {:#x} {:#x} = {r:#x}, want {:#x}", a[k], b[k], want[k]);
                assert!(r == want[k] || (want[k] == SOME_NAN && f32::from_bits(r).is_nan()), "{ctx}");
                if want[k] != SOME_NAN {
                    assert_eq!(r, qpu::add_op(o, a[k], b[k]), "{ctx}: add_op");
                }
                assert_eq!(flags(f), flags(float_flags(r)), "{ctx}: flags");
            }
        }
    }
    // the rules, as examples
    let f = |x: f32| x.to_bits();
    for (x, y, r) in [(f(1.0), 0x9000_0000, 0x3f7f_ffff), (f(-1.0), 0x1000_0000, 0xbf7f_ffff), (f(2.0), 0x9000_0000, 0x3fff_ffff),
                      (f(16777216.0), f(1.0), f(16777216.0)), (f(16777216.0), f(3.0), f(16777218.0)), (f(1.0), f(-1.0), 0),
                      (0x8000_0000, 0x8000_0000, 0), (0x8000_0001, 0x8000_0000, 0), (0x7fc0_0000, f(1.0), 0x7f80_0000),
                      (f(1.0), 0xffc0_0000, 0xff80_0000), (0x7fff_ffff, 0xffff_ffff, 0xff80_0000), (0xffff_ffff, 0x7fff_ffff, 0x7f80_0000),
                      (0x7fc0_0000, 0xff80_0000, 0x7f80_0000), (0xff80_0000, 0x7fc0_0000, 0x7f80_0000), (f(f32::MAX), f(f32::MAX), 0x7f80_0000),
                      (0x0080_0001, 0x8080_0000, 0), (0x8080_0001, 0x0080_0000, 0x8000_0000)] {
        assert_eq!(qpu::add_op(op::FADD, x, y), r, "{x:#x} + {y:#x}");
        assert_eq!(qpu::add_op(op::FSUB, x, y ^ 0x8000_0000), r, "{x:#x} - -{y:#x}");
    }
    assert!(f32::from_bits(qpu::add_op(op::FADD, 0x7f80_0000, 0xff80_0000)).is_nan(), "Inf + -Inf: IEEE's NaN (not measured)");
}

/// `itof` and `ftoi` beyond the table, with the JIT and without: `itof` truncates (from 2^24 + 1
/// on, bits are lost toward zero, both signs), `ftoi` gives 0 out of range and for NaNs and
/// infinities, 0x80000000 for -2^31 and ±FLT_MAX.
#[test]
fn itof_ftoi_edges() {
    let _switch = crate::jit::SWITCH.lock().unwrap_or_else(|e| e.into_inner());
    let mut ints: Vec<u32> = vec![0, 1, 2, 0x7f_ffff, 0xff_ffff, 0x100_0000, 0x100_0001, 0x100_0003, 0x1ff_ffff, 0x7fff_ff80, 0x7fff_ffc0,
                                  0x7fff_ffff, 0x4000_0001];
    ints.extend(ints.clone().iter().map(|&x| x.wrapping_neg()));
    ints.push(0x8000_0000);
    let mut rng = Rng(0x2545_f491_4f6c_dd1d);
    for _ in 0..4000 {
        let x = rng.next();
        ints.push(x >> (rng.next() % 32));
        ints.push(x);
    }
    let mut floats = float_edges();
    floats.extend([0x3f00_0000, 0xbf00_0000, 0xbfc0_0000, 0x4eff_ffff, 0xceff_ffff, 0xcf00_0001, 0x4f00_0001, 0x5f00_0000, 0xdf00_0000]);
    for _ in 0..4000 {
        floats.push(rng.next());
        floats.push((0x3f80_0000 + rng.next() % (40 << 23)) | rng.next() & 0x8000_0000);
    }
    for jit in [false, true] {
        for (k, (r, f)) in run_op(op::ITOF, &ints, &ints, jit).into_iter().enumerate() {
            let ctx = format!("jit {jit}: itof {:#x} = {r:#x}", ints[k]);
            assert_eq!(r, ref_itof(ints[k]), "{ctx}");
            assert_eq!(flags(f), flags(float_flags(r)), "{ctx}: flags");
        }
        for (k, (r, f)) in run_op(op::FTOI, &floats, &floats, jit).into_iter().enumerate() {
            let ctx = format!("jit {jit}: ftoi {:#x} = {r:#x}", floats[k]);
            assert_eq!(r, ref_ftoi(floats[k]), "{ctx}");
            assert_eq!(flags(f), flags((r == 0) as u8 | ((r >> 31) as u8) << 1), "{ctx}: flags");
        }
    }
    for (x, r) in [(0x7fff_ffff, 0x4eff_ffff), (0x8000_0001, 0xceff_ffff), (0x100_0001, 0x4b80_0000), (0x8000_0000, 0xcf00_0000)] {
        assert_eq!(qpu::add_op(op::ITOF, x, 0), r, "itof {x:#x}");
    }
    for (x, r) in [(0x4f00_0000, 0), (0xcf00_0000, 0x8000_0000), (0x7f7f_ffff, 0x8000_0000), (0xff7f_ffff, 0x8000_0000), (0x7f7f_fffe, 0),
                   (0x7f80_0000, 0), (0xff80_0000, 0), (0x7fc0_0000, 0), (0xffc0_0000, 0), (0x4eff_ffff, 0x7fff_ff80), (0xbfc0_0000, 0xffff_ffff)] {
        assert_eq!(qpu::add_op(op::FTOI, x, 0), r, "ftoi {x:#x}");
    }
}

/// `fmul` with NaN and infinite operands, with the JIT and without: a NaN counts as an infinity
/// (the product's sign), a zero or denormal operand still gives +0, an overflow infinity.
#[test]
fn fmul_nan_edges() {
    let _switch = crate::jit::SWITCH.lock().unwrap_or_else(|e| e.into_inner());
    let (nan, nnan, inf, ninf, one, none) = (0x7fc0_0000u32, 0xffc0_0001u32, 0x7f80_0000u32, 0xff80_0000u32, 0x3f80_0000u32, 0xbf80_0000u32);
    let cases = [(nan, one, inf), (nan, none, ninf), (nnan, none, inf), (nnan, one, ninf), (one, nan, inf), (none, nnan, inf),
                 (nan, nnan, ninf), (nnan, nnan, inf), (nan, inf, inf), (nan, ninf, ninf), (ninf, nnan, inf), (nan, 0, 0),
                 (nnan, 0x8000_0000, 0), (0x8000_0001, nan, 0), (inf, 0, 0), (inf, none, ninf), (0x7f7f_ffff, 0x4000_0000, inf),
                 (0x7f7f_ffff, 0xc000_0000, ninf), (0x0080_0000, 0x3f00_0000, 0), (0x8080_0000, 0x3f00_0000, 0x8000_0000)];
    let (a, b): (Vec<u32>, Vec<u32>) = cases.iter().map(|&(x, y, _)| (x, y)).unzip();
    for jit in [false, true] {
        let got = run_insn_to(nop().mul(op::FMUL, 5, A, B).ra(1).rb(2), &a, &b, jit, true);
        for (k, &(x, y, want)) in cases.iter().enumerate() {
            assert_eq!(got[k].0, want, "jit {jit}: {x:#x} * {y:#x} = {:#x}", got[k].0);
            assert_eq!(qpu::mul_op(op::FMUL, x, y), want, "{x:#x} * {y:#x}");
        }
    }
}

// ---- VC4C's emulator, translated closely from its src/asm/OpCodes.cpp at commit 60c45367
// (`calcLiteral`, `checkMinMaxCarry`, `setFlags`; MIT licence, the notice in vc4c_hw.rs):
// (result, carry)

fn std_min(a: u32, b: u32) -> u32 { if f32::from_bits(b) < f32::from_bits(a) { b } else { a } }
fn std_max(a: u32, b: u32) -> u32 { if f32::from_bits(a) < f32::from_bits(b) { b } else { a } }
fn abs(a: u32) -> u32 { f32::from_bits(a).abs().to_bits() }

/// VC4C's `checkMinMaxCarry` (OpCodes.cpp), translated closely; MIT licence, notice in vc4c_hw.rs.
fn check_min_max_carry(a: u32, b: u32) -> bool {
    let (x, y) = (f32::from_bits(a), f32::from_bits(b));
    if x.is_nan() && y.is_nan() {
        return (a as i32) > (b as i32);
    }
    if x.is_nan() {
        return !x.is_sign_negative();
    }
    if y.is_nan() {
        return y.is_sign_negative();
    }
    x > y
}

/// VC4C's `calcLiteral` (OpCodes.cpp) for these operations, translated closely; MIT licence,
/// notice in vc4c_hw.rs.
fn vc4c(o: u8, a: u32, b: u32) -> (u32, bool) {
    let (x, y) = (f32::from_bits(a), f32::from_bits(b));
    let cmc = check_min_max_carry;
    match o {
        op::FMIN => {
            if x.is_nan() {
                return (if x.is_sign_negative() { a } else { b }, cmc(a, b));
            }
            if y.is_nan() {
                return (if y.is_sign_negative() { b } else { a }, cmc(a, b));
            }
            if x.abs() < f32::MIN_POSITIVE && y.abs() < f32::MIN_POSITIVE && !(x == 0.0 && y == 0.0) {
                return (if x.abs() < y.abs() { a } else { b }, x.abs() > y.abs());
            }
            (std_min(a, b), x > y)
        }
        op::FMAX => {
            if x.is_nan() {
                return (if x.is_sign_negative() { b } else { a }, cmc(a, b));
            }
            if y.is_nan() {
                return (if y.is_sign_negative() { a } else { b }, cmc(a, b));
            }
            if x == 0.0 && y == 0.0 {
                return (b, false);
            }
            if x.abs() < f32::MIN_POSITIVE && y.abs() < f32::MIN_POSITIVE {
                return (if x.abs() > y.abs() { a } else { b }, x.abs() > y.abs());
            }
            (std_max(a, b), x > y)
        }
        op::FMINABS => {
            let c = cmc(abs(a), abs(b));
            if x.is_nan() {
                return (abs(b), c);
            }
            if y.is_nan() {
                return (abs(a), c);
            }
            (std_min(abs(a), abs(b)), c)
        }
        op::FMAXABS => {
            let c = cmc(abs(a), abs(b));
            if x.is_nan() {
                return (abs(a), c);
            }
            if y.is_nan() {
                return (abs(b), c);
            }
            if x.is_infinite() {
                return (abs(a), c);
            }
            if y.is_infinite() {
                return (abs(b), c);
            }
            (std_max(abs(a), abs(b)), c)
        }
        op::MIN => (((a as i32).min(b as i32)) as u32, (a as i32) > (b as i32)),
        op::MAX => (((a as i32).max(b as i32)) as u32, (a as i32) > (b as i32)),
        op::SHR | op::ASR => {
            let n = b & 0x1f;
            let r = if o == op::SHR { a >> n } else { ((a as i32) >> n) as u32 };
            (r, n != 0 && (a >> (n.wrapping_sub(1) & 31)) & 1 != 0)
        }
        op::SHL => {
            let n = b & 0x1f;
            ((a << n), ((a as u64) << n >> 32) & 1 == 1)
        }
        _ => unreachable!(),
    }
}

/// VC4C's `setFlags(lit, carry)`: Z for all bits zero, N for bit 31.
fn vc4c_flags(r: u32, c: bool) -> u8 { (r == 0) as u8 | ((r >> 31) as u8) << 1 | (c as u8) << 2 }

fn pairs(vals: &[u32]) -> (Vec<u32>, Vec<u32>) {
    vals.iter().flat_map(|&a| vals.iter().map(move |&b| (a, b))).unzip()
}

/// fmin, fmax, fminabs and fmaxabs: results and flags against VC4C's emulator for every pair of
/// edge values (zeros, denormals, FLT_MIN, 1, FLT_MAX, Inf, NaNs with payloads, both signs).
#[test]
fn float_min_max_flags_match_vc4c() {
    let pos = [0, 1, 2, 0x40_0000, 0x7f_ffff, 0x80_0000, 0x80_0001, 0x3f80_0000, 0x4000_0000, 0x7f7f_ffff, 0x7f80_0000,
               0x7f80_0001, 0x7fc0_0000, 0x7fc0_0001, 0x7fff_ffff];
    let vals: Vec<u32> = pos.iter().flat_map(|&x| [x, x | 0x8000_0000]).collect();
    let (a, b) = pairs(&vals);
    let _switch = crate::jit::SWITCH.lock().unwrap_or_else(|e| e.into_inner());
    for o in [op::FMIN, op::FMAX, op::FMINABS, op::FMAXABS] {
        for jit in [false, true] {
            for (k, (r, f)) in run_op(o, &a, &b, jit).into_iter().enumerate() {
                let (wr, wc) = vc4c(o, a[k], b[k]);
                let ctx = format!("jit {jit}: op {o} {:#x} {:#x}", a[k], b[k]);
                assert_eq!(r, wr, "{ctx}: result");
                assert_eq!(r, qpu::add_op(o, a[k], b[k]), "{ctx}: add_op");
                assert_eq!(flags(f), flags(vc4c_flags(wr, wc)), "{ctx} = {r:#x}: flags");
            }
        }
    }
}

/// Integer min and max (C: the first operand greater, signed) and the shifts (C: the last bit
/// shifted out), against VC4C's emulator.
#[test]
fn integer_min_max_and_shift_flags_match_vc4c() {
    let vals = [0, 1, 2, 3, 31, 32, 33, 63, 0x7fff_ffff, 0x8000_0000, 0x8000_0001, 0xffff_ffff, 0xffff_fffe, 0x1234_5678,
                0x4000_0000, 0xc000_0000, 0xffff_ffe1];
    let (a, b) = pairs(&vals);
    let _switch = crate::jit::SWITCH.lock().unwrap_or_else(|e| e.into_inner());
    for o in [op::MIN, op::MAX, op::SHR, op::ASR, op::SHL] {
        for jit in [false, true] {
            for (k, (r, f)) in run_op(o, &a, &b, jit).into_iter().enumerate() {
                let (wr, wc) = vc4c(o, a[k], b[k]);
                let ctx = format!("jit {jit}: op {o} {:#x} {:#x}", a[k], b[k]);
                assert_eq!(r, wr, "{ctx}: result");
                assert_eq!(flags(f), flags(vc4c_flags(wr, wc)), "{ctx} = {r:#x}: flags");
            }
        }
    }
}

/// `SBC_VC4_IEEE_ADD=1` (`qpu::ieee_add`, here this thread's own mode), with the JIT and without:
/// on VC4C's measured operands `fadd`, `fsub` and `itof` give IEEE's rounding where the hardware
/// truncates (12 `fadd`, 10 `fsub` and 1 `itof` entries, each one step farther from zero than
/// the table), every other entry the table's result and flags (a NaN operand an infinity, zero
/// sums +0, `ftoi` out of range 0); pack 8 and `fmul` as the table; random sums IEEE's. Then
/// without the switch, the table again.
#[test]
fn ieee_add_switch() {
    let _switch = crate::jit::SWITCH.lock().unwrap_or_else(|e| e.into_inner());
    let set = |on: Option<bool>| qpu::IEEE_ADD_TEST.with(|c| c.set(on));
    set(Some(true));
    for &(o, name, res, fl) in TABLES {
        let fl = fl.as_bytes();
        let (a, b): (Vec<u32>, Vec<u32>) = if res.len() == 15 { (OPERANDS.to_vec(), vec![0; 15]) } else { pairs(&OPERANDS) };
        for jit in [false, true] {
            let mut rounded = 0;
            for (k, (r, f)) in run_op(o, &a, &b, jit).into_iter().enumerate() {
                let ctx = format!("jit {jit}: {:#x} {name} {:#x} = {r:#x}, the table's {:#x}", a[k], b[k], res[k]);
                assert_eq!(flags(f), flags(fl[k] - b'0'), "{ctx}: flags");
                if r == res[k] {
                    continue;
                }
                // IEEE's rounding: the same sign, one step farther from zero
                assert!(matches!(o, op::FADD | op::FSUB | op::ITOF) && r ^ res[k] == (r ^ res[k]) & 0x7fff_ffff && r & 0x7fff_ffff == (res[k] & 0x7fff_ffff) + 1, "{ctx}");
                let (x, y) = (f32::from_bits(a[k]), f32::from_bits(b[k]));
                let ieee = match o {
                    op::FADD => x + y,
                    op::FSUB => x - y,
                    _ => a[k] as i32 as f32,
                };
                assert_eq!(r, ieee.to_bits(), "{ctx}: IEEE's");
                rounded += 1;
            }
            let want = match o {
                op::FADD => 12,
                op::FSUB => 10,
                op::ITOF => 1,
                _ => 0,
            };
            assert_eq!(rounded, want, "jit {jit}: {name}");
        }
    }
    let (a, b) = pairs(&OPERANDS);
    for &(o, name, res) in SATURATED {
        for jit in [false, true] {
            let got = run_insn(nop().add(o, 5, A, B).ra(1).rb(2).pack(8), &a, &b, jit);
            assert!(got.iter().zip(res).all(|(g, &r)| g.0 == r), "jit {jit}: {name} through pack 8");
        }
    }
    for &(o, name, res) in MUL_RESULTS {
        for jit in [false, true] {
            let got = run_insn_to(nop().mul(o, 5, A, B).ra(1).rb(2), &a, &b, jit, true);
            assert!(got.iter().zip(res).all(|(g, &r)| g.0 == r), "jit {jit}: {name}");
        }
    }
    // random sums, normal operands: IEEE's (zero sums +0)
    let mut rng = Rng(0x1234_5678_9abc_def1);
    let edges = float_edges();
    let (mut a, mut b) = (Vec::new(), Vec::new());
    while a.len() < 4000 {
        let x = rng.float(0x3f80_0000, &edges);
        let y = rng.float(x, &edges);
        let normal = |v: u32| v & 0x7f80_0000 != 0 && v & 0x7f80_0000 != 0x7f80_0000;
        let s = f32::from_bits(x) + f32::from_bits(y);
        if normal(x) && normal(y) && (s == 0.0 || normal(s.to_bits())) {
            a.push(x);
            b.push(y);
        }
    }
    for jit in [false, true] {
        for (k, (r, _)) in run_op(op::FADD, &a, &b, jit).into_iter().enumerate() {
            let s = f32::from_bits(a[k]) + f32::from_bits(b[k]);
            assert_eq!(r, if s == 0.0 { 0 } else { s.to_bits() }, "jit {jit}: {:#x} + {:#x}", a[k], b[k]);
        }
    }
    // the hardware's again
    set(Some(false));
    for &(o, name, res, _) in TABLES {
        if !matches!(o, op::FADD | op::FSUB | op::ITOF) {
            continue;
        }
        let (a, b): (Vec<u32>, Vec<u32>) = if res.len() == 15 { (OPERANDS.to_vec(), vec![0; 15]) } else { pairs(&OPERANDS) };
        for jit in [false, true] {
            assert!(run_op(o, &a, &b, jit).iter().zip(res).all(|(g, &r)| g.0 == r), "jit {jit}: {name} truncating again");
        }
    }
    set(None);
}

/// The QPU JIT leaves the NaN rules of `fadd`, `fsub` and `fmul` out for operands it knows
/// cannot be NaNs (`jit.rs`, `Lower::known`); it must not claim too much. In one block: a sum of
/// a constant without the rules, then the same register loaded with a NaN uniform and summed
/// and squared again (an infinity), a register a conditional write gives a -NaN in some lanes,
/// and the per-element load immediate's -1 (0xffffffff, a NaN as a float). With the JIT and
/// without, against the hardware's results.
#[test]
fn jit_known_not_nan_does_not_overclaim() {
    use crate::qpu::{raddr, waddr};
    let (r1, r2, r3) = (waddr::R0 + 1, waddr::R0 + 2, waddr::R0 + 3);
    let one = 0x3f80_0000;
    let prog = [
        ldi(r1, one),
        nop().add(op::FADD, 5, R1, R1),
        nop().add(op::OR, r1, A, A).ra(raddr::UNIF),
        nop().add(op::FADD, 6, R1, R1),
        nop().mul(op::FMUL, 7, R1, R1),
        ldi(r2, one),
        nop().add(op::OR, r2, A, A).ra(raddr::UNIF).cond_add(COND_ZS),
        nop().add(op::FSUB, 8, R2, R2),
        // signed per element: lanes 0..7 -1, 8..15 0
        I(ldi(r3, 0x00ff_00ff).0 | 1 << 57),
        nop().add(op::FADD, 9, R3, R3),
        nop().mul(op::FMUL, 10, R3, R2),
    ];
    let mut p = prog.to_vec();
    p.extend_from_slice(&end());
    let code_bytes = bytes(&p);
    let _switch = crate::jit::SWITCH.lock().unwrap_or_else(|e| e.into_inner());
    let mut got = Vec::new();
    for jit in [false, true] {
        crate::jit::set_enabled(jit);
        let mut ram = vec![0u8; 0x1_0000];
        ram[CODE as usize..CODE as usize + code_bytes.len()].copy_from_slice(&code_bytes);
        for (k, u) in [0x7fc0_0000u32, 0xffc0_0001].iter().enumerate() {
            ram[0x8000 + 4 * k..0x8000 + 4 * k + 4].copy_from_slice(&u.to_le_bytes());
        }
        let runs = crate::jit::runs();
        let mut q = Qpu::new();
        q.z = 0x5555;
        q.start(CODE, 0x8000);
        let mut code = Code::default();
        assert_eq!(q.run(&mut code, &mut Mem::new(&mut ram), &mut NoEnv, 100), Stop::End);
        drop(code);
        if jit && crate::jit::enabled() {
            assert!(crate::jit::runs() > runs, "the JIT did not run");
        }
        got.push((q.ra[5], q.ra[6], q.rb[7], q.ra[8], q.ra[9], q.rb[10]));
    }
    crate::jit::set_enabled(true);
    let lanes = |f: &dyn Fn(usize) -> u32| -> [u32; 16] { std::array::from_fn(f) };
    let (inf, ninf) = (0x7f80_0000, 0xff80_0000);
    let want = (
        [0x4000_0000; 16],
        [inf; 16],
        [inf; 16],
        // 1 - 1 = +0; -NaN - -NaN: the second operand's NaN, flipped: +Inf
        lanes(&|l| if l % 2 == 0 { inf } else { 0 }),
        // -NaN + -NaN = -Inf; 0 + 0 = +0
        lanes(&|l| if l < 8 { ninf } else { 0 }),
        // -NaN x -NaN = +Inf, -NaN x 1 = -Inf; 0 x anything = +0
        lanes(&|l| if l >= 8 { 0 } else if l % 2 == 0 { inf } else { ninf }),
    );
    assert_eq!(got[0], want, "interpreter");
    assert_eq!(got[1], want, "JIT");
}
